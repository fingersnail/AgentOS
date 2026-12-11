"""Spawn and account for one Linux child, optionally sampling it while it runs."""
import os
import signal
import time
from typing import NamedTuple


class ChildUsage(NamedTuple):
    pid: int
    started_ns: int
    spawned_ns: int
    reaped_ns: int
    returncode: int
    usage: object


def run(argv, *, sample=None, interval=0.05, env=None):
    started = time.monotonic_ns()
    pid = os.posix_spawnp(argv[0], argv, os.environ if env is None else env)
    spawned = time.monotonic_ns()

    def forward(sig, _frame=None):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass

    handlers = {}
    reaped = False
    try:
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            handlers[sig] = signal.signal(sig, forward)
        while True:
            child, status, usage = os.wait4(pid, os.WNOHANG if sample else 0)
            if child:
                reaped = True
                break
            sample(pid)
            time.sleep(interval)
        end = time.monotonic_ns()
    finally:
        if not reaped:
            forward(signal.SIGKILL)
            os.waitpid(pid, 0)
        for sig, previous in handlers.items():
            signal.signal(sig, previous)
    rc = os.waitstatus_to_exitcode(status)
    return ChildUsage(pid, started, spawned, end, rc if rc >= 0 else 128 - rc, usage)
