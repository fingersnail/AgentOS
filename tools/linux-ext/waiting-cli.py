#!/usr/bin/env python3
"""Measure the Chapter 2.1 simultaneous CLI wait inside a disposable Linux guest."""
import argparse
import json
import os
from pathlib import Path
import resource
import subprocess
import sys
import tempfile
import threading
import time


def memory():
    fields = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        key, value = line.split(":", 1)
        if key in ("MemTotal", "MemAvailable", "MemFree"):
            fields[key] = int(value.split()[0]) * 1024
    return fields


def measure(cli, count, timeout):
    sys.path.insert(0, "/m7/tests")
    from q1.coordination import waiting_cli
    from q1.tcp import ThreadingHTTPServer

    uid = int(os.environ["M7_FIXTURE_UID"])
    gid = int(os.environ["M7_FIXTURE_GID"])
    if os.geteuid() != 0 or uid == 0 or not Path("/m7/tests").is_dir():
        raise RuntimeError("expected the tools/linux-ext guest and its fixture UID")
    # The coordinator holds subprocess pipes, two relay listeners, both ends of
    # each active relay and one pending response per lane. Size the controller
    # before dropping its guest capabilities, using one setup for all sizes.
    budget = 32 * 512 + 128
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft != resource.RLIM_INFINITY and soft < budget:
        ceiling = hard if hard == resource.RLIM_INFINITY else max(hard, budget)
        resource.setrlimit(resource.RLIMIT_NOFILE, (budget, ceiling))
    ThreadingHTTPServer.request_queue_size = max(512, ThreadingHTTPServer.request_queue_size)
    os.setgroups([])
    os.setgid(gid)
    os.setuid(uid)
    out = Path("/out")
    with tempfile.TemporaryDirectory() as work:
        os.environ["HOME"] = work
        lanes = Path(work) / "lanes"
        samples = []
        done = threading.Event()

        def sample():
            while not done.is_set():
                fields = memory()
                samples.append((time.monotonic_ns(), fields))
                done.wait(.001 if count <= 16 else .01)

        sampler = threading.Thread(target=sample)
        sampler.start()
        try:
            initial = memory()
            begin = time.monotonic_ns()
            metrics = waiting_cli(cli, count, lanes, timeout)
        finally:
            done.set()
            sampler.join()
        calls = json.loads((lanes / "model/calls.json").read_bytes())["calls"]
        starts = {}
        for call in calls:
            starts.setdefault(call["lane"], call["start_ns"])
        if len(starts) != count:
            raise ValueError("incomplete simultaneous wait")
        reached = max(starts.values())
        sampled = []
        with (out / "waiting-samples.jsonl").open("w") as f:
            for i in range(count):
                row = json.loads((lanes / str(i) / "waiting.json").read_bytes())
                sampled.append(row["at_ns"])
                print(json.dumps(dict(lane=i, request_ns=starts[f"task-{i}"], **row)), file=f)
        # The fixture holds all responses through the last process-tree snapshot.
        last_sample = max(sampled)
        held = [(t, m) for t, m in samples if reached <= t <= last_sample]
        if not held:
            raise ValueError("no guest memory sample inside the simultaneous wait")
        stamp, mem = held[-1]
        result = dict(cli=cli, size=count, status="MEASURED", **metrics,
                      guest_mem_total_bytes=mem["MemTotal"], guest_free_bytes=mem["MemFree"],
                      guest_available_bytes=mem["MemAvailable"], initial_available_bytes=initial["MemAvailable"],
                      startup_ns=reached-begin, start_ns=begin, all_waiting_ns=reached,
                      mem_sample_ns=stamp, last_process_sample_ns=last_sample,
                      controller_nofile=resource.getrlimit(resource.RLIMIT_NOFILE)[0],
                      listener_backlog=ThreadingHTTPServer.request_queue_size,
                      vcpus=len(os.sched_getaffinity(0)))
        (out / "waiting.json").write_text(json.dumps(result, indent=2) + "\n")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--cli", choices=("codex", "claude"), required=True)
    p.add_argument("--count", type=int, choices=(1, 16, 128, 256, 512), required=True)
    p.add_argument("--memory-mib", type=int, default=65536)
    p.add_argument("--timeout", type=int, default=900)
    p.add_argument("--out", type=Path)
    p.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    a = p.parse_args()
    if a.inside:
        measure(a.cli, a.count, a.timeout)
        return
    if a.out is None or not 512 <= a.memory_mib <= 65536:
        p.error("--out and guest RAM in [512,65536] MiB are required")
    guest = Path(__file__).with_name("guest.py")
    subprocess.run([sys.executable, "-B", guest, "--out", a.out, "--smp", "8",
                    "--memory-mib", str(a.memory_mib), "--min-host-available-gib", "80",
                    "--timeout", str(a.timeout + 120), "--", "python3", "-B",
                    "/m7/tools/linux-ext/waiting-cli.py", "--inside", "--cli", a.cli,
                    "--count", str(a.count), "--timeout", str(a.timeout)], check=True)


if __name__ == "__main__":
    main()
