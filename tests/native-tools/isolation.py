"""Private scratch and the same exclusive VM lease used by remote-vm-run.sh."""
from contextlib import contextmanager
import os
from pathlib import Path
import runpy
import sys

ROOT = Path(__file__).resolve().parents[2]
RESULTS = Path("/data/agent-os-results")
sys.path.insert(0, str(ROOT / "tools"))
import vm_lease


def private_output(output):
    os.umask(0o077)
    resolved = output.resolve()
    if resolved.is_relative_to(ROOT):
        raise ValueError("output must be outside the repository")
    if RESULTS.is_dir():
        scratch = RESULTS / f".scratch-{os.getuid()}"
        if not resolved.is_relative_to(scratch) or resolved == scratch:
            raise ValueError("this machine requires private results scratch")
    resolved.mkdir(mode=0o700, exist_ok=False)
    tmp = resolved / "tmp"
    tmp.mkdir(mode=0o700)
    os.environ.update(TMPDIR=str(tmp), TMP=str(tmp), TEMP=str(tmp), XDG_CACHE_HOME=str(tmp))
    return resolved


@contextmanager
def locked_vm():
    directory = os.environ.get("AGENT_OS_TOOLCHAIN_DIR")
    if not directory:
        raise ValueError("AGENT_OS_TOOLCHAIN_DIR required for the shared VM lease")
    lock = Path(directory) / "vm/vm.lock"
    if not lock.is_file():
        raise ValueError("missing shared vm/vm.lock")
    if vm_lease.inherited(lock):
        if os.environ.get("AGENT_OS_VM_LEASE_MODE") == "shared":
            raise ValueError("an exclusive VM lease is required")
        yield
        return
    with vm_lease.reservation([lock]):
        old = os.environ.get("AGENT_OS_VM_RESERVED")
        os.environ["AGENT_OS_VM_RESERVED"] = "1"
        try:
            yield
        finally:
            if old is None:
                os.environ.pop("AGENT_OS_VM_RESERVED", None)
            else:
                os.environ["AGENT_OS_VM_RESERVED"] = old


@contextmanager
def probe_lease():
    """Remote runs require the machine lease. Local TCG uses the launcher's core lease."""
    kit = Path(os.environ.get("AGENT_OS_TOOLCHAIN_DIR", ".")) / "vm"
    if RESULTS.is_dir() or os.environ.get("AGENT_OS_REMOTE_WORKER") or (kit / "vm.lock").exists():
        with locked_vm():
            yield
        return
    placement = runpy.run_path(str(ROOT / "tools/qemu-placement.py"))
    previous = os.sched_getaffinity(0)
    cpus, sockets = placement["lease_cores"](1, None, fixed=[max(previous)])
    if not cpus:
        raise ValueError("no local physical core lease")
    try:
        os.sched_setaffinity(0, cpus)
        yield
    finally:
        os.sched_setaffinity(0, previous)
        for sock in sockets:
            sock.close()
