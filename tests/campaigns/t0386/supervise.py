"""Retain live resource evidence and reap a single resident-worker namespace."""
import json
import os
from pathlib import Path
import resource
import socket
import subprocess
import sys
import time


def read(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def snapshot(group, output, event):
    fields = ("pids.current", "pids.peak", "pids.max", "pids.events", "memory.current",
              "memory.peak", "memory.max", "memory.events")
    record = dict(event=event, monotonic_ns=time.monotonic_ns(),
                  worker_group_processes=len((group / "cgroup.procs").read_text().split()),
                  cgroup={name: read(group / name) for name in fields},
                  collector_service={name: read(group.parent / name) for name in fields})
    # A delegated leaf can have unlimited local pids/memory and still hit a parent limit.
    bounds = []
    for ancestor in group.parents:
        if ancestor == Path("/sys/fs/cgroup"):
            break
        for controller in ("pids", "memory"):
            limit = read(ancestor / (controller + ".max"))
            if limit and limit != "max":
                bounds.append(dict(group=ancestor.name, controller=controller, limit=limit,
                                   current=read(ancestor / (controller + ".current")),
                                   events=read(ancestor / (controller + ".events"))))
    record["ancestor_limits"] = bounds
    try:
        sampler = json.loads((output / "accountant.json").read_bytes())["pid"]
        for pid in (read(Path(f"/proc/{sampler}/task/{sampler}/children")) or "").split():
            proc = Path("/proc") / pid
            if b"--resident-worker" not in (proc / "cmdline").read_bytes().split(b"\0"):
                continue
            status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines() if ":" in line)
            record["worker"] = dict(pid=int(pid), fds=len(os.listdir(proc / "fd")),
                                    nofile=resource.prlimit(int(pid), resource.RLIMIT_NOFILE),
                                    wchan=read(proc / "wchan"), **{k: status[k].strip() for k in
                                    ("State", "Threads", "VmRSS", "VmHWM", "FDSize") if k in status})
            break
    except (OSError, ValueError):
        pass  # Worker may exit between the cgroup and /proc observations.
    for name in ("wakes.jsonl", "finished.jsonl", "worker.log"):
        path = output / name
        if path.is_file():
            record[name + "_bytes"] = path.stat().st_size
    with (output / "resources.jsonl").open("a") as log:
        log.write(json.dumps(record) + "\n")


def run_namespace(cmd, log, group, output, *, timeout):
    snapshot(group, output, "before-start")
    with subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT) as proc:
        deadline = time.monotonic() + timeout
        interval = 1
        try:
            while True:
                try:
                    code = proc.wait(timeout=min(interval, max(0, deadline - time.monotonic())))
                    break
                except subprocess.TimeoutExpired:
                    if time.monotonic() >= deadline:
                        snapshot(group, output, "before-timeout-kill")
                        raise subprocess.TimeoutExpired(cmd, timeout) from None
                    snapshot(group, output, "running")
                    interval = 30
            if code:
                snapshot(group, output, "namespace-failed")
                raise subprocess.CalledProcessError(code, cmd)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def finish(pipe, relay, observer, listener, group, output):
    foreground_failed = sys.exc_info()[0] is not None
    actions = []
    try:
        pipe.send(True)
    except (BrokenPipeError, EOFError):
        pass
    finally:
        pipe.close()
    relay.join(10)
    if relay.is_alive():
        actions.append("terminate outside relay")
        relay.terminate()
        relay.join(5)
    if relay.is_alive():
        actions.append("kill outside relay")
        relay.kill()
        relay.join()
    try:
        listener.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
    observer.join(5)
    remaining = (group / "cgroup.procs").read_text().split()
    if remaining:
        snapshot(group, output, "before-descendant-cleanup")
        actions.append("reap delegated worker cgroup")
        (group / "cgroup.kill").write_text("1")
        end = time.monotonic() + 10
        while time.monotonic() < end and (group / "cgroup.procs").read_text().strip():
            time.sleep(.05)
        observer.join(2)
    final = (group / "cgroup.procs").read_text().split()
    receipt = dict(outside_relay_exit=relay.exitcode, observer_joined=not observer.is_alive(),
                   descendants_before_cleanup=len(remaining), remaining_descendants=len(final), actions=actions)
    (output / "cleanup.json").write_text(json.dumps(receipt, indent=2) + "\n")
    if final or observer.is_alive() or (not foreground_failed and (relay.exitcode != 0 or actions)):
        raise RuntimeError(f"resident namespace cleanup: {receipt}")
