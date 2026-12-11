#!/usr/bin/env python3
"""Run a CLI or a deployment tree, inspect one run, and stop its descendants."""

import argparse
import ctypes
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time

from client import executable, original_path, SHIMS
from scheduler import STATUS, snapshot, task_start, atomic

def descendants(root):
    found, pending = {}, [root]
    while pending:
        parent = pending.pop()
        for file in Path(f"/proc/{parent}/task").glob("*/children"):
            try:
                children = map(int, file.read_text().split())
                for child in children:
                    fields = Path(f"/proc/{child}/stat").read_text().rpartition(") ")[2].split()
                    if len(fields) > 19 and int(fields[1]) == parent and child not in found:
                        found[child] = fields[19]
                        pending.append(child)
            except (OSError, ValueError):
                continue
    return found


def send(pid, sig, started=None):
    try:
        fd = os.pidfd_open(pid)
    except ProcessLookupError:
        return
    try:
        if started is None or task_start(pid) == started:
            signal.pidfd_send_signal(fd, sig)
    except ProcessLookupError:
        pass
    finally:
        os.close(fd)


def steps(out):
    with (out / "interpreter.jsonl").open() as log:
        return sum(1 for line in log if line.endswith("\n"))


def run(args):
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        raise ValueError("run needs a command")
    sched, resident = args.scheduler == "on", args.interpreter == "on"
    first = snapshot() if sched else {}
    if sched and not first["observing"]:
        raise ValueError("partial scheduler and observer must be running")
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    stats = args.out / "interpreter.jsonl"
    stats.touch(mode=0o600)
    env = os.environ.copy()
    env["PATH"] = original_path()
    env["M7_INTERPRETER_MODE"] = args.interpreter
    if resident:
        for cli in ("codex", "claude"):
            exe = executable(cli, env["PATH"])
            if exe:
                env["M7_EXEC_" + cli.upper()] = exe
                if os.path.isabs(command[0]) and Path(command[0]).resolve() == Path(exe).resolve():
                    command = [str(SHIMS / cli), *command[1:]]
        env["M7_INTERPRETER_STATS"] = str(stats)
        env["PATH"] = str(SHIMS) + os.pathsep + env["PATH"]
    # A deployment may double-fork or start new sessions. Adopt its orphans so a
    # completed or interrupted run cannot leave an interpreter or a service behind.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
    pid = os.getpid()
    received = 0

    def stop(sig, _):
        nonlocal received
        received = sig

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, stop)

    def policy():
        os.sched_setscheduler(0, 7 if sched else os.SCHED_OTHER, os.sched_param(0))

    now = time.monotonic_ns()
    state = dict(
        supervisor=pid,
        start_ticks=task_start(pid),
        scheduler=args.scheduler,
        interpreter=args.interpreter,
        started_ns=now,
        finished=False,
        scheduler_start=first,
    )
    state_path = args.out / "run.json"
    atomic(state_path, state)
    peak = first.get("edges", 0)
    try:
        process = subprocess.Popen(command, env=env, start_new_session=True, preexec_fn=policy)
        fd = os.pidfd_open(process.pid)
        try:
            while process.poll() is None and not received:
                if not select.select([fd], [], [], 0.1)[0] and sched and STATUS.exists():
                    peak = max(peak, json.loads(STATUS.read_text())["edges"])
        finally:
            os.close(fd)
        rc = process.returncode
    finally:
        for sig in (signal.SIGTERM, signal.SIGKILL):
            for child, born in reversed(descendants(pid).items()):
                send(child, sig, born)
            until = time.monotonic() + 1
            while descendants(pid) and time.monotonic() < until:
                try:
                    os.waitpid(-1, os.WNOHANG)
                except ChildProcessError:
                    break
                time.sleep(0.01)
        last = snapshot() if sched else {}
        decisions = last.get("counters", {}).get("decisions", 0) - first.get("counters", {}).get(
            "decisions", 0
        )
        if args.worker_log:
            stats.write_bytes(args.worker_log.read_bytes())
        state.update(
            finished=True,
            status=128 + received if received else locals().get("rc"),
            scheduler_decisions=decisions,
            peak_wait_edges=peak,
            interpreter_steps=steps(args.out),
            wall_ns=time.monotonic_ns() - now,
            scheduler_end=last,
        )
        atomic(state_path, state)
    if sched and not last["observing"]:
        raise RuntimeError("partial scheduler or observer stopped during the run")
    return 128 + received if received else rc if rc >= 0 else 128 - rc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    runp = sub.add_parser("run")
    for action in [runp, sub.add_parser("status"), sub.add_parser("stop")]:
        action.add_argument("--out", required=True, type=Path)
    runp.add_argument("--scheduler", choices=["on", "off"], default="off")
    runp.add_argument("--interpreter", choices=["on", "off"], default="off")
    runp.add_argument("--worker-log", type=Path, help="step log from this task's leased interpreter")
    runp.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    args.out = args.out.resolve()
    if args.action == "run":
        return run(args)
    state = json.loads((args.out / "run.json").read_text())
    if args.action == "stop" and not state["finished"]:
        send(state["supervisor"], signal.SIGTERM, state["start_ticks"])
    if args.action == "status":
        print(
            json.dumps(
                state
                | dict(
                    interpreter_steps=steps(args.out),
                    active=task_start(state["supervisor"]) == state["start_ticks"] and not state["finished"],
                    scheduler_now=snapshot() if state["scheduler"] == "on" else {},
                )
            )
        )


if __name__ == "__main__":
    sys.exit(main())
