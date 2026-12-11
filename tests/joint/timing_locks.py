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
def reserve_group(group, *, latest_start=None, cpus=None):
    members = set(TERMINAL_GROUPS[group] if cpus is None else cpus)
    if not members:
        raise ValueError("a timing reservation needs at least one CPU")
    HOST_LOCK_DIR.mkdir(mode=0o700, exist_ok=True)
    with ExitStack() as locks:
        def acquire(label, flag):
            path = HOST_LOCK_DIR / f".host-{label}.lock"
            try:
                handle = path.open("a")
            except PermissionError:
                handle = path.open("rb")
            _flock(locks.enter_context(handle), flag, group, latest_start)

        # Keep the whole-group locks compatible with existing collectors. A
        # slot can cross their boundaries, so lock each partial overlap's CPUs.
        remaining = members.copy()
        for label, group_cpus in GROUPS.items():
            if members.isdisjoint(group_cpus):
                continue
            if members.issuperset(group_cpus):
                acquire(label, fcntl.LOCK_EX)
                remaining.difference_update(group_cpus)
            else:
                acquire(label, fcntl.LOCK_SH)
        for cpu in sorted(remaining):
            acquire(f"cpu-{cpu}", fcntl.LOCK_EX)
        yield
