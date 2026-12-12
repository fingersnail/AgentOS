"""Measure the actual host QEMU process, including all vCPU and I/O threads."""

from contextlib import contextmanager
import ctypes
import errno
import json
import os
import re
import resource
import select
from pathlib import Path
import subprocess
import time


def sample(pid, *, kvm=False):
    before = time.monotonic_ns() if kvm else None
    line = Path(f"/proc/{pid}/stat").read_text()
    after = time.monotonic_ns()
    fields = line[line.rindex(")") + 2 :].split()
    tick = 1_000_000_000 // os.sysconf("SC_CLK_TCK")
    row = dict(
        user_ns=int(fields[11]) * tick,
        system_ns=int(fields[12]) * tick,
        pid=pid, start_ticks=int(fields[19]), user_ticks=int(fields[11]), system_ticks=int(fields[12]),
        rss_bytes=int(fields[21]) * os.sysconf("SC_PAGE_SIZE"),
        sampled_ns=after,
    )
    if kvm and len(fields) > 40:
        row.update(kvm_guest_ticks=int(fields[40]), kvm_sample_before_ns=before, kvm_sample_after_ns=after)
    return row


@contextmanager
def event_wait(path):
    """Wake on a boundary write or on the next 10 ms RSS sample."""
    path.touch(exist_ok=True)
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "inotify_init1")
    try:
        if libc.inotify_add_watch(fd, os.fsencode(path), 2) < 0:  # IN_MODIFY
            error = ctypes.get_errno()
            if os.environ.get("AGENT_OS_FUNCTIONAL_POLL") == "1" and error in (errno.ENOSPC, errno.EMFILE):
                yield "poll", lambda: time.sleep(.01)
                return
            raise OSError(error, "inotify_add_watch on guest boundary file")
        def wait():
            if select.select([fd], [], [], .01)[0]:
                os.read(fd, 65536)
        yield "inotify", wait
    finally:
        os.close(fd)


def run(argv, out, timeout, *, vcpus=None, progress_clock=None, arm_timeout=None):
    kvm = any(option == "-machine" and "accel=kvm" in str(value).split(",")
              for option, value in zip(argv, argv[1:]))
    completed = {}
    current = first = None
    peak = samples = offset = 0
    last_boundary = time.monotonic()
    deadline = last_boundary + arm_timeout if arm_timeout is not None else None
    progress = out / "host-events.jsonl"
    # A single QEMU process serves the 9p opens of every guest session.
    # Set its soft limit at exec so the launcher and native guest programs keep their own limits.
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    launch = argv
    if soft != hard:
        ceiling = "unlimited" if hard == resource.RLIM_INFINITY else str(hard)
        launch = ["prlimit", f"--nofile={ceiling}:", "--", *argv]
    with event_wait(progress) as (method, wait), (out / "console.log").open("wb") as log:
        child = subprocess.Popen(launch, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        try:
            while True:
                pid, status, usage = os.wait4(child.pid, os.WNOHANG)
                if pid:
                    child.returncode = os.waitstatus_to_exitcode(status)
                    break
                row = sample(child.pid)
                if current:
                    peak = max(peak, row["rss_bytes"])
                    samples += 1
                if progress.exists():
                    with progress.open("rb") as f:
                        f.seek(offset)
                        for line in f:
                            if not line.endswith(b"\n"):
                                break
                            offset += len(line)
                            event = json.loads(line)
                            last_boundary = time.monotonic()
                            row = sample(child.pid, kvm=kvm)
                            if event["phase"] == "start":
                                current, first = event["trial"], row
                                load_at_start = os.getloadavg()[0]
                                peak, samples = row["rss_bytes"], 1
                            elif current == event["trial"]:
                                window = dict(qemu_pid=pid or child.pid, host_tick_hz=os.sysconf("SC_CLK_TCK"),
                                              expected_cpus=vcpus,
                                              start=dict(at_ns=first["sampled_ns"], qemu=first),
                                              end=dict(at_ns=row["sampled_ns"], qemu=row),
                                              boundary_monitor=method, functional_only=method == "poll",
                                              peak_rss_bytes=max(peak, row["rss_bytes"]), rss_samples=samples)
                                if not re.fullmatch(r"[a-zA-Z0-9_-]+(?:/[a-zA-Z0-9_-]+)*", current):
                                    raise ValueError("invalid trial name in guest marker")
                                directory = out / current
                                directory.mkdir(parents=True, exist_ok=True)
                                (directory / "vcpu-window.json").write_text(json.dumps(window) + "\n")
                                completed[current] = dict(
                                    initial_rss_bytes=first["rss_bytes"], peak_rss_growth_bytes=max(peak,row["rss_bytes"])-first["rss_bytes"],
                                    user_ns=row["user_ns"] - first["user_ns"],
                                    system_ns=row["system_ns"] - first["system_ns"],
                                    boundary_monitor=method, functional_only=method == "poll",
                                    peak_rss_bytes=max(peak, row["rss_bytes"]),
                                    wall_ns=row["sampled_ns"] - first["sampled_ns"],
                                    samples=samples,
                                    load1_start=load_at_start,
                                    load1_end=os.getloadavg()[0],
                                )
                                current = None
                            if event.get("ack"):
                                tmp = out / ".boundary.tmp"
                                tmp.write_text(event["phase"])
                                tmp.replace(out / ".boundary")
                now = time.monotonic()
                if deadline is not None and now >= deadline:
                    raise TimeoutError(f"guest exceeded the {arm_timeout}s arm limit")
                if now - max(last_boundary, progress_clock() if progress_clock else 0) >= timeout:
                    raise TimeoutError(f"guest made no measured progress for {timeout}s")
                wait()
        finally:
            if child.returncode is None:
                child.kill()
                child.wait()
    report = dict(
        host_tick_hz=os.sysconf("SC_CLK_TCK"),
        boundary_monitor=method, functional_only=method == "poll",
        sample_period_ns=10_000_000,
        user_ns=round(usage.ru_utime * 1e9),
        system_ns=round(usage.ru_stime * 1e9),
        peak_rss_bytes=usage.ru_maxrss * 1024,
        trials=completed,
    )
    (out / "host-qemu.json").write_text(json.dumps(report, indent=2) + "\n")
    if child.returncode:
        raise subprocess.CalledProcessError(child.returncode, argv)
