"""Reserve the timing CPUs and retain the two Q300 host windows for every arm."""

from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import runpy
import shlex
import time

from benchmarks import host_state
from m8.release import check_placement
from .cpu_groups import GROUPS, TERMINAL_GROUPS
from .images import ROOT, FUNCTIONAL
from .timing_locks import TimingWindowExpired, reserve_group

window = runpy.run_path(str(ROOT / "tests/campaigns/t0299/host_window.py"))


def snapshot(folder):
    cpus = set(GROUPS["0-7"] + GROUPS["10-17"])
    external = window["snapshot"](cpus)
    for pid in external["guests"]:
        for stat in Path("/proc", pid, "task").glob("*/stat"):
            tid = stat.parent.name
            try:
                cpu = int(stat.read_text().rsplit(")", 1)[1].split()[36])
                if tid not in external["schedstat"] and cpu in cpus:
                    run, wait = map(int, stat.with_name("schedstat").read_text().split()[:2])
                    external["schedstat"][tid] = [int(pid), cpu, run, wait]
            except (OSError, ValueError, IndexError):
                continue
    return {"groups": GROUPS, "external": external, "d38": host_state.snapshot(folder)}


def start_window(folder):
    start = snapshot(folder)
    time.sleep(0.25)
    return {"start": start, "end": snapshot(folder)}


@contextmanager
def reserve(mode, group, *, timer=None, latest_start=None):
    old = os.sched_getaffinity(0)
    locks = ExitStack()
    try:
        if mode == "formal":
            cpus = TERMINAL_GROUPS[group]
            locks.enter_context(reserve_group(group, latest_start=latest_start))
        else:
            cpus = FUNCTIONAL
        if timer:
            timer.start()
        os.sched_setaffinity(0, cpus)
        if latest_start is not None and time.time() > latest_start:
            raise TimingWindowExpired(group)
        yield cpus
    finally:
        os.sched_setaffinity(0, old)
        locks.close()
        if timer and "start_ns" in timer.record:
            timer.end()


def runner_script(folder, cpus):
    script = folder / "run-qemu"
    args = shlex.join(
        ["--vcpu-map", ",".join(map(str, cpus)), "--placement-log", str(folder / "placement.json")]
    )
    launcher = shlex.quote(str(ROOT / "tools/run-qemu.sh"))
    script.write_text(
        '#!/bin/sh\nif [ "$1" = "--help" ]; then exec '
        + launcher
        + ' "$@"; fi\n'
        + "exec "
        + launcher
        + ' "$@" '
        + args
        + " 2>>"
        + shlex.quote(str(folder / "launcher.log"))
        + "\n"
    )
    script.chmod(0o755)
    return str(script)


def assess_launcher(folder, cpus, before, after):
    with (folder / "launcher.log").open("rb") as stderr:
        report = host_state.qemu_host(stderr)
    check_placement(report, cpus)
    return dict(qemu=report, host=host_state.assess(before, after, report, len(cpus), host_state.LIMITS))
