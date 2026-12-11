"""Observe the host on both sides of a trial and classify measurement interference."""
from contextlib import contextmanager
from contextvars import ContextVar
import fcntl
import json
import math
import os
from pathlib import Path
import time

from .storage import sync_probe
from .host_load import assess_load, cpu_sample
from . import cgroup_memory

LIMITS = {"load_per_cpu": 1.0, "cpu_pressure_pct": 20.0, "io_pressure_pct": 10.0,
          "vcpu_wait_pct": 20.0, "fdatasync_ms": 5.0}


def parse_pressure(text):
    rows = {}
    for line in text.splitlines():
        name, *parts = line.split()
        fields = dict(part.split("=", 1) for part in parts)
        rows[name] = {k: float(fields[k]) for k in ("avg10", "avg60", "avg300")}
        rows[name]["total_us"] = int(fields["total"])
    return rows


def snapshot(directory):
    probe = sync_probe(directory)
    pressure = {}
    for name in ("cpu", "io", "memory"):
        try:
            pressure[name] = parse_pressure(Path("/proc/pressure", name).read_text())
        except (OSError, ValueError, KeyError):
            pressure[name] = None
    return {"monotonic_ns": time.monotonic_ns(), "loadavg": list(os.getloadavg()), "online_cpus": os.cpu_count(),
            "cpu_sample": cpu_sample(), "pressure": pressure, "fdatasync": probe,
            "memory_cgroups": cgroup_memory.sample()}


def qemu_host(stderr):
    report = None
    for line in stderr:
        if line.startswith(b"qemu-host "):
            if report is not None:
                raise ValueError("multiple qemu-host records for one guest")
            report = json.loads(line[len(b"qemu-host "):])
            if not isinstance(report, dict) or report.get("schema") != 1:
                raise ValueError("unsupported qemu-host record")
    return report


def assess(before, after, qemu, vcpus, limits):
    load = [s["loadavg"][0] for s in (before, after) if s.get("loadavg")]
    values, missing = {}, []
    if vcpus:
        rows = (qemu or {}).get("vcpus", [])
        waits = []
        for row in rows:
            wait, run = row.get("wait_ns"), row.get("run_ns")
            if all(isinstance(v, int) and v >= 0 for v in (wait, run)):
                waits.append(100 * wait / (wait + run) if wait + run else 0.0)
        if len(waits) != vcpus or {r.get("cpu") for r in rows} != set(range(vcpus)):
            missing.append("vcpu_schedstat")
        if waits:
            values["vcpu_wait_pct"] = max(waits)
        if qemu and qemu.get("load1_peak") is not None:
            load.append(qemu["load1_peak"])
    if load and before.get("online_cpus"):
        values["load_per_cpu"] = max(load) / before["online_cpus"]
    else:
        missing.append("loadavg")
    elapsed = after.get("monotonic_ns", 0) - before.get("monotonic_ns", 0)
    for name in ("cpu", "io"):
        start, end = [((s.get("pressure") or {}).get(name) or {}).get("some") for s in (before, after)]
        if not start or not end or elapsed <= 0 or end["total_us"] < start["total_us"]:
            missing.append(name + "_pressure")
            continue
        interval = (end["total_us"] - start["total_us"]) * 100_000 / elapsed
        values[name + "_pressure_pct"] = max(start["avg10"], end["avg10"], interval)
    sync = [(s.get("fdatasync") or {}).get("median_ns") for s in (before, after)]
    if all(isinstance(t, (float, int)) for t in sync):
        values["fdatasync_ms"] = max(sync) / 1e6
    else:
        missing.append("fdatasync")
    exceeded = {k: {"actual": v, "limit": limits[k]} for k, v in values.items() if v > limits[k]}
    d71 = assess_load(before, after, qemu, vcpus)
    result = {"status": "disturbed" if d71["causes"] else "clean", "observed": values,
              "exceeded": exceeded, "unavailable": missing, "d71": d71}
    changes = cgroup_memory.event_changes(before.get("memory_cgroups", {}), after.get("memory_cgroups", {}))
    if changes:
        result["memory_cgroup_events"] = changes
    return result


def limit_value(text):
    n = float(text)
    if n < 0 or not math.isfinite(n):
        raise ValueError("threshold must be finite and nonnegative")
    return n


def host_sample():
    load = os.getloadavg()
    result = dict(load_1m=load[0],load_5m=load[1],load_15m=load[2],available_cpus=len(os.sched_getaffinity(0)))
    for kind in ("cpu","io"):
        try:
            line = next(r for r in Path("/proc/pressure",kind).read_text().splitlines() if r.startswith("some "))
            result[kind+"_psi10_pct"] = float(dict(word.split("=") for word in line.split()[1:])["avg10"])
        except (OSError,KeyError,ValueError,StopIteration):
            pass
    return result


@contextmanager
def lock_dir(path):
    fd = os.open(path,os.O_RDONLY|os.O_DIRECTORY)
    try:
        fcntl.flock(fd,fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


HOST_SLOT = "/tmp/agent-os-version-heavy.lock"
_active_slot = ContextVar("version_host_slot", default=None)


@contextmanager
def host_slot(*, wait=True, inherited=None):
    held = _active_slot.get()
    if held is not None:
        yield held
        return
    # flock releases on process death. Every worktree and output directory uses this inode.
    path = HOST_SLOT
    flags = os.O_RDONLY | os.O_NOFOLLOW
    try:
        fd = inherited if inherited is not None else os.open(path,flags)
    except FileNotFoundError:
        try:
            fd = os.open(path,flags|os.O_CREAT|os.O_EXCL,0o644)
            os.fchmod(fd,0o644)
        except FileExistsError:
            fd = os.open(path,flags)
    try:
        if inherited is not None and not os.path.samestat(os.fstat(fd), os.stat(path)):
            raise ValueError("继承的宿主锁与运行槽不一致")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        except BlockingIOError:
            raise ValueError(f"其他测量正在使用 {path}") from None
        token = _active_slot.set(fd)
        try:
            yield fd
        finally:
            _active_slot.reset(token)
    finally:
        os.close(fd)
