"""Refuse to touch the Mega or the logic analyser while the PREEMPT_RT study is capturing.

The study (../preempt-rt-ros2) drives the same logic analyser from campaign.py through
sigrok-cli, and extra USB traffic during one of its captures can corrupt the run.
chain.py runs several campaign blocks back to back, so between two blocks only chain.py
is alive and the next capture is minutes away. Both tools here call `check()` first;
`--force` skips it.
"""

import platform
import subprocess
import sys

STUDY_SCRIPTS = ("campaign.py", "chain.py")


def _is_busy(name: str, cmd: str) -> bool:
    """A Python process running one of STUDY_SCRIPTS, or sigrok-cli itself. Matching on
    the program name keeps shells that merely mention these words from counting."""
    name = name.lower()
    if name.startswith("sigrok-cli"):
        return True
    return name.startswith("python") and any(script in cmd for script in STUDY_SCRIPTS)


def busy_processes():
    """(pid, command line) of every process that means the study is using the analyser."""
    if platform.system() == "Windows":
        script = (
            "Get-CimInstance Win32_Process | "
            "ForEach-Object { \"$($_.ProcessId)`t$($_.Name)`t$($_.CommandLine)\" }"
        )
        out = subprocess.run(
            ["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True
        ).stdout
        rows = [line.split("\t", 2) for line in out.splitlines() if line.count("\t") >= 2]
    else:
        out = subprocess.run(["ps", "-eo", "pid=,comm=,args="], capture_output=True, text=True).stdout
        rows = [line.split(None, 2) for line in out.splitlines() if len(line.split(None, 2)) == 3]
    return [(int(pid), cmd.strip()) for pid, name, cmd in rows if pid.strip().isdigit() and _is_busy(name, cmd)]


def check(force: bool) -> None:
    if force:
        return
    busy = busy_processes()
    if busy:
        print("refusing: the PREEMPT_RT study looks busy (rerun with --force to override):", file=sys.stderr)
        for pid, cmd in busy:
            print(f"  pid {pid}: {cmd[:160]}", file=sys.stderr)
        sys.exit(3)
