"""Capture D71 evidence for one timed arm on its assigned D73 CPU group."""
import json
import os
import resource
import subprocess
import time

import psutil
from benchmarks.host_load import cpu_sample

BUILD = {"rustc", "cc1", "cc1plus", "ld.lld", "clang", "gcc", "ninja", "make", "ld"}
HEAVY = {"stress", "stress-ng", "fio", "sysbench", "torchrun", "deepspeed", "mlperf"}


def process_info(pid):
    try:
        proc = psutil.Process(int(pid))
        mask = set(proc.cpu_affinity())
        name = proc.name()
        copied = None
        if name in {"cp", "rsync", "dd"}:
            io = proc.io_counters()
            copied = max(io.read_chars, io.write_chars)
        return proc.create_time(), mask, name, copied
    except (psutil.Error, OSError):
        return None


def emulator_usage(folder, side, expected):
    """Sum the wait4 receipts for the emulators started in this arm."""
    if side == "gateway":
        files = [folder / "process/usage.json"]
    else:
        files = sorted((folder / "round-1/guest/cells").glob("*/host-qemu.json"))
    samples = []
    for path in files:
        if path.is_file():
            try:
                data = json.loads(path.read_bytes())
            except (FileNotFoundError, UnicodeDecodeError, json.JSONDecodeError):
                # A wrapper interrupted before publishing its wait4 receipt has no CPU reading.
                continue
            if not isinstance(data, dict):
                continue
            user, system = data.get("user_ns"), data.get("system_ns")
            if isinstance(user, int) and isinstance(system, int) and min(user, system) >= 0:
                samples.append(dict(file=str(path.relative_to(folder)), user_ns=user, system_ns=system))
    total = sum(r["user_ns"] + r["system_ns"] for r in samples) if len(samples) == expected else None
    return total, samples


def capture(command, env, log, cwd, arm_folder, side, expected_vms, *, end_window=None, release=None):
    cores = sorted(os.sched_getaffinity(0))
    initial = cpu_sample()
    hz = initial["ticks_per_second"]
    copies = {}
    for pid, row in initial["processes"].items():
        if row[0] in ("cp", "rsync", "dd"):
            copies[pid] = process_info(pid)
    start = time.monotonic_ns()
    load = os.getloadavg()[0]
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    own, emulator, peak_rss = set(), {}, 0
    endpoint = last = released_ns = None
    with subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT, cwd=cwd) as child:
        parent = psutil.Process(child.pid)
        while child.poll() is None:
            try:
                children = [parent, *parent.children(recursive=True)]
            except psutil.NoSuchProcess:
                break
            if end_window is not None:
                endpoint = end_window(parent)
                if endpoint is not None:
                    last = cpu_sample()
                    seconds = (time.monotonic_ns() - start) / 1e9
                    release()
                    released_ns = time.time_ns()
                    break
            rss = 0
            for proc in children:
                try:
                    ident = (proc.pid, proc.create_time())
                    own.add(proc.pid)
                    rss += proc.memory_info().rss
                    if proc.name().startswith("qemu-system"):
                        t = proc.cpu_times()
                        emulator[ident] = max(emulator.get(ident, 0), t.user + t.system)
                except psutil.Error:
                    continue
            peak_rss = max(peak_rss, rss)
            load = max(load, os.getloadavg()[0])
            try:
                child.wait(timeout=0.05 if end_window is not None else 0.5)
            except subprocess.TimeoutExpired:
                pass
        rc = child.wait()
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if last is None:
        last = cpu_sample()
        seconds = (time.monotonic_ns() - start) / 1e9
        if release is not None:
            release()
            released_ns = time.time_ns()
    def delta(field):
        return sum(last["cores"][str(i)][field] - initial["cores"][str(i)][field] for i in cores)
    cap, busy = delta(1), delta(0)
    user = after.ru_utime - before.ru_utime
    system = after.ru_stime - before.ru_stime
    # If an emulator fails before writing its final wait4 receipt, tree CPU is an upper bound.
    residual = max(0, busy - (user + system) * hz) / cap if cap else None
    qemu_ns, usage = emulator_usage(arm_folder, side, expected_vms)
    if endpoint is not None:
        qemu_ns = endpoint["user_ns"] + endpoint["system_ns"]
        usage = [endpoint]
    external = max(0, busy - qemu_ns * hz / 1e9) / cap if cap and qemu_ns is not None else None
    candidates = []
    for pid, (name, born, cpu, ticks) in last["processes"].items():
        if int(pid) in own or int(pid) == os.getpid():
            continue
        first = initial["processes"].get(pid)
        if first and first[1] == born:
            used = ticks - first[3]
        elif born * 10**9 >= initial["boottime_ns"] * hz:
            used = ticks
        else:
            continue
        if used <= 0:
            continue
        info = process_info(pid)
        if not info:
            continue
        _, mask, exe, copied = info
        cls = None
        if exe in HEAVY or exe.startswith("stress-ng-"):
            cls = "benchmark, stress or training"
        elif exe in BUILD and len(mask) == os.cpu_count():
            cls = "unpinned build"
        elif copied is not None:
            baseline = copies.get(pid)
            copied_before = baseline[3] if baseline and baseline[0] == info[0] else None
            if not first:
                copied_before = 0
            if copied_before is not None and copied - copied_before >= 2**30:
                cls = "GiB copy"
        candidates.append(dict(pid=int(pid), name=name, cpu=cpu, ticks=used,
                               cpu_fraction=used / (hz * seconds), classification=cls))
    causes = []
    fraction = external if external is not None else residual
    if fraction is not None and fraction > .5:
        causes.append(dict(criterion="timing-core-busy", fraction=fraction,
                           source="wait4" if external is not None else "lower bound"))
    heavy = [p for p in candidates if p["classification"] == "GiB copy"
             or (p["classification"] and p["cpu_fraction"] >= .5)]
    if load > 48 and heavy:
        causes.append(dict(criterion="host-load1", process=max(heavy, key=lambda p:p["ticks"])))
    return rc, dict(**({"released_ns":released_ns, "lease_endpoint":endpoint["file"] if endpoint else "collector exit"}
                       if release is not None else {}), timing_cpus=cores, busy_ticks=busy, capacity_ticks=cap, tick_hz=hz,
                    elapsed_s=seconds, load1_peak=load, external_busy_lower_bound=residual,
                    emulator_cpu_ns=qemu_ns, emulator_usage=usage, external_busy_fraction=external,
                    sampled_qemu_cpu_s=sum(emulator.values()), tree_user_s=user, tree_system_s=system,
                    peak_tree_rss_bytes=peak_rss, causes=causes)
