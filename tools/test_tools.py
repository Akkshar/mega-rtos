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
t=1001 ms  busy 0.20%  switches/s=37  ticks/s=12  uart irq/s=71  stack: idle 65 report 120 blink 60 consumer 90 producer 70 shell 150 B
  event 10: woke 36 us after give (worst 52 us)
t=2001 ms  busy 0.43%  switches/s=39  ticks/s=16  uart irq/s=187  stack: idle 65 report 121 blink 60 consumer 92 producer 70 shell 150 B
top: t=2035 ms, CPU over the last 2034 ms
 id task      prio state       cpu %  stack
  0 idle      0 ready        99.53   86 B
  1 report    1 sleeping      0.28  159 B
  2 blink     2 sleeping      0.01   67 B
  3 consumer  2 blocked       0.12  115 B
  4 producer  3 sleeping      0.05   80 B
  5 shell     2 running       0.00  219 B
  event 20: woke 40 us after give (worst 52 us)
t=3001 ms  busy 0.41%  switches/s=39  ticks/s=16  uart irq/s=188  stack: idle 65 report 121 blink 60 consumer 92 producer 70 shell 219 B
"""

BENCH_LOG = """\
mega-rtos bench: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
bench: yield round trip min 412 avg 455 max 1830 cycles over 1000 rounds (timer read 14 cycles)
bench: yield round trip min 410 avg 452 max 1824 cycles over 1000 rounds (timer read 14 cycles)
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


class TestHilParsers(unittest.TestCase):
    def test_demo(self):
        metrics, checks = hil.check_demo(DEMO_LOG.splitlines(), max_latency_us=1000, max_busy=20)
        self.assertEqual(metrics["reports"], 3)
        self.assertEqual(metrics["busy_pct_max"], 0.43)  # the start-up second is skipped
        self.assertEqual(metrics["stack_used"]["report"], 121)
        self.assertEqual(metrics["stack_used"]["shell"], 219)
        self.assertEqual(metrics["wake_latency_us_worst"], 52)
        self.assertEqual(metrics["ticks_per_s"], [16, 16])
        self.assertEqual(metrics["uart_irq_per_s"], [187, 188])
        top = metrics["top"]
        self.assertEqual(top["ms"], 2034)
        self.assertEqual(top["rows"]["shell"], {"id": 5, "prio": 2, "state": "running", "cpu_pct": 0.0, "stack": 219})
        self.assertEqual(top["rows"]["idle"]["cpu_pct"], 99.53)
        self.assertTrue(all(checks.values()), checks)

    def test_demo_fails_without_tickless(self):
        log = DEMO_LOG.replace("ticks/s=16", "ticks/s=1000")
        _, checks = hil.check_demo(log.splitlines(), max_latency_us=1000, max_busy=20)
        self.assertFalse(checks["tickless: ticks/s <= 100"])

    def test_demo_top_checks(self):
        no_top = [l for l in DEMO_LOG.splitlines() if not l.startswith((" id", "  0", "  1", "  2", "  3", "  4", "  5", "top"))]
        _, checks = hil.check_demo(no_top, max_latency_us=1000, max_busy=20)
        self.assertFalse(checks["top lists every task"])
        # A task missing from the run-time accounting would leave the shares short of 100 %.
        log = DEMO_LOG.replace("99.53", "97.53")
        _, checks = hil.check_demo(log.splitlines(), max_latency_us=1000, max_busy=20)
        self.assertTrue(checks["top lists every task"])
        self.assertFalse(checks["top CPU adds up to 100 +- 1 %"])

    def test_demo_fails_on_deep_stack(self):
        log = DEMO_LOG.replace("report 121", "report 300")
        _, checks = hil.check_demo(log.splitlines(), max_latency_us=1000, max_busy=20)
        self.assertFalse(checks["stack headroom >= 32 B"])

    def test_bench(self):
        metrics, checks = hil.check_bench(BENCH_LOG.splitlines(), max_round_trip=2000)
        self.assertEqual(metrics["round_trip_cycles_min"], 410)
        self.assertEqual(metrics["per_switch_us_min"], 12.81)
        self.assertTrue(all(checks.values()), checks)

    def test_preempt(self):
        _, checks = hil.check_preempt(["mega-rtos bench-preempt: 3 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)"])
        self.assertTrue(checks["banner"])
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
