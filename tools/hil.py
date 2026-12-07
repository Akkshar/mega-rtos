"""Hardware-in-the-loop test: flash the Mega, read its serial output, check the numbers.

    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-demo.elf --mode demo
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-bench.elf --mode bench
    uv run --with pyserial python tools/hil.py --elf target/fw/mega-rtos-preempt.elf --mode preempt

Prints a JSON summary of the parsed metrics and exits 0 if every check passes,
1 if one fails, 2 if flashing or the serial port failed, 3 if guard.py refused.
The line formats come from src/demo.rs and src/bench.rs.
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

STACK_SIZE = 256
STACK_HEADROOM = 32  # bytes that must stay unused on every task stack

REPORT = re.compile(
    r"t=(\d+) ms\s+busy (\d+)\.(\d)%\s+switches/s=(\d+)\s+irq/s=(\d+)\s+stack: idle (\d+) "
    r"report (\d+) blink (\d+) consumer (\d+) producer (\d+) B"
)
EVENT = re.compile(r"event (\d+): woke (\d+) us after give \(worst (\d+) us\)")
BENCH = re.compile(r"bench: yield round trip min (\d+) avg (\d+) max (\d+) cycles")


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


def capture(port, baud, seconds):
    import serial  # pyserial

    try:
        # Opening the port asserts DTR, which resets the Mega: we see it from the banner.
        with serial.Serial(port, baud, timeout=0.5) as ser:
            end = time.monotonic() + seconds
            lines = []
            while time.monotonic() < end:
                raw = ser.readline()
                if raw:
                    lines.append(raw.decode("ascii", "replace").rstrip())
            return lines
    except serial.SerialException as e:
        print(f"serial port {port}: {e} (is deskled or a serial monitor holding it?)", file=sys.stderr)
        sys.exit(2)


def check_demo(lines, max_latency_us, max_busy, max_irq=100):
    reports = [m for m in map(REPORT.search, lines) if m]
    events = [m for m in map(EVENT.search, lines) if m]
    # The first report covers the start-up second, so judge the steady state after it.
    steady = reports[1:]
    metrics = {
        "reports": len(reports),
        "events": int(events[-1].group(1)) if events else 0,
        "busy_pct_max": max((int(m[2]) + int(m[3]) / 10 for m in steady), default=None),
        "switches_per_s": [int(m[4]) for m in steady],
        "irq_per_s": [int(m[5]) for m in steady],
        "stack_used": dict(zip(
            ["idle", "report", "blink", "consumer", "producer"],
            [max(int(m[i]) for m in reports) for i in range(6, 11)] if reports else [None] * 5,
        )),
        "wake_latency_us_last": int(events[-1].group(2)) if events else None,
        "wake_latency_us_worst": int(events[-1].group(3)) if events else None,
    }
    checks = {
        "banner": any("mega-rtos M5 demo" in l for l in lines),
        "at least 3 reports": len(reports) >= 3,
        "events arrive (~10/s)": metrics["events"] >= 10,
        f"busy <= {max_busy}%": metrics["busy_pct_max"] is not None and metrics["busy_pct_max"] <= max_busy,
        f"stack headroom >= {STACK_HEADROOM} B": bool(reports)
        and all(v <= STACK_SIZE - STACK_HEADROOM for v in metrics["stack_used"].values()),
        f"worst wake latency <= {max_latency_us} us": metrics["wake_latency_us_worst"] is not None
        and metrics["wake_latency_us_worst"] <= max_latency_us,
        # Tickless idle: the tick only interrupts while tasks run or one is due, not
        # 1000 times a second.
        f"tickless: irq/s <= {max_irq}": bool(metrics["irq_per_s"])
        and max(metrics["irq_per_s"]) <= max_irq,
    }
    return metrics, checks


def check_bench(lines, max_round_trip):
    rows = [m for m in map(BENCH.search, lines) if m]
    mins = [int(m[1]) for m in rows]
    metrics = {
        "rounds_reported": len(rows),
        "round_trip_cycles_min": min(mins) if mins else None,
        "round_trip_cycles_avg": [int(m[2]) for m in rows],
        "round_trip_cycles_max": [int(m[3]) for m in rows],
        "per_switch_us_min": round(min(mins) / 2 / 16, 2) if mins else None,
    }
    checks = {
        "banner": any("mega-rtos bench" in l for l in lines),
        "at least 2 bench lines": len(rows) >= 2,
        f"round trip min <= {max_round_trip} cycles": bool(mins) and min(mins) <= max_round_trip,
    }
    return metrics, checks


def check_preempt(lines):
    """The bench-preempt build prints only its banner: its tasks spin without yielding,
    and the switch timing comes from the logic analyser (la.py analyze --preempt)."""
    return {}, {"banner": any("mega-rtos bench-preempt" in l for l in lines)}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", default=os.environ.get("MEGA_PORT", "COM3"))
    ap.add_argument("--baud", type=int, default=57600)
    ap.add_argument("--elf", required=True)
    ap.add_argument("--mode", choices=["demo", "bench", "preempt"], required=True)
    ap.add_argument("--seconds", type=float, default=6)
    ap.add_argument("--no-flash", action="store_true", help="only read and check the running firmware")
    ap.add_argument("--max-latency-us", type=int, default=1000)
    ap.add_argument("--max-busy", type=float, default=20.0)
    ap.add_argument("--max-irq", type=int, default=100, help="demo: tick interrupts per second")
    ap.add_argument("--max-round-trip", type=int, default=2000)
    ap.add_argument("--log", help="also write the raw serial lines here")
    ap.add_argument("--force", action="store_true", help="skip the PREEMPT_RT busy check")
    args = ap.parse_args()

    guard.check(args.force)
    if not args.no_flash:
        flash(args.port, args.elf)
    lines = capture(args.port, args.baud, args.seconds)
    if args.log:
        Path(args.log).write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.mode == "demo":
        metrics, checks = check_demo(lines, args.max_latency_us, args.max_busy, args.max_irq)
    elif args.mode == "bench":
        metrics, checks = check_bench(lines, args.max_round_trip)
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
