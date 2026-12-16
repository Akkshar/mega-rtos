"""Offline tests for hil.py's parsers and la.py's VCD analysis (no hardware needed).

    python -m unittest discover -s tools -p "test_*.py"
"""

import tempfile
import unittest
from pathlib import Path

import guard
import hil
import la

DEMO_LOG = """\
mega-rtos M5 demo: 6 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
t=1001 ms  busy 0.20%  switches/s=37  ticks/s=12  uart irq/s=71  stack: idle 65 report 120 timers 60 consumer 90 producer 70 shell 150 B
  event 10: woke 80 us after send (worst 80 us), 1 in bursts, 0 out of sequence
t=2001 ms  busy 0.43%  switches/s=39  ticks/s=16  uart irq/s=187  stack: idle 65 report 121 timers 60 consumer 92 producer 70 shell 150 B
top: t=2035 ms, CPU over the last 2034 ms
 id task      prio state       cpu %  stack
  0 idle      0 ready        99.53   86 B
  1 report    1 sleeping      0.28  159 B
  2 timers    2 blocked       0.01   67 B
  3 consumer  2 blocked       0.12  115 B
  4 producer  3 sleeping      0.05   80 B
  5 shell     2 running       0.00  219 B
key: shell ran 64 us after the receive interrupt (worst 64 us)
rx: 24 bytes, 7 dropped (queue full)
  event 20: woke 120 us after send (worst 120 us), 6 in bursts, 0 out of sequence
t=3001 ms  busy 0.41%  switches/s=39  ticks/s=16  uart irq/s=188  stack: idle 65 report 121 timers 60 consumer 92 producer 70 shell 219 B
"""

BENCH_LOG = """\
mega-rtos bench: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
bench: yield round trip min 609 avg 621 max 899 cycles over 1000 rounds (timer read 7 cycles)
bench: uncontended semaphore take+give min 47, mutex lock+unlock min 70, queue send+receive min 90, notify+wait min 100 cycles over 1000 rounds
bench: yield round trip min 609 avg 621 max 899 cycles over 1000 rounds (timer read 7 cycles)
"""

# A real run from 2026-12-10 (with the calls from an interrupt, stop round first), its
# first two rounds; the recursive mutex and stream buffer lines are from 2026-12-13.
PRIMS_LOG = """\
mega-rtos prims: 8 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
prims: notify switched at once yes, other bit kept yes, wake 52 us (semaphore 56 us), 20 ms timeout after 19792 us
prims: events one set woke a then b yes, both got the bits yes, cleared on exit yes, 20 ms timeout after 19748 us
prims: recursive mutex locked again by its owner yes, waiter lent priority 3 yes, still so after two of three unlocks yes, handed over at the third and freed yes
prims: stream buffer slept to the trigger level yes, took 2 bytes below it at its timeout yes, passed 20 bytes through 8 in order yes, woke for 4 from an interrupt yes after 92 us
prims: timers 100 runs of 100, late max 104 us, stopped yes; one-shot once yes after 50052 us; earlier start woke the daemon yes after 15052 us
prims: edge wakes 124 of 124 in a 20 ms stretch, now() off after 0, by up to 0 ticks; boundary passed mid-cut 7 times
prims: from an interrupt, now() 3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4600 us; a stopped one ran 0 times
prims: notify switched at once yes, other bit kept yes, wake 52 us (semaphore 52 us), 20 ms timeout after 19796 us
prims: events one set woke a then b yes, both got the bits yes, cleared on exit yes, 20 ms timeout after 19748 us
prims: recursive mutex locked again by its owner yes, waiter lent priority 3 yes, still so after two of three unlocks yes, handed over at the third and freed yes
prims: stream buffer slept to the trigger level yes, took 2 bytes below it at its timeout yes, passed 20 bytes through 8 in order yes, woke for 4 from an interrupt yes after 92 us
prims: timers 100 runs of 100, late max 104 us, stopped yes; one-shot once yes after 50052 us; earlier start woke the daemon yes after 15052 us
prims: edge wakes 124 of 124 in a 20 ms stretch, now() off after 0, by up to 0 ticks; boundary passed mid-cut 7 times
prims: from an interrupt, now() 3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4600 us; a stopped one ran 0 times
"""

# A real run, cut to its last dives: the board prints one line per dive (3 bytes deeper
# each) and halts after the report.
OVERFLOW_LOG = """\
mega-rtos overflow: 2 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
overflow test: 60 levels deep, stack 224 B
overflow test: 89 levels deep, stack 311 B
overflow test: 90 levels deep, stack 314 B
overflow test: 91 levels deep, stack 317 B
stack overflow: task 1 wrote into the last 4 bytes of its 320 B stack; halted
"""

WATCHDOG_LOG = """\
mega-rtos watchdog: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
watchdog test: worker checked in 4 times, t=201 ms
watchdog test: worker checked in 8 times, t=401 ms
watchdog test: worker paused 400 ms unwatched, t=801 ms
watchdog test: worker stops checking in at t=851 ms
mega-rtos watchdog: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
watchdog reset: task 1 missed its check-in (deadline tick 1051, noticed at 1101)
watchdog test: worker checked in 4 times, t=201 ms
"""

# The board's lines from 2026-12-13.
SUSPEND_ROUND = """\
suspend: a notified task waited for resume yes, then ran at once yes after 52 us
suspend: a task that suspended itself ran on only once resumed yes
suspend: a sleep resumed early ran on time yes, one resumed late ran at once yes
suspend: a busy task stopped dead yes and went on yes
suspend: a mutex waiter's lent priority was taken back yes, unlock passed it over yes, resume handed it over yes
suspend: a deleted task stayed gone yes, a give past a deleted waiter stayed in the semaphore yes
suspend: new tasks took deleted tasks' slots with fresh stacks yes, a third found none yes, they ran at their priority yes, one above the caller ran at once yes, create took 90 us
"""
SUSPEND_LOG = "mega-rtos suspend: 6 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)\n" + SUSPEND_ROUND * 3

PID_PASS = """\
pid: round 1, alone: mean error 43.5 units, 0 of 400 samples late, the latest 48 us after its tick
pid: round 2, below the bursts: mean error 59.4 units, 161 of 400 samples late, the latest 8220 us after its tick
pid: round 3, below the bursts, timing each step: mean error 60.9 units, 161 of 400 samples late, the latest 8220 us after its tick
pid: round 4, above the bursts: mean error 43.5 units, 0 of 400 samples late, the latest 60 us after its tick
"""
PID_LOG = "mega-rtos pid: 4 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)\n" + PID_PASS * 2

INVERSION_LOG = """\
mega-rtos inversion: 4 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
inversion: semaphore wait 22676-22676 us (low at prio 1), mutex wait 2184-2184 us (low at prio 3), 3 rounds each; \
1 ms timeouts: semaphore gave up 3/3 after 1024-1024 us, mutex gave up 3/3 after 1032-1032 us (low then at prio 1)
inversion: semaphore wait 22672-22680 us (low at prio 1), mutex wait 2180-2188 us (low at prio 3), 3 rounds each; \
1 ms timeouts: semaphore gave up 3/3 after 1020-1028 us, mutex gave up 3/3 after 1028-1036 us (low then at prio 1)
"""


def synthetic_vcd(path: Path):
    """2 ms tick halves toggling D5 (hardware) with D1 (ISR) 6 us later, and the task ID
    on D2–D4 alternating 0 (idle) for 900 us and 3 for 100 us each tick."""
    lines = ["$timescale 250 ns $end", "$scope module logic $end"]
    lines += [f"$var wire 1 {sym} {name} $end" for name, sym in zip(["D5", "D1", "D2", "D3", "D4"], "!\"#$%")]
    lines += ["$upscope $end", "$enddefinitions $end", "#0 0! 0\" 0# 0$ 0%"]
    for k in range(1, 200):
        t = k * 4000  # 1 ms in 250 ns units
        v = k % 2
        lines.append(f"#{t} {v}!")
        lines.append(f"#{t + 24} {v}\"")  # +6 us
        lines.append(f"#{t + 40} 1# 1$")  # task 3 from +10 us
        lines.append(f"#{t + 440} 0# 0$")  # back to idle 100 us later
    path.write_text("\n".join(lines) + "\n", encoding="ascii")


def synthetic_tickless_vcd(path: Path):
    """A Mega running 1 % slow (tick 1010 us): D5 toggles at gaps of 1, 1, 1, 37 and
    60 ticks, repeated, and D1 follows each D5 edge 9 us later."""
    lines = ["$timescale 250 ns $end", "$scope module logic $end"]
    lines += [f"$var wire 1 {sym} {name} $end" for name, sym in zip(["D5", "D1"], "!\"")]
    lines += ["$upscope $end", "$enddefinitions $end", "#0 0! 0\""]
    t, v = 0, 0
    for _ in range(10):
        for k in (1, 1, 1, 37, 60):
            t += k * 4040  # 1010 us in 250 ns units
            v ^= 1
            lines.append(f"#{t} {v}!")
            lines.append(f"#{t + 36} {v}\"")  # +9 us
    path.write_text("\n".join(lines) + "\n", encoding="ascii")


def synthetic_preempt_vcd(path: Path):
    """bench-preempt: D5 toggles every 1 ms, D1 (ISR) 10 us later. Every 5th tick
    switches: the ID on D2–D3 goes 1 -> 2 or back 20 us after the D5 edge, and D4 (set
    by the running task) flips 28 us after it."""
    lines = ["$timescale 250 ns $end", "$scope module logic $end"]
    lines += [f"$var wire 1 {sym} {name} $end" for name, sym in zip(["D5", "D1", "D2", "D3", "D4"], "!\"#$%")]
    lines += ["$upscope $end", "$enddefinitions $end", "#0 0! 0\" 1# 0$ 1%"]
    task = 1
    for k in range(1, 101):
        t = k * 4000
        lines.append(f"#{t} {k % 2}!")
        lines.append(f"#{t + 40} {k % 2}\"")  # +10 us
        if k % 5 == 0:
            task = 3 - task
            lines.append(f"#{t + 80} {task & 1}# {task >> 1}$")  # +20 us
            lines.append(f"#{t + 112} {1 if task == 1 else 0}%")  # +28 us
    path.write_text("\n".join(lines) + "\n", encoding="ascii")


def synthetic_inversion_vcd(path: Path):
    """The inversion build's task IDs on D2-D4, 100 ms rounds. Every round low (1) runs
    from t0, high (3) shows for 10 us at t0 + 1 ms (asks, blocks), and then, by round
    % 4: 0 (semaphore): low until t0 + 2 ms, medium (2) for 20 ms, low 1 ms more,
    high from t0 + 23 ms; 1 (mutex): low until t0 + 3 ms, high from then, and medium
    for 20 ms after high; 2 and 3 (1 ms timeouts): low until t0 + 2 ms, high gives up
    and runs 50 us, medium for 20 ms, low 1 ms more. Idle (0) in between."""
    lines = ["$timescale 1 us $end", "$scope module logic $end"]
    lines += [f"$var wire 1 {sym} {name} $end" for name, sym in zip(["D2", "D3", "D4"], "#$%")]
    lines += ["$upscope $end", "$enddefinitions $end", "#0 0# 0$ 0%"]

    def task(t, n):
        lines.append(f"#{t} {n & 1}# {n >> 1 & 1}$ {n >> 2 & 1}%")

    for r in range(12):
        t0 = 1000 + r * 100_000
        task(t0, 1)
        task(t0 + 1000, 3)
        task(t0 + 1010, 1)
        if r % 4 == 0:
            task(t0 + 2000, 2)
            task(t0 + 22_000, 1)
            task(t0 + 23_000, 3)
            task(t0 + 23_200, 0)
        elif r % 4 == 1:
            task(t0 + 3000, 3)
            task(t0 + 3200, 2)
            task(t0 + 23_200, 0)
        else:
            task(t0 + 2000, 3)
            task(t0 + 2050, 2)
            task(t0 + 22_050, 1)
            task(t0 + 23_050, 0)
    path.write_text("\n".join(lines) + "\n", encoding="ascii")


class TestHilParsers(unittest.TestCase):
    def test_demo(self):
        metrics, checks = hil.check_demo(DEMO_LOG.splitlines())
        self.assertEqual(metrics["reports"], 3)
        self.assertEqual(metrics["busy_pct_max"], 0.43)  # the start-up second is skipped
        self.assertEqual(metrics["stack_used"]["report"], 121)
        self.assertEqual(metrics["stack_used"]["shell"], 219)
        self.assertEqual(metrics["wake_latency_us_worst"], 120)
        self.assertEqual((metrics["events_in_bursts"], metrics["events_out_of_sequence"]), (6, 0))
        self.assertEqual(metrics["ticks_per_s"], [16, 16])
        self.assertEqual(metrics["uart_irq_per_s"], [187, 188])
        top = metrics["top"]
        self.assertEqual(top["ms"], 2034)
        self.assertEqual(top["rows"]["shell"], {"id": 5, "prio": 2, "state": "running", "cpu_pct": 0.0, "stack": 219})
        self.assertEqual(top["rows"]["idle"]["cpu_pct"], 99.53)
        self.assertTrue(all(checks.values()), checks)

    def test_demo_fails_without_tickless(self):
        log = DEMO_LOG.replace("ticks/s=16", "ticks/s=1000")
        _, checks = hil.check_demo(log.splitlines())
        self.assertFalse(checks["ticks/s <= 30"])

    def test_demo_top_checks(self):
        no_top = [l for l in DEMO_LOG.splitlines() if not l.startswith((" id", "  0", "  1", "  2", "  3", "  4", "  5", "top"))]
        _, checks = hil.check_demo(no_top)
        self.assertFalse(checks["top lists every task"])
        # A task missing from the run-time accounting would leave the shares short of 100 %.
        log = DEMO_LOG.replace("99.53", "97.53")
        _, checks = hil.check_demo(log.splitlines())
        self.assertTrue(checks["top lists every task"])
        self.assertFalse(checks["top CPU adds up to 100 +- 1 %"])

    def test_demo_key_latency(self):
        metrics, _ = hil.check_demo(DEMO_LOG.splitlines())
        self.assertEqual(metrics["key_latency_us"], [64])
        # What a demo whose switch request does nothing printed: the shell waited for
        # the next tick that switches.
        log = DEMO_LOG.replace("ran 64 us", "ran 91388 us")
        _, checks = hil.check_demo(log.splitlines())
        self.assertFalse(checks["key wake latency <= 100 us"])
        _, checks = hil.check_demo([l for l in DEMO_LOG.splitlines() if not l.startswith("key:")])
        self.assertFalse(checks["key wake latency <= 100 us"])

    def test_demo_receive_queue(self):
        name = "receive queue: a 24-byte burst keeps 17, drops 7"
        metrics, checks = hil.check_demo(DEMO_LOG.splitlines())
        self.assertEqual((metrics["rx_bytes"], metrics["rx_dropped"]), (24, 7))
        self.assertTrue(checks[name])
        # A receive buffer that overwrote its oldest bytes when full would drop none.
        for printed in ("24 bytes, 0 dropped", "24 bytes, 8 dropped", "23 bytes, 6 dropped"):
            _, checks = hil.check_demo(DEMO_LOG.replace("24 bytes, 7 dropped", printed).splitlines())
            self.assertFalse(checks[name], printed)
        _, checks = hil.check_demo([l for l in DEMO_LOG.splitlines() if not l.startswith("rx:")])
        self.assertFalse(checks[name])

    def test_demo_queue_check(self):
        name = "queue: bursts overfill it, nothing lost or reordered"
        # A queue that dropped or overwrote an event when full shows up as a gap.
        log = DEMO_LOG.replace("6 in bursts, 0 out of", "6 in bursts, 2 out of")
        _, checks = hil.check_demo(log.splitlines())
        self.assertFalse(checks[name])
        # No bursts means nothing ever filled the queue, so the order proves nothing.
        log = DEMO_LOG.replace("1 in bursts", "0 in bursts").replace("6 in bursts", "0 in bursts")
        _, checks = hil.check_demo(log.splitlines())
        self.assertFalse(checks[name])
        # The demo before the queue (a semaphore and a shared stamp) printed no counts.
        log = DEMO_LOG.replace("after send", "after give").replace(", 1 in bursts, 0 out of sequence", "")
        _, checks = hil.check_demo(log.replace(", 6 in bursts, 0 out of sequence", "").splitlines())
        self.assertFalse(checks[name])

    def test_demo_wake_latency_gate(self):
        name = "worst wake latency <= 180 us"
        _, checks = hil.check_demo(DEMO_LOG.replace("worst 120 us", "worst 180 us").splitlines())
        self.assertTrue(checks[name])
        _, checks = hil.check_demo(DEMO_LOG.replace("worst 120 us", "worst 184 us").splitlines())
        self.assertFalse(checks[name])  # one 4 us step of the stamp more

    def test_demo_fails_on_deep_stack(self):
        log = DEMO_LOG.replace("report 121", "report 300")
        _, checks = hil.check_demo(log.splitlines())
        self.assertFalse(checks["stack headroom >= 32 B"])

    def test_bench(self):
        metrics, checks = hil.check_bench(BENCH_LOG.splitlines())
        self.assertEqual(metrics["round_trip_cycles_min"], 609)
        self.assertEqual(metrics["round_trip_cycles_max"], [899, 899])
        self.assertEqual(metrics["per_switch_us_min"], 19.03)
        self.assertEqual(metrics["semaphore_take_give_cycles_min"], 47)
        self.assertEqual(metrics["mutex_lock_unlock_cycles_min"], 70)
        self.assertEqual(metrics["queue_send_receive_cycles_min"], 90)
        self.assertEqual(metrics["notify_wait_cycles_min"], 100)
        self.assertTrue(all(checks.values()), checks)

    def test_bench_needs_the_lock_line(self):
        log = [l for l in BENCH_LOG.splitlines() if "uncontended" not in l]
        _, checks = hil.check_bench(log)
        self.assertFalse(checks["mutex lock+unlock <= 70 cycles"])
        self.assertFalse(checks["semaphore take+give <= 50 cycles"])
        self.assertFalse(checks["queue send+receive <= 100 cycles"])

    def test_bench_before_the_queue(self):
        # The lock line ended after the mutex: those numbers still parse, the queue's fails.
        log = BENCH_LOG.replace(", queue send+receive min 90, notify+wait min 100", "")
        metrics, checks = hil.check_bench(log.splitlines())
        self.assertEqual(metrics["mutex_lock_unlock_cycles_min"], 70)
        self.assertTrue(checks["mutex lock+unlock <= 70 cycles"])
        self.assertFalse(checks["queue send+receive <= 100 cycles"])
        _, checks = hil.check_bench(BENCH_LOG.replace("receive min 90", "receive min 130").splitlines())
        self.assertFalse(checks["queue send+receive <= 100 cycles"])

    def test_bench_notify(self):
        name = "notify+wait <= 115 cycles"
        # Before notifications the line ended after the queue.
        metrics, checks = hil.check_bench(BENCH_LOG.replace(", notify+wait min 100", "").splitlines())
        self.assertEqual(metrics["queue_send_receive_cycles_min"], 90)
        self.assertFalse(checks[name])
        # What a build whose notify yielded even with nobody to wake printed.
        _, checks = hil.check_bench(BENCH_LOG.replace("notify+wait min 100", "notify+wait min 697").splitlines())
        self.assertFalse(checks[name])

    def test_gates_catch_the_earlier_slow_versions(self):
        # Each of these is a number the board really printed before a fix.
        # (The stack guard check has since added 50 cycles to the round trip and its gates:
        # the whole frame's 950-cycle slowest round would be about 1 000 with it.)
        for before in ("min 664 avg 678", "min 802 avg 823"):  # the whole frame; no range loops
            log = BENCH_LOG.replace("min 609 avg 621", before)
            _, checks = hil.check_bench(log.splitlines())
            self.assertFalse(checks["round trip min <= 650 cycles"], before)
        _, checks = hil.check_bench(BENCH_LOG.replace("max 899", "max 1184").splitlines())
        self.assertFalse(checks["slowest round <= 970 cycles"])  # M6, before tickless idle
        _, checks = hil.check_bench(BENCH_LOG.replace("lock+unlock min 70", "lock+unlock min 154").splitlines())
        self.assertFalse(checks["mutex lock+unlock <= 70 cycles"])  # before the waiter count
        _, checks = hil.check_bench(BENCH_LOG.replace("take+give min 47", "take+give min 106").splitlines())
        self.assertFalse(checks["semaphore take+give <= 50 cycles"])  # before its waiter count
        # Before the `% TASKS` fix the demo's worst wake was 156 us, as on the timer daemon's
        # ticks now (gate 180), so the bench's round trip is what catches that one.
        _, checks = hil.check_bench(BENCH_LOG.replace("min 609", "min 1464").splitlines())
        self.assertFalse(checks["round trip min <= 650 cycles"])
        _, checks = hil.check_demo(DEMO_LOG.replace("busy 0.43%", "busy 2.50%").splitlines())
        self.assertFalse(checks["busy <= 2.0%"])  # M6, with the 1 ms tick and the blocking UART

    def test_a_restart_fails_every_mode(self):
        # The bench reset bug (README): the board restarted about once a second and the
        # bench lines kept coming between the banners, some of which came out garbled.
        garbled = "0 tasks, 161 ms slices, UART 16842751 baud (UBRR0=0)"
        lines = BENCH_LOG.splitlines()
        _, checks = hil.check_bench(lines + [garbled] + lines[1:])
        self.assertFalse(checks["booted once (no restarts)"])
        self.assertTrue(checks["round trip min <= 650 cycles"])  # the numbers alone look fine
        for check, log in ((hil.check_demo, DEMO_LOG), (hil.check_inversion, INVERSION_LOG)):
            lines = log.splitlines()
            _, checks = check(lines + lines)
            self.assertFalse(checks["booted once (no restarts)"], check.__name__)
        banner = "mega-rtos bench-preempt: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)"
        _, checks = hil.check_preempt([banner, banner])
        self.assertFalse(checks["booted once (no restarts)"])

    def test_watchdog(self):
        metrics, checks = hil.check_watchdog(WATCHDOG_LOG.splitlines())
        self.assertEqual((metrics["deadline_after_stop_ms"], metrics["noticed_after_deadline_ms"]), (200, 50))
        self.assertTrue(all(checks.values()), checks)
        lines = WATCHDOG_LOG.splitlines()
        # No restart: the note never comes.
        _, checks = hil.check_watchdog(lines[:5])
        self.assertFalse(checks["restarted exactly once, after it stopped"])
        self.assertFalse(checks["the next boot printed the note, for task 1 (worker)"])
        # Restarted during the unwatched pause, before the worker stopped.
        _, checks = hil.check_watchdog(lines[:3] + lines[5:6] + lines[3:5] + lines[5:])
        self.assertFalse(checks["the 400 ms unwatched pause didn't restart the board"])
        # Noticed late, or for the wrong task.
        late = WATCHDOG_LOG.replace("noticed at 1101", "noticed at 1152")
        self.assertFalse(hil.check_watchdog(late.splitlines())[1]["noticed within 100 ms of the deadline"])
        other = WATCHDOG_LOG.replace("reset: task 1", "reset: task 2")
        self.assertFalse(hil.check_watchdog(other.splitlines())[1]["the next boot printed the note, for task 1 (worker)"])
        # A third boot: it kept restarting.
        _, checks = hil.check_watchdog(lines + lines[5:6])
        self.assertFalse(checks["restarted exactly once, after it stopped"])

    def test_suspend(self):
        metrics, checks = hil.check_suspend(SUSPEND_LOG.splitlines())
        self.assertEqual((metrics["rounds"], metrics["resume_wake_us"], metrics["create_us"]), (3, [52, 52], [90, 90]))
        self.assertTrue(all(checks.values()), checks)
        self.assertEqual(len(checks), 20)
        # One "no" in one round fails its check and no other.
        lines = SUSPEND_LOG.splitlines()
        for i in range(1, 8):
            for n in range(lines[i].count(" yes")):
                parts = lines[i].split(" yes")
                bad = " yes".join(parts[: n + 1]) + " no" + " yes".join([""] + parts[n + 1 :])
                _, checks = hil.check_suspend(lines[:i] + [bad] + lines[i + 1 :])
                self.assertEqual([ok for ok in checks.values() if not ok], [False], bad)
        # Too few rounds, or a board that only printed its banner.
        _, checks = hil.check_suspend(lines[:15])
        self.assertFalse(checks["at least 3 rounds"])
        _, checks = hil.check_suspend(lines[:1])
        self.assertEqual(sum(checks.values()), 3, checks)

    def test_pid(self):
        metrics, checks = hil.check_pid(PID_LOG.splitlines())
        self.assertEqual((metrics["passes"], metrics["round2_error_tenths"], metrics["round4_latest_us"]),
                         (2, [594], [60, 60]))
        self.assertTrue(all(checks.values()), checks)
        self.assertEqual(len(checks), 12)
        lines = PID_LOG.splitlines()

        def failed(changed):
            return [name for name, ok in hil.check_pid(changed)[1].items() if not ok]

        # Round 4 a tenth off round 1, in the second pass: not deterministic, not round 1's,
        # not the prediction.
        off = lines[:8] + [lines[8].replace("43.5", "43.6")]
        self.assertEqual(failed(off), ["pid: every pass prints the same numbers",
                                       "pid: above the bursts, the error is exactly round 1's",
                                       "pid: the numbers are the ones the PC predicts"])
        # A late sample with the controller above the bursts.
        late = [line.replace("0 of 400", "1 of 400") if "round 4" in line else line for line in lines]
        self.assertIn("pid: above the bursts, every sample starts in its own tick", failed(late))
        # Late starts that cost too little.
        cheap = [line.replace("59.4", "49.0") for line in lines]
        self.assertEqual(failed(cheap), ["pid: late starts cost at least 15 % more error",
                                         "pid: the numbers are the ones the PC predicts"])
        # One pass, or a board that only printed its banner.
        self.assertEqual(failed(lines[:5]), ["pid: at least 2 passes of the four rounds"])
        _, checks = hil.check_pid(lines[:1])
        self.assertEqual(sum(checks.values()), 3, checks)

    def test_overflow(self):
        metrics, checks = hil.check_overflow(OVERFLOW_LOG.splitlines())
        self.assertEqual((metrics["stack_before_report"], metrics["stack_reported"]), (314, 317))
        self.assertTrue(all(checks.values()), checks)
        name = "caught on the first dive into the guard (past 316 B)"
        # A false alarm: halted while the task still kept clear of the guard.
        log = OVERFLOW_LOG.replace("91 levels deep, stack 317 B", "91 levels deep, stack 316 B")
        _, checks = hil.check_overflow(log.splitlines())
        self.assertFalse(checks[name])
        # A miss: a dive went into the guard and the next one ran anyway.
        log = OVERFLOW_LOG.replace("90 levels deep, stack 314 B", "90 levels deep, stack 317 B")
        _, checks = hil.check_overflow(log.splitlines())
        self.assertFalse(checks[name])
        # No report at all, or a board that kept going after it.
        lines = OVERFLOW_LOG.splitlines()
        _, checks = hil.check_overflow(lines[:-1])
        self.assertFalse(checks["the overflow is reported once, for task 1"])
        _, checks = hil.check_overflow(lines + ["overflow test: 92 levels deep, stack 320 B"])
        self.assertFalse(checks["halted after the report"])

    def test_every_other_mode_fails_on_a_stack_overflow(self):
        report = "stack overflow: task 3 wrote into the last 4 bytes of its 320 B stack; halted"
        for check, log in ((hil.check_demo, DEMO_LOG), (hil.check_bench, BENCH_LOG), (hil.check_inversion, INVERSION_LOG)):
            _, checks = check(log.splitlines())
            self.assertTrue(checks["no stack overflow reported"], check.__name__)
            _, checks = check(log.splitlines() + [report])
            self.assertFalse(checks["no stack overflow reported"], check.__name__)

    def test_gate_override(self):
        gates = dict(hil.GATES, mutex_cycles=69)
        _, checks = hil.check_bench(BENCH_LOG.splitlines(), gates)
        self.assertFalse(checks["mutex lock+unlock <= 69 cycles"])

    def test_prims(self):
        metrics, checks = hil.check_prims(PRIMS_LOG.splitlines())
        self.assertEqual(metrics["rounds"], 2)
        self.assertEqual(metrics["notify_wake_us"], [52, 52])
        self.assertEqual(metrics["semaphore_wake_us"], [52, 56])
        self.assertEqual(metrics["timeout_ms"], 20)
        self.assertEqual(metrics["notify_timeout_after_us"], [19792, 19796])
        self.assertEqual(metrics["stream_isr_wake_us"], [92, 92])
        self.assertEqual(metrics["timer_runs"], [100])
        self.assertEqual(metrics["timer_late_us_max"], 104)
        self.assertEqual(metrics["edge_wakes"], ["124/124"])
        self.assertEqual(metrics["edge_now_off_after"], 0)
        self.assertEqual(metrics["edge_boundary_mid_cut"], [7, 7])
        self.assertEqual(metrics["isr_now_stale_ticks"], [[3, 7, 7, 5]])
        self.assertEqual(metrics["isr_give_wake_us"], [72, 72])
        self.assertEqual(metrics["isr_set_wake_us"], [104, 104])
        self.assertEqual(metrics["isr_set_second_wake_us"], [152, 152])
        self.assertEqual(metrics["isr_timer_after_us"], [4600, 4600])
        self.assertEqual(metrics["isr_stopped_timer_runs"], 0)
        self.assertEqual(len(checks), 35)
        self.assertTrue(all(checks.values()), checks)

    def test_prims_broken_builds(self):
        # What deliberately broken images printed (README: "Testing them"), each in place of
        # the matching part of the real run, and the checks that have to catch it.
        cases = [
            # notify left the woken task Ready without switching to it
            ("switched at once yes, other bit kept yes, wake 52 us (semaphore 56 us)",
             "switched at once no, other bit kept yes, wake 100 us (semaphore 100 us)",
             ["notify: the woken task runs before notify returns", "notify: wake <= 64 us"]),
            # a timeout's deadline a tick late
            ("timeout after 19792 us", "timeout after 20808 us",
             ["timeouts: notify and event waits give up after ms - 1 to ms"]),
            # a woken waiter read the group after `a`'s clear-on-exit instead of what was set
            ("both got the bits yes", "both got the bits no", ["events: both get the bits as they were set"]),
            # a relock counted twice: the third unlock didn't release it. (In later rounds
            # `driver`, still holding it at priority 3, also broke notify's and events' checks.)
            ("handed over at the third and freed yes", "handed over at the third and freed no",
             ["recursive mutex: then handed over, and freed by its new owner"]),
            # a stream buffer's reader woken at 1 byte, not at the trigger level
            ("slept to the trigger level yes, took 2 bytes below it at its timeout yes",
             "slept to the trigger level no, took 2 bytes below it at its timeout no",
             ["stream buffer: a reader sleeps until the trigger level",
              "stream buffer: below it, the timeout hands over what there is"]),
            # an auto-reload period a tick long
            ("timers 100 runs of 100, late max 104 us", "timers 91 runs of 100, late max 90096 us",
             ["timers: exactly 100 runs of the 10 ms timer", "timers: late <= 120 us"]),
            # the daemon slept a tick past each expiry
            ("timers 100 runs of 100, late max 104 us, stopped yes; one-shot once yes after 50052 us; "
             "earlier start woke the daemon yes after 15052 us",
             "timers 99 runs of 100, late max 1096 us, stopped yes; one-shot once yes after 51044 us; "
             "earlier start woke the daemon yes after 16048 us",
             ["timers: exactly 100 runs of the 10 ms timer", "timers: late <= 120 us",
              "timers: a 50 ms one-shot runs once, 49-50 ms after its start",
              "timers: a start wakes the daemon to run an earlier timer on time"]),
            # stop did nothing
            ("late max 104 us, stopped yes; one-shot once yes after 50052 us",
             "late max 104 us, stopped no; one-shot once yes after 49968 us",
             ["timers: a stopped timer stays stopped"]),
            # start expired a tick late
            ("one-shot once yes after 50052 us; earlier start woke the daemon yes after 15052 us",
             "one-shot once yes after 51044 us; earlier start woke the daemon yes after 16048 us",
             ["timers: a 50 ms one-shot runs once, 49-50 ms after its start",
              "timers: a start wakes the daemon to run an earlier timer on time"]),
            # start didn't wake the daemon, which never ran a timer
            ("timers 100 runs of 100, late max 104 us, stopped yes; one-shot once yes after 50052 us; "
             "earlier start woke the daemon yes after 15052 us",
             "timers 0 runs of 100, late max 0 us, stopped yes; one-shot once no after 0 us; "
             "earlier start woke the daemon no after 0 us",
             ["timers: exactly 100 runs of the 10 ms timer",
              "timers: a 50 ms one-shot runs once, 49-50 ms after its start",
              "timers: a start wakes the daemon to run an earlier timer on time"]),
            # tick::cut_stretch as before the fix: a wake just before a boundary ended the
            # period 2 ms on, and one in the stretch's last ms credited nothing
            ("now() off after 0, by up to 0 ticks; boundary passed mid-cut 7 times",
             "now() off after 51, by up to 19 ticks; boundary passed mid-cut 0 times",
             ["edge: now() is right after every wake", "edge: the sweep caught a boundary passing mid-cut"]),
            # the fix without its read-back: the counter passed the new end 7 times and ran on
            ("now() off after 0, by up to 0 ticks; boundary passed mid-cut 7 times",
             "now() off after 7, by up to 3 ticks; boundary passed mid-cut 0 times",
             ["edge: now() is right after every wake", "edge: the sweep caught a boundary passing mid-cut"]),
            # Timer3's interrupt never notified `driver`: every wait timed out, so nothing
            # was cut either
            ("edge wakes 124 of 124 in a 20 ms stretch, now() off after 0, by up to 0 ticks; "
             "boundary passed mid-cut 7 times",
             "edge wakes 0 of 124 in a 20 ms stretch, now() off after 0, by up to 0 ticks; "
             "boundary passed mid-cut 0 times",
             ["edge: every interrupt wake in a stretch arrived",
              "edge: the sweep caught a boundary passing mid-cut"]),
        ]
        for real, broken, names in cases:
            self.assertIn(real, PRIMS_LOG)
            _, checks = hil.check_prims(PRIMS_LOG.replace(real, broken).splitlines())
            self.assertEqual(sorted(k for k, v in checks.items() if not v), sorted(names), broken)
        # Three builds printed only the banner: each left EV_B set with nobody to clear it,
        # so `b`, waiting for any of it, looped above `driver` (notify_wait clearing every
        # bit, set waking only its first waiter, settle ignoring clear-on-exit). So did a
        # recursive mutex released one unlock early: the third unlock is then by a task that
        # doesn't hold it, which the kernel panics on.
        _, checks = hil.check_prims(PRIMS_LOG.splitlines()[:1])
        failed = [k for k, v in checks.items() if not v]
        self.assertEqual(len(failed), 32, failed)
        # The checks those three were meant for, one at a time.
        for yes, no in (("other bit kept yes", "other bit kept no"),
                        ("woke a then b yes", "woke a then b no"),
                        ("cleared on exit yes", "cleared on exit no"),
                        ("locked again by its owner yes", "locked again by its owner no"),
                        ("waiter lent priority 3 yes", "waiter lent priority 3 no"),
                        ("two of three unlocks yes", "two of three unlocks no"),
                        ("8 in order yes", "8 in order no"),
                        ("from an interrupt yes after 92 us", "from an interrupt no after 0 us")):
            _, checks = hil.check_prims(PRIMS_LOG.replace(yes, no).splitlines())
            self.assertEqual(sum(not v for v in checks.values()), 1, no)

    def test_prims_broken_from_isr_builds(self):
        # The from-an-interrupt images (README: "Giving, setting and starting timers from an
        # interrupt"): what each printed, a line per round (one when both rounds matched),
        # in place of the good image's lines.
        p = "prims: from an interrupt, now() "
        cases = [
            # give_from_isr counts but never wakes: c stays on ISR_SEM and misses the set
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c no after 0 us; set woke c then d no after 96 / 0 us, both got the bit no, cleared yes; a 5 ms timer started ran yes after 4600 us; a stopped one ran 0 times"],
             ["isr: a give wakes the waiting task",
              "isr: one set wakes c then d, both with the bit, and clear on exit empties the group"]),
            # the give wakes but asks for no switch: c runs when the stretch ends
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 16572 us; set woke c then d yes after 108 / 156 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4600 us; a stopped one ran 0 times"],
             ["isr: give wake <= 90 us"]),
            # set_bits_from_isr wakes nobody: from round 2, c still waits on the group
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d no after 0 / 0 us, both got the bit no, cleared no; a 5 ms timer started ran yes after 4604 us; a stopped one ran 0 times",
              p + "3 / 7 / 7 / 5 ticks stale: give woke c no after 0 us; set woke c then d no after 0 / 0 us, both got the bit no, cleared no; a 5 ms timer started ran yes after 4604 us; a stopped one ran 0 times"],
             ["isr: a give wakes the waiting task",
              "isr: one set wakes c then d, both with the bit, and clear on exit empties the group"]),
            # the set wakes but asks for no switch
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 12572 / 12620 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4604 us; a stopped one ran 0 times"],
             ["isr: set wakes the first waiter <= 130 us"]),
            # start_from_isr reads now() without cutting the stretch: the timer runs at once
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 88 us; a stopped one ran 0 times"],
             ["isr: it runs ms - 1 to ms after the interrupt, not early"]),
            # start_from_isr doesn't wake the daemon
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran no after 0 us; a stopped one ran 0 times"],
             ["isr: a timer started from an interrupt runs (the daemon was woken)",
              "isr: it runs ms - 1 to ms after the interrupt, not early"]),
            # stop_from_isr does nothing
            ([p + "3 / 7 / 7 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4600 us; a stopped one ran 1 times"],
             ["isr: a timer stopped from an interrupt never runs"]),
            # the stop round last again: FAR's leftover wake-up ends the start round's stretch
            # first, and nothing else notices
            ([p + "3 / 7 / 0 / 5 ticks stale: give woke c yes after 72 us; set woke c then d yes after 104 / 152 us, both got the bit yes, cleared yes; a 5 ms timer started ran yes after 4604 us; a stopped one ran 0 times"],
             ["isr: every interrupt came inside an unbroken stretch (now() 3 / 7 / 7 / 5 ticks stale)"]),
        ]
        good = [line for line in PRIMS_LOG.splitlines() if line.startswith(p)]
        self.assertEqual(len(good), 2)
        for lines, names in cases:
            log = PRIMS_LOG
            for g, b in zip(good, lines * 2 if len(lines) == 1 else lines):
                log = log.replace(g, b, 1)
            self.assertNotEqual(log, PRIMS_LOG)
            _, checks = hil.check_prims(log.splitlines())
            self.assertEqual(sorted(k for k, v in checks.items() if not v), sorted(names), lines[-1])
        # The other one, a woken waiter reading the group after clear-on-exit, also fails the
        # event-group round; it is the old broken image's case above, with the isr line too.
        log = PRIMS_LOG.replace("both got the bits yes", "both got the bits no").replace(
            "both got the bit yes", "both got the bit no")
        _, checks = hil.check_prims(log.splitlines())
        self.assertEqual(sorted(k for k, v in checks.items() if not v),
                         ["events: both get the bits as they were set",
                          "isr: one set wakes c then d, both with the bit, and clear on exit empties the group"])

    def test_inversion(self):
        metrics, checks = hil.check_inversion(INVERSION_LOG.splitlines())
        self.assertEqual(metrics["semaphore_wait_us"], [22672, 22680])
        self.assertEqual(metrics["mutex_wait_us"], [2180, 2188])
        self.assertEqual(metrics["semaphore_gave_up"], [6, 6])
        self.assertEqual(metrics["mutex_gave_up_after_us"], [1028, 1036])
        self.assertEqual(metrics["low_prio_after_timeout"], [1])
        self.assertTrue(all(checks.values()), checks)

    def test_inversion_fails_without_inheritance(self):
        # A mutex that didn't lend its priority would wait as long as the semaphore.
        log = INVERSION_LOG.replace("mutex wait 2180-2188 us (low at prio 3)", "mutex wait 22650-22650 us (low at prio 1)")
        _, checks = hil.check_inversion(log.splitlines())
        self.assertFalse(checks["mutex: high waits <= 2300 us"])
        self.assertFalse(checks["low runs at 3 under the mutex, at 1 under the semaphore"])
        self.assertTrue(checks["semaphore: high waits >= 15000 us (inversion)"])

    def test_inversion_timeouts(self):
        lines = INVERSION_LOG.splitlines()
        # A timeout that left low with high's priority: only that check fails.
        _, checks = hil.check_inversion([l.replace("(low then at prio 1)", "(low then at prio 3)") for l in lines])
        self.assertEqual([k for k, ok in checks.items() if not ok], ["timeouts: low back at 1 once high gave up on the mutex"])
        # A wait that never timed out: high got the lock in the end, after low's 3 ms.
        log = INVERSION_LOG.replace("mutex gave up 3/3 after 1028-1036", "mutex gave up 2/3 after 1028-2188")
        _, checks = hil.check_inversion(log.splitlines())
        self.assertFalse(checks["timeouts: high gave up in every timeout round"])
        self.assertFalse(checks["timeouts: high gives up <= 1100 us after asking"])
        # A timeout that fired on the tick high asked on instead of the next one.
        log = INVERSION_LOG.replace("semaphore gave up 3/3 after 1020-1028", "semaphore gave up 3/3 after 36-1028")
        _, checks = hil.check_inversion(log.splitlines())
        self.assertFalse(checks["timeouts: not before the deadline"])
        # A firmware without the timeout rounds (the line ends after "rounds each").
        _, checks = hil.check_inversion([l.split("; 1 ms")[0] for l in lines])
        self.assertFalse(checks["timeouts: every line has them"])
        self.assertFalse(checks["timeouts: high gave up in every timeout round"])

    def test_preempt(self):
        _, checks = hil.check_preempt(["mega-rtos bench-preempt: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)"])
        self.assertTrue(all(checks.values()), checks)
        _, checks = hil.check_preempt(BENCH_LOG.splitlines())
        self.assertFalse(checks["banner"])


class TestVcdAnalysis(unittest.TestCase):
    def test_synthetic(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "t.vcd"
            synthetic_vcd(path)
            r = la.analyze(path)
        self.assertAlmostEqual(r["hw_tick"]["mean_us"], 1000.0, places=3)
        self.assertAlmostEqual(r["sw_tick"]["stdev_us"], 0.0, places=3)
        self.assertEqual(r["mega_clock_hz"], 16_000_000)
        self.assertAlmostEqual(r["isr_latency_us"]["median"], 6.0, places=3)
        self.assertAlmostEqual(r["tasks"]["3"]["time_pct"], 10.0, delta=0.2)
        self.assertEqual(r["tasks"]["3"]["runs"], 199)
        self.assertNotIn("preempt_us", r)

    def test_tickless(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "t.vcd"
            synthetic_tickless_vcd(path)
            r = la.analyze(path)
        self.assertEqual(r["tick_gaps_ms"], {"1": 29, "37": 10, "60": 10})
        self.assertAlmostEqual(r["tick_period_us"], 1010.0, places=3)
        self.assertEqual(r["mega_clock_hz"], 15_841_584)
        self.assertAlmostEqual(r["hw_tick"]["mean_us"], 1010.0, places=3)
        self.assertEqual(r["hw_tick"]["count"], 29)
        self.assertAlmostEqual(r["isr_latency_us"]["median"], 9.0, places=3)

    def test_preempt(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "p.vcd"
            synthetic_preempt_vcd(path)
            r = la.analyze(path, preempt=True)
        p = r["preempt_us"]
        self.assertEqual(p["tick_to_task_running"]["count"], 20)
        self.assertAlmostEqual(p["tick_to_task_running"]["median"], 28.0, places=3)
        self.assertAlmostEqual(p["tick_to_id_change"]["median"], 20.0, places=3)
        self.assertAlmostEqual(r["isr_latency_us"]["median"], 10.0, places=3)
        # The timeline ignores D4 and sees only tasks 1 and 2 taking turns.
        self.assertEqual(sorted(r["tasks"]), ["1", "2"])

    def test_inversion(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "i.vcd"
            synthetic_inversion_vcd(path)
            r = la.analyze(path, inversion=True)
        w = r["lock_waits"]
        self.assertEqual(w["medium ran"]["rounds"], 3)
        self.assertAlmostEqual(w["medium ran"]["wait_us"]["median"], 22_000.0, places=3)
        self.assertAlmostEqual(w["medium ran"]["ran_us_median"]["2"], 20_000.0, places=3)
        self.assertEqual(w["medium kept out"]["rounds"], 3)
        self.assertAlmostEqual(w["medium kept out"]["wait_us"]["median"], 2000.0, places=3)
        self.assertNotIn("2", w["medium kept out"]["ran_us_median"])
        # The last round's give-up is the last pick of high, so all 6 timeout rounds pair up.
        self.assertEqual(w["gave up"]["rounds"], 6)
        self.assertAlmostEqual(w["gave up"]["wait_us"]["median"], 1000.0, places=3)
        self.assertNotIn("2", w["gave up"]["ran_us_median"])

    def test_inversion_capture_starting_mid_wait(self):
        # Starting after round 0's request: its acquisition at 24 ms, then the next
        # round's request at 101 ms, must not count as a 77 ms wait.
        timeline = [(0.0, 1), (0.024, 3), (0.0242, 0), (0.101, 3), (0.10101, 1), (0.103, 3)]
        w = la.lock_waits(timeline)
        self.assertEqual(list(w), ["medium kept out"])
        self.assertEqual(w["medium kept out"]["rounds"], 1)
        self.assertAlmostEqual(w["medium kept out"]["wait_us"]["median"], 2000.0, places=3)


class TestGuard(unittest.TestCase):
    def test_study_processes(self):
        self.assertTrue(guard._is_busy("python.exe", r"python -u harness\chain.py blocks\a.json --attended"))
        self.assertTrue(guard._is_busy("python3.12.exe", "python harness/campaign.py blocks/a.json"))
        self.assertTrue(guard._is_busy("sigrok-cli.exe", "sigrok-cli --driver fx2lafw"))

    def test_bystanders(self):
        # A shell whose command line only mentions the scripts must not count.
        self.assertFalse(guard._is_busy("bash.exe", "while tasklist | grep chain.py; do sleep 15; done"))
        self.assertFalse(guard._is_busy("python.exe", "python tools/hil.py --mode demo"))


if __name__ == "__main__":
    unittest.main()
