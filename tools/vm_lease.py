"""Reserve VM and placement locks before starting a guest's measurement window."""
from contextlib import contextmanager, ExitStack
import fcntl
import os
from pathlib import Path
import sys


@contextmanager
def reservation(paths, *, shared=()):
    """Acquire all locks together. Never wait on one resource while holding another."""
    modes = dict.fromkeys(map(Path, paths), fcntl.LOCK_EX)
    for path in shared:
        modes.setdefault(Path(path), fcntl.LOCK_SH)
    while True:
        with ExitStack() as stack:
            handles = []
            for path, mode in modes.items():
                handle = stack.enter_context(path.open("a"))
                try:
                    fcntl.flock(handle, mode | fcntl.LOCK_NB)
                except BlockingIOError:
                    break
                handles.append(handle)
            else:
                yield handles
                return
        with path.open("a") as handle:
            fcntl.flock(handle, mode)


def flock_mode(fdinfo):
    for line in fdinfo.read_text().splitlines():
        fields = line.split()
        if len(fields) > 4 and fields[0] == "lock:" and fields[2] == "FLOCK":
            if fields[4] in ("READ", "WRITE"):
                return fields[4]
    return None


def inherited(path):
    """A launch can reuse a reservation held across exec or by its waiting ancestor."""
    if os.environ.get("AGENT_OS_VM_RESERVED") != "1":
        return False
    pid = os.getpid()
    target = path.stat()
    shared = os.environ.get("AGENT_OS_VM_LEASE_MODE") == "shared"
    while pid > 1:
        proc = Path("/proc") / str(pid)
        try:
            for fd in (proc / "fd").iterdir():
                try:
                    if os.path.samestat(fd.stat(), target):
                        mode = flock_mode(proc / "fdinfo" / fd.name)
                        if mode == "WRITE" or shared and mode == "READ":
                            return True
                except (FileNotFoundError, PermissionError):
                    continue
            pid = int((proc / "stat").read_text().rsplit(") ", 1)[1].split()[1])
        except (FileNotFoundError, PermissionError):
            break
    return False


def main(argv):
    if not argv:
        raise SystemExit("usage: remote-vm-run.sh COMMAND [ARG ...]")
    path = Path(os.environ["AGENT_OS_TOOLCHAIN_DIR"]) / "vm/vm.lock"
    stages = os.environ.get("AGENT_OS_BOOT_STAGES")
    if stages:
        from boot_stages import mark
        mark("lease-check")
    if path.exists() and inherited(path):
        if stages:
            mark("lease-inherited")
        os.execvp(argv[0], argv)
    if stages:
        mark("lease-wait")
    with reservation([path]) as (lease,):
        if stages:
            mark("lease-acquired")
        os.set_inheritable(lease.fileno(), True)
        os.environ["AGENT_OS_VM_RESERVED"] = "1"
        os.execvp(argv[0], argv)


if __name__ == "__main__":
    main(sys.argv[1:])
