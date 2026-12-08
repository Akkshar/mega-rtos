"""Capture the debug pins with the logic analyser and turn the edges into numbers.

Wiring (analyser channel → Mega pin):

    D5 → D11   Timer1 OC1A, toggled by hardware at every tick interrupt
    D1 → D22   toggled by the tick ISR in software
    D2 → D23   task ID bit 0
    D3 → D24   task ID bit 1
    D4 → D25   task ID bit 2
    D6 → D26   high while the CPU is awake (set in the tick ISR, cleared before `sleep`)

D0 (silkscreen CH1) and the analyser's GND lead stay on the Raspberry Pi for the
PREEMPT_RT study, so the hardware tick uses D5 (CH6). The Mega shares ground with the
analyser through the laptop's USB.

    python tools/la.py capture --out target/la/demo.vcd     # 2 s at 4 MHz via sigrok-cli
    python tools/la.py analyze target/la/demo.vcd           # prints JSON
    python tools/la.py analyze --preempt target/la/preempt.vcd   # the bench-preempt build
    python tools/la.py analyze --inversion target/la/inv.vcd     # the inversion build

What it reports:
- tick period and jitter, from D1 (software) and D5 (hardware) edge spacing. With
  tickless idle the gap between two tick interrupts is a whole number of ticks, 1 or
  more; the period and jitter come from the 1-tick gaps, and `tick_gaps_ms` counts
  how many gaps of each length there were
- the Mega's real clock, scaling 16 MHz by the tick period measured over the whole
  capture (the analyser's crystal is ~100 ppm, far better than the Mega's resonator)
- interrupt latency: from each D5 edge to the next D1 edge
- the task timeline: share of time and number of runs per task ID, from D2–D4
- how much of the time the CPU is awake (D6 high) and how often it wakes up
- with --preempt (firmware built with `--features bench-preempt`, where D4 is driven
  by the running task itself and the ID uses only D2–D3): for every tick that switches
  tasks, the delay from the D5 edge to the ID change (the scheduler has chosen) and to
  the D4 edge (the next task's code is running)
- with --inversion (firmware built with `--features inversion`): every round, high
  (ID 3) is chosen when it wakes and asks for the lock, blocks, and is chosen again
  once it holds it. The wait between the two, and which tasks ran during it, split
  into rounds where medium (ID 2) got in (priority inversion), rounds where it
  didn't (low inherited high's priority), and the timeout rounds, where high is
  chosen again after about 1 ms because it gave up
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
from pathlib import Path

import guard

SIGROK = os.environ.get("SIGROK_CLI", r"C:\Program Files\sigrok\sigrok-cli\sigrok-cli.exe")
NOMINAL_TICK_S = 1e-3
F_CPU = 16_000_000
HW = "D5"  # Timer1 OC1A (Mega D11); D0 belongs to the PREEMPT_RT study
# The list must start at D0: with D0 left out, sigrok-cli 0.5.2's VCD output shifts
# every channel by one bit ("D1" holds D0's data, and the last channel is lost).
# Recording D0 only reads the Pi's pin; nothing is driven.
CHANNELS = "D0,D1,D2,D3,D4,D5,D6"
AWAKE = "D6"  # Mega D26


def capture(out: Path, seconds: float, rate: str):
    out.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        SIGROK, "--driver", "fx2lafw", "--config", f"samplerate={rate}",
        "--channels", CHANNELS, "--time", f"{int(seconds * 1000)}ms",
        "--output-format", "vcd", "--output-file", str(out),
    ]
    # The analyser sometimes isn't ready on the first try ("No devices found").
    for attempt in (1, 2, 3):
        result = subprocess.run(cmd, capture_output=True, text=True)
        if result.returncode == 0 and out.exists() and out.stat().st_size > 0:
            return
        print(f"sigrok-cli attempt {attempt}: {result.stderr.strip()[:300]}", file=sys.stderr)
    sys.exit(2)


def parse_vcd(path: Path):
    """{channel name: [(time_s, value), ...]} from a sigrok VCD file."""
    ids, timescale, t = {}, None, 0
    edges = {}
    units = {"s": 1, "ms": 1e-3, "us": 1e-6, "ns": 1e-9, "ps": 1e-12}
    with open(path, encoding="ascii", errors="replace") as f:
        tokens = f.read().split()
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok == "$timescale":
            j = tokens.index("$end", i)
            spec = "".join(tokens[i + 1:j])
            num = "".join(c for c in spec if c.isdigit()) or "1"
            unit = spec[len(num):] if spec.startswith(num) else spec.lstrip("0123456789")
            timescale = int(num) * units[unit]
            i = j
        elif tok == "$var":
            # $var wire 1 <id> <name> $end
            ids[tokens[i + 3]] = tokens[i + 4]
            i += 5
        elif tok.startswith("#"):
            t = int(tok[1:]) * timescale
        elif tok[0] in "01" and tok[1:] in ids:
            edges.setdefault(ids[tok[1:]], []).append((t, int(tok[0])))
        i += 1
    return edges


def transitions(series):
    """Times at which the value actually changed (the first sample is the start value)."""
    return [t for (t, v), (_, prev) in zip(series[1:], series) if v != prev]


def spacing(times):
    d = [b - a for a, b in zip(times, times[1:])]
    if not d:
        return None
    return {
        "count": len(d),
        "mean_us": round(statistics.mean(d) * 1e6, 3),
        "min_us": round(min(d) * 1e6, 3),
        "max_us": round(max(d) * 1e6, 3),
        "stdev_us": round(statistics.pstdev(d) * 1e6, 3),
    }


def tick_gaps(times):
    """Splits edge times into gaps of k ticks each: {"single": the 1-tick gaps,
    "k": every gap's k, "period_s": the tick period over the whole span}.

    A first estimate of the period comes from gaps under 1.5 nominal ticks. Every gap is
    then a whole number of those, so dividing the span by the total count gives the
    period from all of the capture, not just the short gaps."""
    d = [b - a for a, b in zip(times, times[1:])]
    short = [x for x in d if x < 1.5 * NOMINAL_TICK_S]
    if not short:
        return None
    first = statistics.median(short)
    k = [max(1, round(x / first)) for x in d]
    return {
        "single": [x for x, n in zip(d, k) if n == 1],
        "k": k,
        "period_s": (times[-1] - times[0]) / sum(k),
    }


def spacing_of(gaps):
    """Like `spacing`, but over a list of gap lengths."""
    if not gaps:
        return None
    return {
        "count": len(gaps),
        "mean_us": round(statistics.mean(gaps) * 1e6, 3),
        "min_us": round(min(gaps) * 1e6, 3),
        "max_us": round(max(gaps) * 1e6, 3),
        "stdev_us": round(statistics.pstdev(gaps) * 1e6, 3),
    }


def delays(starts, ends, window=NOMINAL_TICK_S / 2):
    """For each start time, the delay to the first end time at or after it, if that
    comes within `window` (later ones belong to another tick)."""
    out = []
    j = 0
    for t in starts:
        while j < len(ends) and ends[j] < t:
            j += 1
        if j < len(ends) and ends[j] - t < window:
            out.append(ends[j] - t)
    return out


def summary_us(values):
    return {
        "count": len(values),
        "min": round(min(values) * 1e6, 3),
        "median": round(statistics.median(values) * 1e6, 3),
        "max": round(max(values) * 1e6, 3),
    }


def lock_waits(timeline, high=3, medium=2, new_round_s=0.05, gave_up_s=0.0015):
    """From a task timeline [(time, id), ...] of the inversion build: for each round,
    the time from high being chosen to ask for the lock to high being chosen again (it
    holds the lock, or gave up), and how long each task ran in between. A choice of
    high counts as a new request when the previous request was at least `new_round_s`
    earlier (rounds are 100 ms apart); the next choice of high after it ends the wait.
    The pins can't show whether high got the lock: a wait shorter than `gave_up_s`
    counts as a timeout round (1 ms timeouts; low holds the lock 3 ms, so a wait for
    it is at least 2 ms). A capture that starts between a request and its acquisition
    pairs the acquisition with the next round's request; no wait lasts `new_round_s`,
    so that pair is dropped."""
    picks = [i for i, (_, task) in enumerate(timeline) if task == high]
    pairs, last_request = [], None
    for n, i in enumerate(picks):
        t = timeline[i][0]
        if (last_request is None or t - last_request >= new_round_s) and n + 1 < len(picks):
            pairs.append((i, picks[n + 1]))
            last_request = t
    groups = {"medium ran": [], "medium kept out": [], "gave up": []}
    for req, acq in pairs:
        ran = {}
        for (t, task), (t_next, _) in zip(timeline[req:acq], timeline[req + 1:acq + 1]):
            ran[task] = ran.get(task, 0) + t_next - t
        wait = timeline[acq][0] - timeline[req][0]
        if wait >= new_round_s:
            continue
        if wait < gave_up_s:
            key = "gave up"
        else:
            key = "medium ran" if ran.get(medium, 0) > 0 else "medium kept out"
        groups[key].append((wait, ran))
    out = {}
    for key, rounds in groups.items():
        if rounds:
            tasks = sorted({task for _, ran in rounds for task in ran})
            out[key] = {
                "rounds": len(rounds),
                "wait_us": summary_us([w for w, _ in rounds]),
                "ran_us_median": {
                    str(task): round(statistics.median(r.get(task, 0) for _, r in rounds) * 1e6, 2)
                    for task in tasks
                },
            }
    return out


def analyze(path: Path, preempt=False, inversion=False):
    edges = parse_vcd(path)
    hw = transitions(edges.get(HW, []))
    sw = transitions(edges.get("D1", []))
    hw_gaps, sw_gaps = tick_gaps(hw), tick_gaps(sw)
    result = {
        "file": str(path),
        "hw_tick": spacing_of(hw_gaps["single"]) if hw_gaps else spacing(hw),
        "sw_tick": spacing_of(sw_gaps["single"]) if sw_gaps else spacing(sw),
    }

    if hw_gaps:
        counts = {}
        for n in hw_gaps["k"]:
            counts[n] = counts.get(n, 0) + 1
        result["tick_gaps_ms"] = {str(n): counts[n] for n in sorted(counts)}
        period = hw_gaps["period_s"]
        result["tick_period_us"] = round(period * 1e6, 4)
        result["mega_clock_hz"] = round(F_CPU * NOMINAL_TICK_S / period)
        result["mega_clock_error_pct"] = round((NOMINAL_TICK_S / period - 1) * 100, 3)

    # CPU awake time: D6 is high from the tick ISR's first instruction until idle sleeps.
    awake = edges.get(AWAKE, [])
    if len(awake) > 1 and transitions(awake):
        end = max(series[-1][0] for series in edges.values())
        high, wakeups = 0.0, 0
        for (t, v), (t_next, _) in zip(awake, awake[1:] + [(end, None)]):
            if v:
                high += t_next - t
        for (t, v), (_, prev) in zip(awake[1:], awake):
            wakeups += v == 1 and prev == 0
        total = end - awake[0][0]
        result["awake_pct"] = round(high / total * 100, 3)
        result["wakeups_per_s"] = round(wakeups / total, 1)
    if hw:
        result["tick_interrupts_per_s"] = round(len(hw) / (hw[-1] - hw[0]) if len(hw) > 1 else 0, 1)

    # Interrupt latency: each hardware edge to the first software edge after it.
    latency = delays(hw, sw)
    if latency:
        result["isr_latency_us"] = summary_us(latency)

    if preempt:
        # Only ticks that end a slice switch tasks; the others have no ID or D4 edge
        # within half a tick, so `delays` skips them.
        id_change = sorted(set(transitions(edges.get("D2", [])) + transitions(edges.get("D3", []))))
        running = transitions(edges.get("D4", []))
        chosen = delays(hw, id_change)
        resumed = delays(hw, running)
        if resumed:
            result["preempt_us"] = {
                "tick_to_id_change": summary_us(chosen) if chosen else None,
                "tick_to_task_running": summary_us(resumed),
            }

    # Task timeline from the ID bits, sampled at every change of any of them.
    bits = [edges.get(f"D{n}", []) for n in ((2, 3) if preempt else (2, 3, 4))]
    if all(bits):
        changes = sorted({t for series in bits for t, _ in series})
        state = [0] * len(bits)
        idx = [0] * len(bits)
        timeline = []
        for t in changes:
            for b in range(len(bits)):
                while idx[b] < len(bits[b]) and bits[b][idx[b]][0] <= t:
                    state[b] = bits[b][idx[b]][1]
                    idx[b] += 1
            task = sum(v << b for b, v in enumerate(state))
            if not timeline or timeline[-1][1] != task:
                timeline.append((t, task))
        end = max(series[-1][0] for series in bits)
        total = end - timeline[0][0]
        share, runs = {}, {}
        for (t, task), (t_next, _) in zip(timeline, timeline[1:] + [(end, None)]):
            share[task] = share.get(task, 0) + (t_next - t)
            runs[task] = runs.get(task, 0) + 1
        result["tasks"] = {
            str(task): {"time_pct": round(share[task] / total * 100, 2), "runs": runs[task]}
            for task in sorted(share)
        }
        result["switches_per_s"] = round((len(timeline) - 1) / total, 1)
        if inversion:
            result["lock_waits"] = lock_waits(timeline)
    return result


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("capture")
    c.add_argument("--out", type=Path, required=True)
    c.add_argument("--seconds", type=float, default=2.0)
    c.add_argument("--rate", default="4m", help="sigrok samplerate, e.g. 4m or 2m")
    c.add_argument("--force", action="store_true", help="skip the PREEMPT_RT busy check")
    a = sub.add_parser("analyze")
    a.add_argument("vcd", type=Path)
    a.add_argument("--preempt", action="store_true", help="capture of the bench-preempt build")
    a.add_argument("--inversion", action="store_true", help="capture of the inversion build")
    args = ap.parse_args()

    if args.cmd == "capture":
        guard.check(args.force)
        capture(args.out, args.seconds, args.rate)
        print(f"captured {args.out}")
    else:
        print(json.dumps(analyze(args.vcd, args.preempt, args.inversion), indent=2))


if __name__ == "__main__":
    main()
