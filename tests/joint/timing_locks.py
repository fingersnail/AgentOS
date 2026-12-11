"""Host CPU leases shared by formal benchmarks across independent checkouts."""

from contextlib import ExitStack, contextmanager
import fcntl
import os
from pathlib import Path
import time

from .cpu_groups import GROUPS, TERMINAL_GROUPS


HOST_LOCK_DIR = Path(os.environ.get("AGENT_OS_TIMING_LOCK_DIR", f"/tmp/agent-os-d68-{os.getuid()}"))


class TimingWindowExpired(TimeoutError):
    """The timing group did not become available by the registered latest start."""


def _flock(handle, flag, group, latest_start):
    if latest_start is None:
        fcntl.flock(handle, flag)
        return
    while time.time() <= latest_start:
        try:
            fcntl.flock(handle, flag | fcntl.LOCK_NB)
            return
        except BlockingIOError:
            time.sleep(max(0, min(.25, latest_start - time.time())))
    raise TimingWindowExpired(group)


@contextmanager
def reserve_group(group, *, latest_start=None):
    cpus = TERMINAL_GROUPS[group]
    HOST_LOCK_DIR.mkdir(mode=0o700, exist_ok=True)
    with ExitStack() as locks:
        def acquire(label, flag):
            path = HOST_LOCK_DIR / f".host-{label}.lock"
            try:
                handle = path.open("a")
            except PermissionError:
                handle = path.open("rb")
            _flock(locks.enter_context(handle), flag, group, latest_start)

        if group in GROUPS:
            acquire(group, fcntl.LOCK_EX)
        else:
            parent = next(name for name, members in GROUPS.items() if set(cpus).issubset(members))
            acquire(parent, fcntl.LOCK_SH)
            for cpu in cpus:
                acquire(f"cpu-{cpu}", fcntl.LOCK_EX)
        yield
