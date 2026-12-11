"""Linux counterparts for the registered event, IPC, and incremental stream probes."""
import argparse
import json
import math
import mmap
import os
from pathlib import Path
import resource
import select
import signal
import socket
import struct
import tempfile
import time

from baselines import q3
from benchmarks.host_load import assess_load, load_snapshot
from q1.coordination import available_resources


def distribution(values):
    ordered = sorted(values)
    if not ordered or ordered[0] < 0:
        raise ValueError("missing or negative timing sample")
    return {key: ordered[math.ceil(len(ordered) * fraction) - 1]
            for key, fraction in (("p50_ns", .50), ("p99_ns", .99), ("max_ns", 1))}


def event_wake(count):
    memory, tids = available_resources()
    if tids is not None and tids <= count:
        raise RuntimeError(f"{count} sleepers require more than the {tids} free cgroup PID slots")
    # All children share the parent's pages. Reserve room for a stack and page
    # tables per child before forking a large cohort on the shared host.
    if memory < (count + 1) * 2 * 1024**2:
        raise RuntimeError(f"insufficient available memory for {count} sleepers: {memory} bytes")
    descriptor = os.eventfd(0, os.EFD_SEMAPHORE | os.EFD_CLOEXEC)
    reader, writer = os.pipe()
    children = set()
    try:
        with mmap.mmap(-1, 8 * count) as stamps:
            for index in range(count):
                pid = os.fork()
                if pid == 0:
                    try:
                        os.close(reader)
                        signal.alarm(300)
                        os.write(writer, b"r")
                        os.close(writer)
                        if os.eventfd_read(descriptor) != 1:
                            os._exit(2)
                        struct.pack_into("=Q", stamps, index * 8, time.monotonic_ns())
                        os._exit(0)
                    except BaseException:
                        os._exit(1)
                children.add(pid)
            os.close(writer)
            writer = None
            ready = 0
            deadline = time.monotonic() + 60
            while ready < count:
                if not select.select([reader], [], [], max(0, deadline-time.monotonic()))[0]:
                    raise TimeoutError("sleepers did not reach the ready barrier")
                block = os.read(reader, count-ready)
                if not block:
                    raise RuntimeError("a sleeper exited before registering")
                ready += len(block)
            # Readiness precedes the blocking syscall by a few instructions.
            # Only start timing when every single-threaded child is sleeping.
            pending = children.copy()
            while pending:
                pending = {pid for pid in pending
                           if Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "S"}
                if pending and time.monotonic() >= deadline:
                    raise TimeoutError("registered processes did not all enter blocking reads")
            published = time.monotonic_ns()
            os.eventfd_write(descriptor, count)
            for pid in tuple(children):
                _, status = os.waitpid(pid, 0)
                children.remove(pid)
                if status:
                    raise ChildProcessError(f"eventfd sleeper {pid} exited with wait status {status}")
            samples = [instant - published for instant, in struct.iter_unpack("=Q", stamps)]
            return dict(processes=count, registered=ready, published_ns=published,
                        samples_ns=samples, **distribution(samples))
    finally:
        for pid in children:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
        if writer is not None:
            os.close(writer)
        os.close(reader)
        os.close(descriptor)


def socket_calls(count):
    caller, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    with caller, peer:
        pid = os.fork()
        if pid == 0:
            try:
                caller.close()
                peer.sendall(b"r")
                while request := peer.recv(1):
                    peer.sendall(request)
                os._exit(0)
            except BaseException:
                os._exit(1)
        peer.close()
        samples = []
        try:
            caller.settimeout(15)
            if caller.recv(1) != b"r":
                raise RuntimeError("Unix socket peer failed to register")
            for i in range(count):
                request = bytes([i % 256])
                start = time.monotonic_ns()
                caller.sendall(request)
                reply = caller.recv(1)
                end = time.monotonic_ns()
                if reply != request:
                    raise ValueError(f"Unix socket reply mismatch at request {i}")
                samples.append(end-start)
        finally:
            caller.close()
            _, status = os.waitpid(pid, 0)
        if status:
            raise ChildProcessError(f"Unix socket peer exited with wait status {status}")
    return dict(caller_pid=os.getpid(), callee_pid=pid, samples_ns=samples, **distribution(samples))


def stream_steps(count, work, seed):
    with tempfile.TemporaryDirectory() as tmp:
        rows = q3.run("linux-python", dict(steps=count, work=work, emit_us=0), seed, Path(tmp))
    steps = [r for r in rows if r["kind"] == "step"]
    value = seed % 65521
    for i, row in enumerate(steps):
        delta = seed + i + (3 if i == count // 2 else 1)
        value = (value + work * delta + work * (work - 1) // 2) % 65521
        if row["output"] != value:
            raise ValueError(f"resident Python arithmetic mismatch at step {i}")
    if len(steps) != count or rows[-1]["result"] != value:
        raise ValueError("incomplete resident Python stream")
    samples = [r["exec_end_ns"]-r["exec_begin_ns"] for r in steps]
    return dict(work=work, seed=seed, samples_ns=samples, events=rows, **distribution(samples))


def process_tree_cpu_ns():
    usage = (resource.getrusage(who) for who in (resource.RUSAGE_SELF, resource.RUSAGE_CHILDREN))
    return round(sum(r.ru_utime + r.ru_stime for r in usage) * 1e9)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("probe", choices=("eventfd", "socket", "python"))
    parser.add_argument("--count", type=int, required=True)
    parser.add_argument("--work", type=int, default=256)
    parser.add_argument("--seed", type=int, default=17)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if not 1 <= args.count <= 10000 or args.work <= 0 or (args.probe == "python" and args.count < 3):
        parser.error("counts must be 1..10000, with at least three steps for an online edit")
    args.out.mkdir(parents=True, exist_ok=False)
    initial_cpu = process_tree_cpu_ns()
    before = load_snapshot()
    start = time.monotonic_ns()
    if args.probe == "python":
        data = stream_steps(args.count, args.work, args.seed)
    elif args.probe == "eventfd":
        data = event_wake(args.count)
    else:
        data = socket_calls(args.count)
    elapsed = time.monotonic_ns() - start
    final_cpu = process_tree_cpu_ns()
    after = load_snapshot()
    load = assess_load(before, after, None, 0, process_cpu_ns=final_cpu-initial_cpu)
    data.update(probe=args.probe, count=args.count, elapsed_ns=elapsed, host_cpu_ns=final_cpu,
                cpu_affinity=sorted(os.sched_getaffinity(0)), clock="CLOCK_MONOTONIC")
    (args.out / "host-span.json").write_text(json.dumps(dict(before=before, after=after)) + "\n")
    (args.out / "load.json").write_text(json.dumps(load) + "\n")
    (args.out / "result.json").write_text(json.dumps(data) + "\n")


if __name__ == "__main__":
    main()
