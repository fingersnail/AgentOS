#!/usr/bin/env python3
"""Load, observe or unload the partial M7 scheduler. Only the loader/sampler needs privilege."""

import argparse
import contextlib
import ctypes as C
import errno
import fcntl
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import time

from waits import sample, read

BPFFS = Path("/sys/fs/bpf")
LINKS = BPFFS / "m7_links"
STATE = Path("/sys/kernel/sched_ext")
RUN = Path("/run/m7-wait")
STATUS = RUN / "status.json"
NAMES = ("m7_wait_edges", "m7_wait_hint", "m7_wait_counts", "m7_wait_tasks")
COUNTERS = ["enqueue", "boost", "near", "dispatch", "idle_local", "contested", "steal"]


class Maps:
    def __init__(self):
        self.lib = C.CDLL("libbpf.so.1", use_errno=True)
        cpus = self.lib.libbpf_num_possible_cpus()
        if cpus <= 0:
            raise OSError(-cpus, "libbpf_num_possible_cpus")
        self.counter_values = C.c_uint64 * cpus
        self.fd = {}
        for name in NAMES:
            fd = self.lib.bpf_obj_get(os.fsencode(BPFFS / name))
            if fd < 0 and name == "m7_wait_tasks" and C.get_errno() == errno.ENOENT:
                continue  # Previously built objects use the procfs participant scan.
            if fd < 0:
                raise OSError(C.get_errno(), name)
            self.fd[name] = fd

    def participants(self):
        fd = self.fd.get("m7_wait_tasks")
        if fd is None:
            return None
        groups = {}
        size = 256
        tids, tgids = (C.c_uint32 * size)(), (C.c_uint32 * size)()
        cursor, previous = C.c_uint32(), None
        while True:
            count = C.c_uint32(size)
            rc = self.lib.bpf_map_lookup_batch(fd, previous, C.byref(cursor), tids, tgids, C.byref(count), None)
            if rc and C.get_errno() != errno.ENOENT:
                raise OSError(C.get_errno(), "read sched_ext participants")
            for i in range(count.value):
                groups.setdefault(tgids[i], []).append(tids[i])
            if rc:
                return groups
            previous = C.byref(cursor)

    def synchronize(self, name, previous, current):
        for key in previous.keys() - current.keys():
            if self.lib.bpf_map_delete_elem(self.fd[name], key):
                raise OSError(C.get_errno(), "delete " + name)
        for key, value in current.items():
            if previous.get(key) != value and self.lib.bpf_map_update_elem(
                self.fd[name], key, value, C.c_uint64(0)
            ):
                raise OSError(C.get_errno(), "update " + name)
        return current

    def counters(self):
        result = {}
        for index, name in enumerate(COUNTERS):
            values = self.counter_values()
            if self.lib.bpf_map_lookup_elem(self.fd[NAMES[2]], struct.pack("=I", index), values):
                if name == "steal" and C.get_errno() == errno.ENOENT:
                    continue  # Original object had two global queues.
                raise OSError(C.get_errno(), "lookup counter")
            result[name] = sum(values)
        result["decisions"] = result["enqueue"] + result["near"] + result["idle_local"]
        return result


def atomic(path, obj):
    stage = path.with_suffix(".tmp")
    stage.write_text(json.dumps(obj) + "\n")
    stage.replace(path)


def task_start(pid):
    fields = read(Path(f"/proc/{pid}/stat")).rpartition(") ")[2].split()
    return fields[19] if len(fields) > 19 and fields[0] != "Z" else None


def observe(period):
    running = True

    def stop(*_):
        nonlocal running
        running = False

    signal.signal(signal.SIGTERM, stop)
    maps = Maps()
    old_edges, old_hints = {}, {}
    samples = peak = 0
    kinds = [0, 0, 0, 0]
    while running and read(STATE / "root/ops").strip() == "m7_wait":
        started = time.process_time()
        edges, hints, tasks, sleeping = sample(maps.participants())
        old_edges = maps.synchronize(
            NAMES[0], old_edges, {struct.pack("=II", *k): struct.pack("=I", v) for k, v in edges.items()}
        )
        old_hints = maps.synchronize(
            NAMES[1], old_hints, {struct.pack("=I", k): struct.pack("=Ii", *v) for k, v in hints.items()}
        )
        peak = max(peak, len(edges))
        for kind in edges.values():
            kinds[kind] += 1
        samples += 1
        atomic(
            STATUS,
            dict(
                owner=os.getpid(),
                updated_ns=time.monotonic_ns(),
                observer_cpu_ns=time.process_time_ns(),
                participants=tasks,
                sleeping_threads=sleeping,
                edges=len(edges),
                peak_edges=peak,
                samples=samples,
                period_s=period,
                edge_samples=dict(zip(["child", "pipe", "socket"], kinds[1:])),
                counters=maps.counters(),
            ),
        )
        # One expensive descriptor census should not immediately trigger another.
        # Refresh the inexpensive dispatch counters during the cooldown so that
        # short deployments see the decisions made within their own lifetime.
        published = time.monotonic()
        deadline = published + max(period, (time.process_time() - started) * 9)
        while running:
            delay = deadline - time.monotonic()
            if delay <= 0:
                break
            time.sleep(min(delay, 0.1))
            if time.monotonic() < deadline:
                status = json.loads(STATUS.read_text())
                if old_hints and time.monotonic() - published >= max(period, 0.2):
                    old_edges = maps.synchronize(NAMES[0], old_edges, {})
                    old_hints = maps.synchronize(NAMES[1], old_hints, {})
                    status["edges"] = 0
                status.update(counters=maps.counters(), observer_cpu_ns=time.process_time_ns())
                atomic(STATUS, status)


def snapshot():
    enabled = read(STATE / "root/ops").strip() == "m7_wait"
    data = json.loads(STATUS.read_text()) if enabled and STATUS.is_file() else {}
    alive = identity()
    return dict(enabled=enabled, observing=bool(data and alive and alive[0] == data["owner"]), **data)


def identity():
    if (RUN / "observer.json").exists():
        pid, started = json.loads((RUN / "observer.json").read_text())
        if started is not None and task_start(pid) == started:
            return pid, started


def unload():
    own = identity()
    if own:
        with contextlib.suppress(ProcessLookupError):
            os.kill(own[0], signal.SIGTERM)
        end = time.monotonic() + 3
        while identity() and time.monotonic() < end:
            time.sleep(0.02)
        if identity():
            raise RuntimeError("sampler has not exited")
    for path in [LINKS / "m7_wait", *(BPFFS / n for n in NAMES)]:
        path.unlink(missing_ok=True)
    if LINKS.is_dir():
        LINKS.rmdir()
    end = time.monotonic() + 3
    while read(STATE / "root/ops").strip() == "m7_wait":
        if time.monotonic() >= end:
            raise RuntimeError("kernel has not detached the scheduler")
        time.sleep(0.01)
    for name in ["observer.json", "status.json"]:
        (RUN / name).unlink(missing_ok=True)


def start(obj, log, period):
    if (
        read(STATE / "state").strip() != "disabled"
        or LINKS.exists()
        or any((BPFFS / n).exists() for n in NAMES)
    ):
        raise RuntimeError("scheduler or M7 pins already present")
    # Partial mode includes pre-existing EXT tasks. Refuse to adopt an unrelated deployment.
    if sample()[2]:
        raise RuntimeError("SCHED_EXT tasks already exist")
    LINKS.mkdir()
    try:
        with log.open("w") as out:
            subprocess.run(
                ["bpftool", "struct_ops", "register", obj, LINKS],
                stdout=out,
                stderr=subprocess.STDOUT,
                check=True,
            )
        with (RUN / "observer.log").open("w") as out:
            observer = subprocess.Popen(
                [sys.executable, __file__, "observe", "--period", str(period)],
                stdout=out,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        atomic(RUN / "observer.json", [observer.pid, task_start(observer.pid)])
        end = time.monotonic() + 5
        while not snapshot()["observing"]:
            if observer.poll() is not None or time.monotonic() > end:
                raise RuntimeError("sampler failed; see /run/m7-wait/observer.log")
            time.sleep(0.02)
    except BaseException:
        unload()
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["start", "stop", "status", "observe"])
    parser.add_argument("--object", type=Path)
    parser.add_argument("--log", type=Path, default=RUN / "verifier.log")
    parser.add_argument("--period", type=float, default=0.02)
    args = parser.parse_args()
    if args.action == "status":
        print(json.dumps(snapshot()))
        return
    if os.geteuid() != 0:
        parser.error("loader and observer require administrator privileges")
    os.umask(0o022)
    if not 0.001 <= args.period <= 2:
        parser.error("period must be between 0.001 and 2 seconds")
    if args.action == "observe":
        observe(args.period)
        return
    RUN.mkdir(mode=0o755, exist_ok=True)
    with (RUN / "control.lock").open("a") as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        if args.action == "start":
            if not args.object:
                parser.error("start requires --object")
            start(args.object, args.log, args.period)
        elif identity() or read(STATE / "root/ops").strip() == "m7_wait" or LINKS.is_dir():
            unload()
        print(json.dumps(snapshot()))


if __name__ == "__main__":
    main()
