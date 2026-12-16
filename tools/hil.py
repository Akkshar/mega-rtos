"""Hardware-in-the-loop test: flash the Mega, read its serial output, check the numbers.

    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-demo.elf --mode demo
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-bench.elf --mode bench
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-preempt.elf --mode preempt
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-inversion.elf --mode inversion
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-overflow.elf --mode overflow
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-prims.elf --mode prims

Prints a JSON summary of the parsed metrics and exits 0 if every check passes,
1 if one fails, 2 if flashing or the serial port failed, 3 if guard.py refused.
Besides correctness, the checks include performance gates (GATES in hil.py): a run that
comes out slower than the board measures now, by more than a small margin, fails.
The line formats come from src/demo.rs, src/bench.rs, src/inversion.rs, src/overflow.rs
and sched.rs's stack overflow report.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

import guard

STACK_SIZE = 320  # sched.rs
GUARD = 4  # sched.rs: the bottom bytes of each stack that `next_task` checks
STACK_HEADROOM = 32  # bytes that must stay unused on every task stack
RX_SLOTS = 16  # uart.rs: the receive queue's slots
# What the demo run types: `t`, which the shell answers with `top`, and spaces it ignores.
# The spaces arrive in 4 ms while the shell prints `top` for about 50 ms, so the queue
# fills behind the `t` (already taken out) and the receive interrupt, which can't wait
# for room, must drop the rest: 23 - 16 = 7.
KEY_BURST = b"t" + b" " * 23

# Performance gates: each is what the board measures now plus a small margin, so a run
# that crosses one means the code got slower. The cycle counts come from Timer3 and are
# the same on every run, so the margins can be tight. A change that is meant to move a
# number updates its gate in the same commit. Override one with --gate NAME=VALUE.
GATES = {
    # bench: yield_now() round trip between two tasks. 605 now (609 until the benchmark timed
    # one call at a time, 2026-12-16), 559 before every switch
    # checked the stack guard; 664 before yield_now saved a short frame, 802 before the
    # range loops in pick(), 1 464 before the `% TASKS` fix.
    "round_trip_min_cycles": 650,
    # bench: the slowest round in a report, the one the tick interrupt lands in. 895 now,
    # 849 before the stack guard, 950 before the short frame.
    "round_trip_max_cycles": 970,
    # bench: uncontended semaphore take + give, 35 now (47 with the loop counter in the
    # window); 106-109 while every give scanned the tasks for waiters.
    "semaphore_cycles": 50,
    # bench: uncontended mutex lock + unlock, 48 now (70 with the semaphore's bookkeeping in
    # the window); 154 without the waiter count's fast path.
    "mutex_cycles": 70,
    # bench: uncontended queue send + receive of a 2-byte item, 81 now (90 with the loop
    # counter in the window).
    "queue_cycles": 100,
    # bench: a task notifying itself and taking the bit, 93 now (100 timed in a loop): both
    # halves index the task's 4-byte bits and mask.
    "notify_cycles": 115,
    # demo: consumer's worst wake-up after the producer's send, 148 us now: on the ticks
    # the timer daemon (same priority, runs first) wakes on too to run `blink`. 88 us on
    # the others. 124 us while `blink` was a task that slept: the daemon waits on a
    # notification with a deadline and scans its table after each callback (168 us with
    # three scans per wake, 156 with two, 148 since the table keeps its last answer).
    "wake_latency_us": 180,
    # demo: the receive interrupt that `t` raises -> the shell running, 68 us now (72 for a
    # while after timeouts, 64 before the receive queue; the stamp counts in 4 us steps). The
    # interrupt asks for the switch through INT6; without it the shell would wait for
    # the next tick that switches, milliseconds later.
    "key_latency_us": 100,
    # demo: CPU busy in the busiest second after start-up, 1.22 % now (1.28 % in earlier
    # runs; 1.07 % before the producer's bursts, 1.24 % before the 24-byte key burst).
    "busy_pct": 2.0,
    # demo: tick interrupts per second, 18 now (26 in the second the shell prints `top`);
    # 1 000 before tickless idle.
    "ticks_per_s": 30,
    # inversion: high's wait for the mutex, 2 184 us now (low's last 2 ms of work);
    # 2 180 before timeouts.
    "mutex_wait_us": 2300,
    # inversion: high's wait for the semaphore must still show the inversion (22 676 us
    # now, medium's 20 ms inside it). A lower bound: this one checks the scenario.
    "semaphore_wait_us_min": 15000,
    # inversion: high asks just after a tick and gives up 1 ms later, 1 024 us
    # (semaphore) and 1 032 us (mutex) now: the deadline tick, undoing the wait, the
    # switch back to high.
    "timeout_us_max": 1100,
    # prims: a notify to a higher-priority waiting task -> that task running, 48-52 us
    # now (a semaphore give, the same way: 48 us).
    "notify_wake_us": 64,
    # prims: the timer daemon (above every other task) running a 10 ms timer's callback,
    # after the tick it expired on: 96 us now, on every run (the tick that ends idle's
    # stretched period undoes the daemon's timed wait, the switch; the table answers from
    # its last scan). 104 us while it scanned again on every wake; 96 us also before the
    # image had six timers (two more to scan) and seven tasks.
    "timer_late_us": 120,
    # prims: Timer3's compare C interrupt -> the task its give woke running, 76 us now
    # (the handler, INT6, the switch); 72 us with seven tasks, before the eighth.
    "isr_give_wake_us": 90,
    # prims: the same for a set that wakes two tasks, to the first of them: 112 us now
    # (104 with seven tasks). The handler wakes both (an out-of-line scan over the tasks,
    # ~30 us more than the give's); deferring the set to the timer daemon, as FreeRTOS
    # does, made it 160 us, with seven.
    "isr_set_wake_us": 130,
}

# Every image prints this first (src/main.rs). Two in one capture mean the board
# restarted while it ran. That was all the bench reset bug (README) showed on the serial
# port: bench lines kept coming, between banners, and some banners came out garbled
# ("0 tasks, 161 ms slices, UART 16842751 baud"), so only the fixed text is matched.
BANNER = re.compile(r"\d+ tasks, \d+ ms slices")

# Task 2 was `blink` until the timer daemon took over its LED (2026-12-09).
TASK_NAMES = ["idle", "report", "timers", "consumer", "producer", "shell"]
REPORT = re.compile(
    r"t=(\d+) ms\s+busy (\d+)\.(\d\d)%\s+switches/s=(\d+)\s+ticks/s=(\d+)\s+uart irq/s=(\d+)\s+"
    r"stack: idle (\d+) report (\d+) (?:blink|timers) (\d+) consumer (\d+) producer (\d+) shell (\d+) B"
)
TOP = re.compile(r"top: t=(\d+) ms, CPU over the last (\d+) ms")
TOP_ROW = re.compile(r"^\s+(\d) (\w+)\s+(\d+) (\w+)\s+(\d+)\.(\d\d)\s+(\d+) B$")
KEY = re.compile(r"key: shell ran (\d+) us after the receive interrupt")
RX = re.compile(r"rx: (\d+) bytes, (\d+) dropped \(queue full\)")
EVENT = re.compile(
    r"event (\d+): woke (\d+) us after send \(worst (\d+) us\), (\d+) in bursts, (\d+) out of sequence"
)
BENCH = re.compile(r"bench: yield round trip min (\d+) avg (\d+) max (\d+) cycles")
# Before the queue (2026-12-08) the line ended after the mutex, and before task
# notifications (2026-12-09) after the queue; the tests replay such logs.
LOCKS = re.compile(
    r"bench: uncontended semaphore take\+give min (\d+), mutex lock\+unlock min (\d+)"
    r"(?:, queue send\+receive min (\d+))?(?:, notify\+wait min (\d+))? cycles"
)
OVERFLOW = re.compile(r"stack overflow: task (\d+) wrote into the last (\d+) bytes of its (\d+) B stack")
DIVE = re.compile(r"overflow test: (\d+) levels deep, stack (\d+) B")
CHECKED_IN = re.compile(r"watchdog test: worker checked in (\d+) times, t=(\d+) ms")
PAUSED = re.compile(r"watchdog test: worker paused (\d+) ms unwatched, t=(\d+) ms")
STOPPED = re.compile(r"watchdog test: worker stops checking in at t=(\d+) ms")
WDT_NOTE = re.compile(r"watchdog reset: task (\d+) missed its check-in \(deadline tick (\d+), noticed at (\d+)\)")
WDT_PERIOD_MS = 200  # src/watchdog_test.rs: worker's period
WDT_LOOK_MS = 100  # src/watchdog.rs CHECK_EVERY: the most a missed deadline can go unnoticed
# src/pid.rs prints a line per round, four rounds to a pass.
PID_LINE = re.compile(r"pid: round (\d), ([a-z ,]+): mean error (\d+)\.(\d) units, (\d+) of (\d+) samples late, "
                      r"the latest (\d+) us after its tick")
PID_PASSES = 2
# What the PC predicts for each round (kernel/src/control.rs,
# late_starts_cost_error_that_timing_each_step_doesnt_win_back): mean error in tenths of a
# unit, and samples late. Round 4 must come out as round 1. Keep the two in sync.
PID_EXPECTED = {1: (435, 0), 2: (594, 161), 3: (609, 161), 4: (435, 0)}
# src/suspend.rs prints these seven lines each round; each yes/no is a check of its own.
SUSPEND_ROUNDS = 3
SUSPEND_LINES = [
    ("notify", re.compile(r"suspend: a notified task waited for resume (yes|no), then ran at once (yes|no) after (\d+) us"), [
        "suspend: a suspended task doesn't run when notified",
        "suspend: resume runs a higher priority task before it returns",
    ]),
    ("self", re.compile(r"suspend: a task that suspended itself ran on only once resumed (yes|no)"), [
        "suspend: a task that suspends itself stops there until resumed",
    ]),
    ("sleep", re.compile(r"suspend: a sleep resumed early ran on time (yes|no), one resumed late ran at once (yes|no)"), [
        "suspend: a sleep resumed before its deadline still ends on it",
        "suspend: a sleep resumed after its deadline ends at once",
    ]),
    ("busy", re.compile(r"suspend: a busy task stopped dead (yes|no) and went on (yes|no)"), [
        "suspend: a busy task stops in the middle of its loop",
        "suspend: and goes on after resume",
    ]),
    ("mutex", re.compile(r"suspend: a mutex waiter's lent priority was taken back (yes|no), unlock passed it over (yes|no), "
                         r"resume handed it over (yes|no)"), [
        "suspend: suspending a mutex waiter takes its lent priority back",
        "suspend: unlock doesn't hand a mutex to a suspended waiter",
        "suspend: resume hands over a mutex freed meanwhile",
    ]),
    ("delete", re.compile(r"suspend: a deleted task stayed gone (yes|no), a give past a deleted waiter stayed in the semaphore (yes|no)"), [
        "delete: a task that deleted itself never runs again",
        "delete: a deleted waiter takes no give",
    ]),
    ("create", re.compile(r"suspend: new tasks took deleted tasks' slots with fresh stacks (yes|no), a third found none (yes|no), "
                          r"they ran at their priority (yes|no), one above the caller ran at once (yes|no), create took (\d+) us"), [
        "create: a new task takes a deleted task's slot, on a fresh stack",
        "create: finds no slot when every one is taken",
        "create: a new task below the caller runs once the caller waits",
        "create: a new task above the caller runs before create returns",
    ]),
]
INVERSION = re.compile(
    r"inversion: semaphore wait (\d+)-(\d+) us \(low at prio (\d+)\), "
    r"mutex wait (\d+)-(\d+) us \(low at prio (\d+)\), (\d+) rounds each"
)
# The prims build's four lines per round (src/prims.rs).
PRIMS_NOTIFY = re.compile(
    r"prims: notify switched at once (yes|no), other bit kept (yes|no), "
    r"wake (\d+) us \(semaphore (\d+) us\), (\d+) ms timeout after (\d+) us"
)
PRIMS_EVENTS = re.compile(
    r"prims: events one set woke a then b (yes|no), both got the bits (yes|no), "
    r"cleared on exit (yes|no), (\d+) ms timeout after (\d+) us"
)
PRIMS_RECURSIVE = re.compile(
    r"prims: recursive mutex locked again by its owner (yes|no), waiter lent priority 3 (yes|no), "
    r"still so after two of three unlocks (yes|no), handed over at the third and freed (yes|no)"
)
PRIMS_STREAM = re.compile(
    r"prims: stream buffer slept to the trigger level (yes|no), took 2 bytes below it at its timeout (yes|no), "
    r"passed 20 bytes through 8 in order (yes|no), woke for 4 from an interrupt (yes|no) after (\d+) us"
)
PRIMS_TIMERS = re.compile(
    r"prims: timers (\d+) runs of 100, late max (\d+) us, stopped (yes|no); "
    r"one-shot once (yes|no) after (\d+) us; earlier start woke the daemon (yes|no) after (\d+) us"
)
PRIMS_EDGE = re.compile(
    r"prims: edge wakes (\d+) of (\d+) in a (\d+) ms stretch, now\(\) off after (\d+), "
    r"by up to (\d+) ticks; boundary passed mid-cut (\d+) times"
)
# Since 2026-12-10: give, set, timer start and stop from Timer3's compare C interrupt.
PRIMS_ISR = re.compile(
    r"prims: from an interrupt, now\(\) (?P<stale_give>\d+) / (?P<stale_set>\d+) / (?P<stale_start>\d+) / "
    r"(?P<stale_stop>\d+) ticks stale: give woke c (?P<give_ok>yes|no) after (?P<give_us>\d+) us; "
    r"set woke c then d (?P<set_ok>yes|no) after (?P<set_us>\d+) / (?P<set2_us>\d+) us, "
    r"both got the bit (?P<got>yes|no), cleared (?P<cleared>yes|no); "
    r"a (?P<after_ms>\d+) ms timer started ran (?P<start_ok>yes|no) after (?P<start_us>\d+) us; "
    r"a stopped one ran (?P<stopped_runs>\d+) times"
)
# The give, set, start and stop interrupts come 3.5, 7.5, 7.5 and 5.5 ms into the wait
# (prims.rs `from_isr`), so in an unbroken stretch now() is this many ticks behind.
ISR_STALE = (3, 7, 7, 5)
# The same line goes on with the timeout rounds (since 2026-12-08).
TIMEOUTS = re.compile(
    r"(\d+) ms timeouts: semaphore gave up (\d+)/(\d+) after (\d+)-(\d+) us, "
    r"mutex gave up (\d+)/(\d+) after (\d+)-(\d+) us \(low then at prio (\d+)\)"
)


def find_avrdude():
    """avrdude and its config: $AVRDUDE, then PATH, then the Arduino CLI's copy."""
    exe = os.environ.get("AVRDUDE") or shutil.which("avrdude")
    if not exe:
        tools = Path(os.environ.get("LOCALAPPDATA", "")) / "Arduino15/packages/arduino/tools/avrdude"
        candidates = sorted(tools.glob("*/bin/avrdude*"))
        exe = str(candidates[-1]) if candidates else None
    if not exe:
        sys.exit("avrdude not found: set AVRDUDE or put it on PATH")
    conf = Path(exe).resolve().parent.parent / "etc" / "avrdude.conf"
    return exe, conf if conf.exists() else None


def flash(port, elf):
    exe, conf = find_avrdude()
    cmd = [exe, "-patmega2560", "-cwiring", f"-P{port}", "-b115200", "-D", f"-Uflash:w:{elf}:e"]
    if conf:
        cmd.insert(1, f"-C{conf}")
    for attempt in (1, 2):
        result = subprocess.run(cmd, capture_output=True, text=True)
        if result.returncode == 0:
            return
        print(f"avrdude attempt {attempt} failed:\n{result.stderr[-600:]}", file=sys.stderr)
        time.sleep(2)
    print("flashing failed: if it says stk500v2_getsync, unplug and replug the Mega", file=sys.stderr)
    sys.exit(2)


def capture(port, baud, seconds, key_after=None):
    """Serial lines for `seconds`. With `key_after=(pattern, n, key)`, sends `key` once the
    n-th line matching `pattern` has arrived: the demo's shell answers `t` after the second
    report with a top table, and the watchdog image's worker stops checking in on `h`."""
    import serial  # pyserial

    try:
        # Opening the port asserts DTR, which resets the Mega: we see it from the banner.
        with serial.Serial(port, baud, timeout=0.5) as ser:
            end = time.monotonic() + seconds
            lines, seen = [], 0
            while time.monotonic() < end:
                raw = ser.readline()
                if raw:
                    line = raw.decode("ascii", "replace").rstrip()
                    lines.append(line)
                    if key_after:
                        pattern, n, key = key_after
                        seen += bool(pattern.search(line))
                        if seen == n:
                            ser.write(key)
                            key_after = None
            return lines
    except serial.SerialException as e:
        print(f"serial port {port}: {e} (is deskled or a serial monitor holding it?)", file=sys.stderr)
        sys.exit(2)


def booted(lines, image):
    """The checks every mode shares: `image`'s banner is there, the board didn't restart,
    and no task overran its stack (sched.rs halts with a report if one does)."""
    return {
        "banner": any(f"mega-rtos {image}" in l for l in lines),
        "booted once (no restarts)": sum(bool(BANNER.search(l)) for l in lines) == 1,
        "no stack overflow reported": not any(OVERFLOW.search(l) for l in lines),
    }


def parse_top(lines):
    """The first top table in the log: {"ms": interval, "rows": {name: {...}}}, or None."""
    for i, line in enumerate(lines):
        head = TOP.search(line)
        if not head:
            continue
        rows = {}
        for row in lines[i + 2:i + 2 + len(TASK_NAMES)]:
            m = TOP_ROW.match(row)
            if m:
                rows[m[2]] = {
                    "id": int(m[1]), "prio": int(m[3]), "state": m[4],
                    "cpu_pct": int(m[5]) + int(m[6]) / 100, "stack": int(m[7]),
                }
        return {"ms": int(head[2]), "rows": rows}
    return None


def check_demo(lines, gates=GATES):
    max_latency_us, max_busy, max_ticks = gates["wake_latency_us"], gates["busy_pct"], gates["ticks_per_s"]
    reports = [m for m in map(REPORT.search, lines) if m]
    events = [m for m in map(EVENT.search, lines) if m]
    top = parse_top(lines)
    rx = next((m for m in map(RX.search, lines) if m), None)
    # The first report covers the start-up second, so judge the steady state after it.
    steady = reports[1:]
    metrics = {
        "reports": len(reports),
        "events": int(events[-1].group(1)) if events else 0,
        "busy_pct_max": max((int(m[2]) + int(m[3]) / 100 for m in steady), default=None),
        "switches_per_s": [int(m[4]) for m in steady],
        "ticks_per_s": [int(m[5]) for m in steady],
        "uart_irq_per_s": [int(m[6]) for m in steady],
        "stack_used": dict(zip(
            TASK_NAMES,
            [max(int(m[i]) for m in reports) for i in range(7, 13)] if reports else [None] * 6,
        )),
        "top": top,
        "wake_latency_us_last": int(events[-1].group(2)) if events else None,
        "wake_latency_us_worst": int(events[-1].group(3)) if events else None,
        "events_in_bursts": int(events[-1].group(4)) if events else 0,
        "events_out_of_sequence": int(events[-1].group(5)) if events else None,
        "key_latency_us": [int(m[1]) for m in map(KEY.search, lines) if m],
        "rx_bytes": int(rx[1]) if rx else None,
        "rx_dropped": int(rx[2]) if rx else None,
    }
    burst, dropped = len(KEY_BURST), len(KEY_BURST) - 1 - RX_SLOTS
    checks = {
        **booted(lines, "M5 demo"),
        "at least 3 reports": len(reports) >= 3,
        "events arrive (~10/s)": metrics["events"] >= 10,
        f"busy <= {max_busy}%": metrics["busy_pct_max"] is not None and metrics["busy_pct_max"] <= max_busy,
        f"stack headroom >= {STACK_HEADROOM} B": bool(reports)
        and all(v <= STACK_SIZE - STACK_HEADROOM for v in metrics["stack_used"].values()),
        f"worst wake latency <= {max_latency_us} us": metrics["wake_latency_us_worst"] is not None
        and metrics["wake_latency_us_worst"] <= max_latency_us,
        # Once a second the producer sends two more events than the queue holds, so it
        # must wait for room; a queue that dropped or overwrote one would break the order.
        "queue: bursts overfill it, nothing lost or reordered": metrics["events_in_bursts"] > 0
        and metrics["events_out_of_sequence"] == 0,
        # Tickless idle: the tick only interrupts while tasks run or one is due, not
        # 1000 times a second.
        f"ticks/s <= {max_ticks}": bool(metrics["ticks_per_s"])
        and max(metrics["ticks_per_s"]) <= max_ticks,
        # The shell answered `t` (sent by `capture`) with every task.
        "top lists every task": bool(top) and sorted(top["rows"]) == sorted(TASK_NAMES),
        # Every 4 µs is charged to some task, so the shares add up to 100 %.
        "top CPU adds up to 100 +- 1 %": bool(top) and bool(top["rows"])
        and abs(sum(r["cpu_pct"] for r in top["rows"].values()) - 100) <= 1,
        f"key wake latency <= {gates['key_latency_us']} us": bool(metrics["key_latency_us"])
        and max(metrics["key_latency_us"]) <= gates["key_latency_us"],
        # The receive interrupt sends each byte with send_from_isr, which never waits: of
        # the burst, the key and RX_SLOTS spaces fit, the rest is dropped and counted.
        f"receive queue: a {burst}-byte burst keeps {burst - dropped}, drops {dropped}":
        (metrics["rx_bytes"], metrics["rx_dropped"]) == (burst, dropped),
    }
    return metrics, checks


def check_bench(lines, gates=GATES):
    rows = [m for m in map(BENCH.search, lines) if m]
    locks = [m for m in map(LOCKS.search, lines) if m]
    mins, maxes = [int(m[1]) for m in rows], [int(m[3]) for m in rows]
    sems, mutexes = [int(m[1]) for m in locks], [int(m[2]) for m in locks]
    queues = [int(m[3]) for m in locks if m[3]]
    notifies = [int(m[4]) for m in locks if m[4]]
    metrics = {
        "rounds_reported": len(rows),
        "round_trip_cycles_min": min(mins, default=None),
        # One value per report line: the average and the slowest round of that line.
        "round_trip_cycles_avg": [int(m[2]) for m in rows],
        "round_trip_cycles_max": maxes,
        "per_switch_us_min": round(min(mins) / 2 / 16, 2) if mins else None,
        "semaphore_take_give_cycles_min": min(sems, default=None),
        "mutex_lock_unlock_cycles_min": min(mutexes, default=None),
        "queue_send_receive_cycles_min": min(queues, default=None),
        "notify_wait_cycles_min": min(notifies, default=None),
    }
    g = gates
    checks = {
        **booted(lines, "bench"),
        "at least 2 bench lines": len(rows) >= 2,
        f"round trip min <= {g['round_trip_min_cycles']} cycles": bool(mins)
        and min(mins) <= g["round_trip_min_cycles"],
        f"slowest round <= {g['round_trip_max_cycles']} cycles": bool(maxes)
        and max(maxes) <= g["round_trip_max_cycles"],
        f"semaphore take+give <= {g['semaphore_cycles']} cycles": bool(sems)
        and min(sems) <= g["semaphore_cycles"],
        f"mutex lock+unlock <= {g['mutex_cycles']} cycles": bool(mutexes)
        and min(mutexes) <= g["mutex_cycles"],
        f"queue send+receive <= {g['queue_cycles']} cycles": bool(queues)
        and min(queues) <= g["queue_cycles"],
        f"notify+wait <= {g['notify_cycles']} cycles": bool(notifies)
        and min(notifies) <= g["notify_cycles"],
    }
    return metrics, checks


def check_overflow(lines):
    """The overflow build's task dives 3 bytes deeper each round, one byte less than the
    guard (src/overflow.rs), so the guard check must halt the board on the first round
    whose deepest point reached the guard: not before (a false alarm), not after."""
    dives = [(int(m[1]), int(m[2])) for m in map(DIVE.search, lines) if m]
    reports = [(i, m) for i, m in enumerate(map(OVERFLOW.search, lines)) if m]
    limit = STACK_SIZE - GUARD  # the most a task may use without touching the guard
    metrics = {
        "dives": len(dives),
        "levels_last": dives[-1][0] if dives else None,
        # The deepest stack use after the last dive before the report, and after the one
        # that set it off.
        "stack_before_report": dives[-2][1] if len(dives) >= 2 else None,
        "stack_reported": dives[-1][1] if dives else None,
        "reported_task": int(reports[0][1][1]) if reports else None,
    }
    checks = booted(lines, "overflow")
    del checks["no stack overflow reported"]
    checks.update({
        "the overflow is reported once, for task 1": len(reports) == 1 and metrics["reported_task"] == 1,
        # Halted: nothing after the report, although the task printed every 20 ms before it.
        "halted after the report": bool(reports) and reports[0][0] == len(lines) - 1,
        f"caught on the first dive into the guard (past {limit} B)": len(dives) >= 2
        and metrics["stack_before_report"] <= limit < metrics["stack_reported"],
    })
    return metrics, checks


def check_watchdog(lines):
    """The watchdog build's worker (src/watchdog_test.rs) checks in every 50 ms with a 200 ms
    period and pauses once for 400 ms, unwatched. hil sends `h` after the pause line, and the
    worker stops checking in. The board must restart exactly once, after that, and the next
    boot must print the watchdog's note: task 1, a deadline one period after the last
    check-in, noticed within 100 ms of it. Then the worker runs as before."""
    banners = [i for i, l in enumerate(lines) if BANNER.search(l)]
    stops = [(i, m) for i, m in enumerate(map(STOPPED.search, lines)) if m]
    notes = [(i, m) for i, m in enumerate(map(WDT_NOTE.search, lines)) if m]
    pauses = [i for i, l in enumerate(lines) if PAUSED.search(l)]
    restart = banners[1] if len(banners) >= 2 else None
    stop_at = int(stops[0][1][1]) if stops else None
    task, deadline, noticed = (int(notes[0][1][g]) for g in (1, 2, 3)) if notes else (None,) * 3
    metrics = {
        "boots": len(banners),
        "stopped_at_ms": stop_at,
        "note": None if task is None else {"task": task, "deadline": deadline, "noticed": noticed},
        # The last check-in was in the tick the stop line prints, or the one before.
        "deadline_after_stop_ms": None if task is None or stop_at is None else deadline - stop_at,
        "noticed_after_deadline_ms": None if task is None else noticed - deadline,
    }
    first_boot = lambda i: restart is None or i < restart
    checks = booted(lines, "watchdog")
    del checks["booted once (no restarts)"]
    checks.update({
        "the 400 ms unwatched pause didn't restart the board": bool(pauses) and first_boot(pauses[0])
        and bool(stops) and pauses[0] < stops[0][0],
        "the worker stopped checking in once, on the first boot": len(stops) == 1 and first_boot(stops[0][0]),
        "restarted exactly once, after it stopped": len(banners) == 2 and bool(stops) and stops[0][0] < restart,
        "the next boot printed the note, for task 1 (worker)": len(notes) == 1 and notes[0][0] == restart + 1
        and task == 1,
        f"the deadline was {WDT_PERIOD_MS} ms after the last check-in": metrics["deadline_after_stop_ms"]
        in (WDT_PERIOD_MS - 1, WDT_PERIOD_MS),
        f"noticed within {WDT_LOOK_MS} ms of the deadline": metrics["noticed_after_deadline_ms"] is not None
        and 1 <= metrics["noticed_after_deadline_ms"] <= WDT_LOOK_MS,
        "the worker checks in again after the restart": restart is not None
        and any(CHECKED_IN.search(l) for l in lines[restart:]),
    })
    return metrics, checks


def check_suspend(lines):
    """The suspend build's driver (src/suspend.rs) suspends, resumes and deletes the other
    tasks and prints, each round, what each did about it."""
    found = {key: [m for m in map(rx.search, lines) if m] for key, rx, _ in SUSPEND_LINES}
    rounds = min((len(rows) for rows in found.values()), default=0)
    wake = [int(m[3]) for m in found["notify"]]
    create = [int(m[5]) for m in found["create"]]
    metrics = {"rounds": rounds, "resume_wake_us": [min(wake), max(wake)] if wake else None,
               "create_us": [min(create), max(create)] if create else None}
    checks = booted(lines, "suspend")
    checks[f"at least {SUSPEND_ROUNDS} rounds"] = rounds >= SUSPEND_ROUNDS
    for key, _, names in SUSPEND_LINES:
        for group, name in enumerate(names, start=1):
            checks[name] = bool(found[key]) and all(m[group] == "yes" for m in found[key])
    return metrics, checks


def check_pid(lines):
    """The pid build (src/pid.rs) runs a PID loop on a simulated plant in four rounds: alone,
    below a task that takes the CPU in bursts (assuming the 10 ms step, then timing each
    one), and above it. Each line gives the round's mean error and how many samples started
    late. The rounds are deterministic, so every pass must print the same numbers, and they
    must be the ones the PC predicts from the same code."""
    rows = {}
    for m in map(PID_LINE.search, lines):
        if m:
            rows.setdefault(int(m[1]), []).append(
                {"error": int(m[3]) * 10 + int(m[4]), "late": int(m[5]), "samples": int(m[6]),
                 "latest_us": int(m[7])})
    passes = min((len(rows.get(n, [])) for n in PID_EXPECTED), default=0)
    metrics = {"passes": passes}
    for n in PID_EXPECTED:
        r = rows.get(n, [])
        metrics[f"round{n}_error_tenths"] = sorted({x["error"] for x in r})
        metrics[f"round{n}_late"] = sorted({x["late"] for x in r})
        metrics[f"round{n}_latest_us"] = [min(x["latest_us"] for x in r), max(x["latest_us"] for x in r)] if r else None

    def first(n, key):
        return rows[n][0][key] if rows.get(n) else None

    same = passes > 0 and all(len({(x["error"], x["late"]) for x in rows[n]}) == 1 for n in PID_EXPECTED)
    alone, below, timed = first(1, "error"), first(2, "error"), first(3, "error")
    checks = booted(lines, "pid")
    checks[f"pid: at least {PID_PASSES} passes of the four rounds"] = passes >= PID_PASSES
    checks["pid: every pass prints the same numbers"] = same
    checks["pid: alone, every sample starts in its own tick"] = passes > 0 and all(x["late"] == 0 for x in rows[1])
    checks["pid: below the bursts, samples start late"] = passes > 0 and all(x["late"] > 0 for x in rows[2])
    checks["pid: late starts cost at least 15 % more error"] = passes > 0 and below * 100 >= alone * 115
    checks["pid: timing each step doesn't win that back"] = passes > 0 and timed * 100 >= alone * 110
    checks["pid: above the bursts, every sample starts in its own tick"] = passes > 0 and all(
        x["late"] == 0 for x in rows[4])
    checks["pid: above the bursts, the error is exactly round 1's"] = passes > 0 and all(
        x["error"] == alone for x in rows[4])
    checks["pid: the numbers are the ones the PC predicts"] = same and all(
        (first(n, "error"), first(n, "late")) == want for n, want in PID_EXPECTED.items())
    return metrics, checks


def check_preempt(lines):
    """The bench-preempt build prints only its banner: its tasks spin without yielding,
    and the switch timing comes from the logic analyser (la.py analyze --preempt)."""
    return {}, booted(lines, "bench-preempt")


def check_inversion(lines, gates=GATES):
    """The inversion build takes turns between a semaphore and a mutex as the lock between
    low, medium and high (src/inversion.rs). With the semaphore, medium's 20 ms run lands
    in high's wait; with the mutex, low inherits high's priority and the wait is about
    2 ms. Then both again with a 1 ms timeout: high must give up every time, after about
    1 ms, and low must be back at priority 1 once high stops waiting for its mutex."""
    max_mutex_wait_us, min_semaphore_wait_us = gates["mutex_wait_us"], gates["semaphore_wait_us_min"]
    max_timeout_us = gates["timeout_us_max"]
    rows = [m for m in map(INVERSION.search, lines) if m]
    timeouts = [m for m in map(TIMEOUTS.search, lines) if m]
    gave_up = lambda g, n: [sum(int(m[g]) for m in timeouts), sum(int(m[n]) for m in timeouts)]
    after = lambda lo, hi: [min((int(m[lo]) for m in timeouts), default=None), max((int(m[hi]) for m in timeouts), default=None)]
    metrics = {
        "lines": len(rows),
        "semaphore_wait_us": [min((int(m[1]) for m in rows), default=None), max((int(m[2]) for m in rows), default=None)],
        "mutex_wait_us": [min((int(m[4]) for m in rows), default=None), max((int(m[5]) for m in rows), default=None)],
        "low_prio_semaphore": sorted({int(m[3]) for m in rows}),
        "low_prio_mutex": sorted({int(m[6]) for m in rows}),
        "timeout_ms": sorted({int(m[1]) for m in timeouts}),
        "semaphore_gave_up": gave_up(2, 3),
        "semaphore_gave_up_after_us": after(4, 5),
        "mutex_gave_up": gave_up(6, 7),
        "mutex_gave_up_after_us": after(8, 9),
        "low_prio_after_timeout": sorted({int(m[10]) for m in timeouts}),
    }
    every = lambda pair: pair[1] > 0 and pair[0] == pair[1]
    ms = metrics["timeout_ms"][0] if len(metrics["timeout_ms"]) == 1 else None
    soonest = min(metrics["semaphore_gave_up_after_us"][0] or 0, metrics["mutex_gave_up_after_us"][0] or 0)
    latest = max(metrics["semaphore_gave_up_after_us"][1] or 0, metrics["mutex_gave_up_after_us"][1] or 0)
    checks = {
        **booted(lines, "inversion"),
        "at least 2 inversion lines": len(rows) >= 2,
        # Without inheritance medium's 20 ms lands in high's wait. If it doesn't, the
        # scenario isn't showing what it is meant to.
        f"semaphore: high waits >= {min_semaphore_wait_us} us (inversion)": bool(rows)
        and metrics["semaphore_wait_us"][0] >= min_semaphore_wait_us,
        f"mutex: high waits <= {max_mutex_wait_us} us": bool(rows)
        and metrics["mutex_wait_us"][1] <= max_mutex_wait_us,
        "low runs at 3 under the mutex, at 1 under the semaphore": metrics["low_prio_mutex"] == [3]
        and metrics["low_prio_semaphore"] == [1],
        "timeouts: every line has them": bool(rows) and len(timeouts) == len(rows),
        "timeouts: high gave up in every timeout round": every(metrics["semaphore_gave_up"])
        and every(metrics["mutex_gave_up"]),
        # high asks just after a tick, so the deadline tick is almost a whole ms away:
        # giving up much sooner means it gave up before its deadline.
        "timeouts: not before the deadline": ms is not None and soonest >= ms * 1000 - 100,
        f"timeouts: high gives up <= {max_timeout_us} us after asking": ms is not None
        and latest <= max_timeout_us,
        # low ran at 3 for high; with nobody waiting any more it must be back at 1, or it
        # would keep medium out for a lock nobody wants.
        "timeouts: low back at 1 once high gave up on the mutex": metrics["low_prio_after_timeout"] == [1],
    }
    return metrics, checks


def check_prims(lines, gates=GATES):
    """The prims build runs one round after another of task notifications, event groups,
    software timers, interrupt wakes in a tickless stretch and the `_from_isr` calls
    (src/prims.rs) and prints a line on each. Every round must pass:
    a wake that doesn't switch at once, a lost bit or a late timer is a bug whenever it
    happens."""
    notify = [m for m in map(PRIMS_NOTIFY.search, lines) if m]
    events = [m for m in map(PRIMS_EVENTS.search, lines) if m]
    recursive = [m for m in map(PRIMS_RECURSIVE.search, lines) if m]
    stream = [m for m in map(PRIMS_STREAM.search, lines) if m]
    timers = [m for m in map(PRIMS_TIMERS.search, lines) if m]
    edge = [m for m in map(PRIMS_EDGE.search, lines) if m]
    isr = [m for m in map(PRIMS_ISR.search, lines) if m]
    every = lambda rows, g: bool(rows) and all(m[g] == "yes" for m in rows)
    nums = lambda rows, g: [int(m[g]) for m in rows]
    span = lambda xs: [min(xs, default=None), max(xs, default=None)]
    timeouts = nums(notify, 6) + nums(events, 5)
    ms = {int(m[5]) for m in notify} | {int(m[4]) for m in events}
    ms = ms.pop() if len(ms) == 1 else None
    metrics = {
        "rounds": min(len(notify), len(events), len(recursive), len(stream), len(timers), len(edge), len(isr)),
        "stream_isr_wake_us": [f(int(m[5]) for m in stream) for f in (min, max)] if stream else None,
        "notify_wake_us": span(nums(notify, 3)),
        "semaphore_wake_us": span(nums(notify, 4)),
        "timeout_ms": ms,
        "notify_timeout_after_us": span(nums(notify, 6)),
        "event_timeout_after_us": span(nums(events, 5)),
        "timer_runs": sorted(set(nums(timers, 1))),
        "timer_late_us_max": max(nums(timers, 2), default=None),
        "one_shot_after_us": span(nums(timers, 5)),
        "earlier_start_after_us": span(nums(timers, 7)),
        "edge_wakes": sorted({f"{m[1]}/{m[2]}" for m in edge}),
        "edge_now_off_after": max(nums(edge, 4), default=None),
        "edge_now_off_by_ticks": max(nums(edge, 5), default=None),
        "edge_boundary_mid_cut": span(nums(edge, 6)),
        # Each distinct (give, set, start, stop) seen; one, ISR_STALE, when all is well.
        "isr_now_stale_ticks": [list(t) for t in sorted({tuple(int(m[f"stale_{k}"]) for k in ("give", "set", "start", "stop")) for m in isr})],
        "isr_give_wake_us": span(nums(isr, "give_us")),
        "isr_set_wake_us": span(nums(isr, "set_us")),
        "isr_set_second_wake_us": span(nums(isr, "set2_us")),
        "isr_timer_after_us": span(nums(isr, "start_us")),
        "isr_stopped_timer_runs": max(nums(isr, "stopped_runs"), default=None),
    }
    within = lambda xs, lo, hi: bool(xs) and all(lo <= x <= hi for x in xs)
    late = gates["timer_late_us"]
    after_ms = {int(m["after_ms"]) for m in isr}
    after_ms = after_ms.pop() if len(after_ms) == 1 else None
    checks = {
        **booted(lines, "prims"),
        "at least 2 rounds": metrics["rounds"] >= 2,
        "notify: the woken task runs before notify returns": every(notify, 1),
        "notify: a bit nobody waits for stays set": every(notify, 2),
        f"notify: wake <= {gates['notify_wake_us']} us": bool(notify)
        and metrics["notify_wake_us"][1] <= gates["notify_wake_us"],
        # `deadline`: a wait of ms milliseconds lasts between ms - 1 and ms.
        "timeouts: notify and event waits give up after ms - 1 to ms": ms is not None
        and within(timeouts, ms * 1000 - 1000, ms * 1000 + 100),
        "events: one set wakes the all-bits and the any-bit waiter": every(events, 1),
        "events: both get the bits as they were set": every(events, 2),
        "events: clear on exit leaves the group empty": every(events, 3),
        "recursive mutex: the owner can lock it again": every(recursive, 1),
        "recursive mutex: a waiter lends its priority": every(recursive, 2),
        "recursive mutex: held until the last unlock": every(recursive, 3),
        "recursive mutex: then handed over, and freed by its new owner": every(recursive, 4),
        "stream buffer: a reader sleeps until the trigger level": every(stream, 1),
        "stream buffer: below it, the timeout hands over what there is": every(stream, 2),
        "stream buffer: more than it holds goes through in order": every(stream, 3),
        "stream buffer: bytes from an interrupt wake the reader": every(stream, 4),
        "timers: exactly 100 runs of the 10 ms timer": metrics["timer_runs"] == [100],
        f"timers: late <= {late} us": bool(timers) and metrics["timer_late_us_max"] <= late,
        "timers: a stopped timer stays stopped": every(timers, 3),
        "timers: a 50 ms one-shot runs once, 49-50 ms after its start": every(timers, 4)
        and within(nums(timers, 5), 49000, 50000 + late),
        "timers: a start wakes the daemon to run an earlier timer on time": every(timers, 6)
        and within(nums(timers, 7), 14000, 15000 + late),
        # An interrupt wakes a task inside a tickless stretch (tick::cut_stretch): near a
        # ms boundary, in the stretch's last ms and mid-ms. now() must then be the tick
        # Timer3 says it is, and the sweep must have reached the case where the boundary
        # passes while cut_stretch works, or it didn't test that.
        "edge: every interrupt wake in a stretch arrived": bool(edge)
        and all(int(m[1]) == int(m[2]) > 0 for m in edge),
        "edge: now() is right after every wake": bool(edge) and metrics["edge_now_off_after"] == 0,
        "edge: the sweep caught a boundary passing mid-cut": bool(edge)
        and all(int(m[6]) > 0 for m in edge),
        # From Timer3's compare C interrupt, half-way through a ms of a tickless stretch.
        # The checks below can only see a missing cut if the stretch was still running
        # when the interrupt came: now() as the handler found it says so.
        f"isr: every interrupt came inside an unbroken stretch (now() {' / '.join(map(str, ISR_STALE))} ticks stale)": bool(isr)
        and metrics["isr_now_stale_ticks"] == [list(ISR_STALE)],
        "isr: a give wakes the waiting task": every(isr, "give_ok"),
        f"isr: give wake <= {gates['isr_give_wake_us']} us": bool(isr)
        and metrics["isr_give_wake_us"][1] <= gates["isr_give_wake_us"],
        "isr: one set wakes c then d, both with the bit, and clear on exit empties the group": bool(isr)
        and all(m["set_ok"] == m["got"] == m["cleared"] == "yes" for m in isr),
        f"isr: set wakes the first waiter <= {gates['isr_set_wake_us']} us": bool(isr)
        and metrics["isr_set_wake_us"][1] <= gates["isr_set_wake_us"],
        "isr: a timer started from an interrupt runs (the daemon was woken)": every(isr, "start_ok"),
        # now() is stale inside a stretch until something cuts it: a start that used it
        # as it was would expire early.
        "isr: it runs ms - 1 to ms after the interrupt, not early": after_ms is not None
        and within(nums(isr, "start_us"), after_ms * 1000 - 1000, after_ms * 1000 + late),
        "isr: a timer stopped from an interrupt never runs": bool(isr) and metrics["isr_stopped_timer_runs"] == 0,
    }
    return metrics, checks


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", default=os.environ.get("MEGA_PORT", "COM3"))
    ap.add_argument("--baud", type=int, default=57600)
    ap.add_argument("--elf", required=True)
    ap.add_argument("--mode", choices=["demo", "bench", "preempt", "inversion", "overflow", "prims", "watchdog",
                                       "suspend", "pid"],
                    required=True)
    ap.add_argument("--seconds", type=float,
                    help="how long to read (default 6; prims 12, a round takes 2.6 s; pid 36, a pass takes 16 s)")
    ap.add_argument("--no-flash", action="store_true", help="only read and check the running firmware")
    ap.add_argument("--gate", action="append", default=[], metavar="NAME=VALUE",
                    help=f"override a performance gate (repeatable): {', '.join(GATES)}")
    ap.add_argument("--log", help="also write the raw serial lines here")
    ap.add_argument("--force", action="store_true", help="skip the PREEMPT_RT busy check")
    args = ap.parse_args()
    gates = dict(GATES)
    for item in args.gate:
        name, _, value = item.partition("=")
        try:
            gates[name] = type(GATES[name])(value)
        except (KeyError, ValueError):
            ap.error(f"--gate {item}: expected NAME=VALUE with NAME one of {', '.join(GATES)}")

    guard.check(args.force)
    if not args.no_flash:
        flash(args.port, args.elf)
    seconds = args.seconds or {"prims": 12, "pid": 36}.get(args.mode, 6)
    key_after = {"demo": (REPORT, 2, KEY_BURST), "watchdog": (PAUSED, 1, b"h")}.get(args.mode)
    lines = capture(args.port, args.baud, seconds, key_after)
    if args.log:
        Path(args.log).write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.mode == "demo":
        metrics, checks = check_demo(lines, gates)
    elif args.mode == "bench":
        metrics, checks = check_bench(lines, gates)
    elif args.mode == "inversion":
        metrics, checks = check_inversion(lines, gates)
    elif args.mode == "overflow":
        metrics, checks = check_overflow(lines)
    elif args.mode == "prims":
        metrics, checks = check_prims(lines, gates)
    elif args.mode == "watchdog":
        metrics, checks = check_watchdog(lines)
    elif args.mode == "suspend":
        metrics, checks = check_suspend(lines)
    elif args.mode == "pid":
        metrics, checks = check_pid(lines)
    else:
        metrics, checks = check_preempt(lines)

    print(json.dumps({"mode": args.mode, "metrics": metrics, "checks": checks}, indent=2))
    failed = [name for name, ok in checks.items() if not ok]
    for name in failed:
        print(f"FAIL: {name}", file=sys.stderr)
    if failed:
        print("last serial lines:\n  " + "\n  ".join(lines[-8:]), file=sys.stderr)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
