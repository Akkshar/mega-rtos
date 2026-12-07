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
mega-rtos M5 demo: 5 tasks, 5 ms slices, UART 57142 baud (UBRR0=34)
t=1000 ms  busy 4.1%  switches/s=61  irq/s=39  stack: idle 40 report 120 blink 60 consumer 90 producer 70 B
  event 10: woke 36 us after give (worst 52 us)
t=2000 ms  busy 2.3%  switches/s=58  irq/s=39  stack: idle 40 report 121 blink 60 consumer 92 producer 70 B
  event 20: woke 40 us after give (worst 52 us)
t=3000 ms  busy 2.4%  switches/s=58  irq/s=39  stack: idle 40 report 121 blink 60 consumer 92 producer 70 B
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
        self.assertEqual(metrics["busy_pct_max"], 2.4)  # the start-up second is skipped
        self.assertEqual(metrics["stack_used"]["report"], 121)
        self.assertEqual(metrics["wake_latency_us_worst"], 52)
        self.assertEqual(metrics["irq_per_s"], [39, 39])
        self.assertTrue(all(checks.values()), checks)

    def test_demo_fails_without_tickless(self):
        log = DEMO_LOG.replace("irq/s=39", "irq/s=1000")
        _, checks = hil.check_demo(log.splitlines(), max_latency_us=1000, max_busy=20)
        self.assertFalse(checks["tickless: irq/s <= 100"])

    def test_demo_fails_on_deep_stack(self):
        log = DEMO_LOG.replace("report 121", "report 240")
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
