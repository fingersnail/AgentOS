"""Attribute a D71 disturbance to measured CPU activity during the trial."""
import os
from pathlib import Path
import time


def cpu_sample():
    cores = {}
    try:
        for line in Path("/proc/stat").read_text().splitlines():
            label, *fields = line.split()
            if label.startswith("cpu") and label[3:].isdigit():
                # Guest ticks are already included in user/nice.
                ticks = list(map(int, fields[:8]))
                total = sum(ticks)
                cores[label[3:]] = [total - sum(ticks[3:5]), total]
    except (OSError, ValueError):
        cores = {}
    tasks = {}
    for path in Path("/proc").glob("[0-9]*/stat"):
        try:
            comm, fields = path.read_text().split("(", 1)[1].rsplit(")", 1)
            st = fields.split()
            tasks[path.parent.name] = [comm, int(st[19]), int(st[36]), int(st[11]) + int(st[12])]
        except (OSError, UnicodeError, ValueError, IndexError):
            continue
    return dict(cores=cores, processes=tasks, ticks_per_second=os.sysconf("SC_CLK_TCK"),
                affinity=sorted(os.sched_getaffinity(0)), observer_pid=os.getpid(),
                boottime_ns=time.clock_gettime_ns(time.CLOCK_BOOTTIME))


def load_snapshot():
    return dict(monotonic_ns=time.monotonic_ns(), cpu_sample=cpu_sample(),
                loadavg=os.getloadavg(), online_cpus=os.cpu_count())


def assess_load(before, after, qemu, vcpus, *, process_cpu_ns=None):
    """Attribute activity outside the measured emulator or native process tree."""
    first, last = before.get("cpu_sample") or {}, after.get("cpu_sample") or {}
    elapsed = after.get("monotonic_ns", 0) - before.get("monotonic_ns", 0)
    seconds = elapsed / 1e9
    hz = last.get("ticks_per_second", 0)
    evidence = dict(rule="D71", causes=[], external_busy_fraction=None)
    if seconds <= 0 or not hz or hz != first.get("ticks_per_second"):
        return evidence
    qemu = qemu or {}
    cores = (qemu.get("placement") or {}).get("assigned") or first.get("affinity", [])
    cap = busy = 0
    for core in map(str, cores):
        start = first.get("cores", {}).get(core)
        end = last.get("cores", {}).get(core)
        if not start or not end or end[0] < start[0] or end[1] <= start[1]:
            return evidence
        busy += end[0] - start[0]
        cap += end[1] - start[1]
    if not cap:
        return evidence
    own_ns = process_cpu_ns if process_cpu_ns is not None else qemu.get("qemu_cpu_ns")
    if own_ns is None and all(isinstance(qemu.get(k), int) for k in ("qemu_user_ns", "qemu_system_ns")):
        own_ns = qemu["qemu_user_ns"] + qemu["qemu_system_ns"]
    if not vcpus and own_ns is None:
        own_ns = 0
    if own_ns is not None:
        evidence["external_busy_fraction"] = max(0, busy - own_ns * hz / 1e9) / cap
    peak = max((before.get("loadavg") or [0])[0], (after.get("loadavg") or [0])[0], qemu.get("load1_peak") or 0)
    cpus = before.get("online_cpus")
    host_busy = bool(cpus and peak > 2 * cpus)
    local_busy = (evidence["external_busy_fraction"] or 0) > 0.5
    evidence["process_cpu_ns" if process_cpu_ns is not None else "qemu_cpu_ns"] = own_ns
    evidence.update(timing_cpus=cores, busy_ticks=busy, capacity_ticks=cap,
                    load1_peak=peak, online_cpus=cpus)
    if not (host_busy or local_busy):
        return evidence
    exclude = {first.get("observer_pid"), last.get("observer_pid"), qemu.get("qemu_pid")}
    table = first.get("processes")
    if not table or not last.get("processes"):
        return evidence
    candidates = []
    for pid, (command, start, cpu, ticks) in last["processes"].items():
        if int(pid) in exclude:
            continue
        old = table.get(pid)
        if old and old[1] == start:
            used = ticks - old[3]
        elif "boottime_ns" in first and start * 1_000_000_000 >= first["boottime_ns"] * hz:
            used = ticks
        else:
            continue
        if used > 0:
            candidates.append(dict(pid=int(pid), command=command, cpu=cpu, cpu_pct=100*used/(hz*seconds)))
    for criterion, eligible in (("timing-core-busy", [p for p in candidates if p["cpu"] in cores] if local_busy else []),
                                ("host-load1", candidates if host_busy else [])):
        if eligible:
            evidence["causes"].append(dict(criterion=criterion, process=max(eligible, key=lambda p: p["cpu_pct"])))
    return evidence
