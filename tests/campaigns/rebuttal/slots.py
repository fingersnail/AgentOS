"""Reserve one physical timing slot for both sides of a gpusrv62 comparison."""
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import socket
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools"))
from vm_lease import flock_mode, reservation

SLOT_DIR = Path("/tmp")


def timing_cpus(slot):
    if slot == "physical":
        return range(0, 16, 2)
    if str(slot) not in ("0", "1"):
        raise ValueError("unknown gpusrv62 slot")
    start = int(slot) * 8
    return range(start, start + 8)


def slot_paths(slot):
    if socket.gethostname().split(".")[0] != "gpusrv62":
        raise ValueError("timing slots require gpusrv62")
    timing_cpus(slot)
    numbers = ("0", "1") if slot == "physical" else (slot,)
    return [SLOT_DIR / f"agent-os-rebuttal-slot-{number}.lock" for number in numbers]


@contextmanager
def pinned(cpus):
    old = os.sched_getaffinity(0)
    os.sched_setaffinity(0, cpus)
    try:
        yield
    finally:
        os.sched_setaffinity(0, old)


# The check guest has two vCPUs and 8 GiB. The two P-core slots each admit a
# 32 GiB measured guest. Leave a further 8 GiB for the emulator and host.
GRADE_CPUS = (16, 17)
HELPERS = range(18, 32)
GRADE_MIB = 8192
MIN_AVAILABLE_MIB = 2 * 32768 + GRADE_MIB + 8192
GRADE_LOCK = Path("/tmp/agent-os-rebuttal-grade.lock")


def kit():
    return Path(os.environ.get("AGENT_OS_TOOLCHAIN_DIR", f"/data/agent-os-toolchain-{os.getuid()}"))


def cpu_list(value):
    result = set()
    for field in value.strip().split(","):
        first, _, last = field.partition("-")
        result.update(range(int(first), int(last or first) + 1))
    return result


def grade_cpus(topology=Path("/sys/devices/system/cpu")):
    def siblings(cpu):
        return cpu_list((topology / f"cpu{cpu}/topology/thread_siblings_list").read_text())
    timing = set()
    for number in ("0", "1"):
        group = set(timing_cpus(number))
        if any(not siblings(cpu) <= group for cpu in group):
            raise ValueError("each timing slot must own complete cores")
        timing.update(group)
    grade = set(GRADE_CPUS)
    if grade & timing or any(not siblings(cpu) <= grade for cpu in grade):
        raise ValueError("grading CPUs must own complete cores outside both timing slots")
    return grade


def available_mib():
    values = dict(line.split(":", 1) for line in Path("/proc/meminfo").read_text().splitlines())
    available = int(values["MemAvailable"].split()[0]) * 1024
    for line in Path("/proc/self/cgroup").read_text().splitlines():
        if line.startswith("0::"):
            base = Path("/sys/fs/cgroup")
            parts = Path(line[3:]).parts
            path = base if ".." in parts else base / line[3:].lstrip("/")
            while path.is_relative_to(base):
                limit = path / "memory.max"
                if limit.is_file() and (maximum := limit.read_text().strip()) != "max":
                    available = min(available, int(maximum) - int((path/"memory.current").read_text()))
                path = path.parent
    return available // (1024 * 1024)


def timing_leases(boundary=None, pid=None):
    """Yield locks held across the process tree with their kernel-reported mode."""
    pid = os.getpid() if pid is None else pid
    while pid > 1 and pid != boundary:
        proc = Path("/proc") / str(pid)
        try:
            for fd in (proc / "fd").iterdir():
                try:
                    path = fd.readlink()
                    if path.name == "vm.lock" or path.match("agent-os-rebuttal-slot-*.lock"):
                        mode = flock_mode(proc / "fdinfo" / fd.name)
                        if mode:
                            yield pid, int(fd.name), str(path), mode
                except (FileNotFoundError, PermissionError):
                    continue
            pid = int((proc / "stat").read_text().rsplit(") ", 1)[1].split()[1])
        except (FileNotFoundError, PermissionError):
            break


def timing_owners(boundary=None, pid=None):
    return [(owner, fd, name) for owner, fd, name, _ in timing_leases(boundary, pid)]


def require_independent(boundary=None):
    owners = timing_owners(boundary)
    if owners:
        raise RuntimeError(f"start the phase controller outside the timing/VM lock owner (pid, fd, path): {owners}")


def capture_fds(env):
    if env.get("REBUTTAL_CAPTURE_OWNER") != str(os.getpid()):
        return ()
    return tuple(fd for pid, fd, _ in timing_owners() if pid == os.getpid())


def grade_fds(env):
    if "REBUTTAL_GRADE_FD" not in env:
        return ()
    fd = int(env["REBUTTAL_GRADE_FD"])
    if (not os.path.samestat(os.fstat(fd), GRADE_LOCK.stat()) or
            flock_mode(Path(f"/proc/self/fdinfo/{fd}")) != "WRITE"):
        raise RuntimeError("missing inherited independent grading lease")
    return (fd,)


@contextmanager
def capture_lease(slot):
    """Keep both arms on their registered slot; exclude VM queueing from the clocks."""
    if grade_fds(os.environ):
        raise RuntimeError("a grading worker cannot start a measured capture")
    require_independent()
    cpus = timing_cpus(slot)
    with reservation(slot_paths(slot), shared=[kit() / "vm/vm.lock"]):
        grade_cpus()
        free = available_mib()
        if free < MIN_AVAILABLE_MIB:
            raise RuntimeError(f"capture needs {MIN_AVAILABLE_MIB} MiB available, observed {free} MiB")
        yield dict(AGENT_OS_VM_RESERVED="1", AGENT_OS_TOOLCHAIN_DIR=str(kit()),
                   AGENT_OS_QEMU_CHECK_CPUS=",".join(map(str, cpus)),
                   AGENT_OS_VM_LEASE_MODE="shared", REBUTTAL_CAPTURE_OWNER=str(os.getpid()))


def owns_capture(slot):
    owner = os.environ.get("REBUTTAL_CAPTURE_OWNER")
    if owner is None:
        return False
    held = {Path(name): mode for pid, _, name, mode in timing_leases() if pid == int(owner)}
    if (held.get(kit() / "vm/vm.lock") not in ("READ", "WRITE")
            or any(held.get(path) != "WRITE" for path in slot_paths(slot))):
        raise RuntimeError("outer capture owner has no matching slot and VM lease")
    return True


@contextmanager
def grade_lease(boundary=None):
    if socket.gethostname().split(".")[0] != "gpusrv62":
        raise ValueError("offline grading requires gpusrv62")
    if boundary is None and os.environ.get("REBUTTAL_COORDINATOR_PID"):
        boundary = int(os.environ["REBUTTAL_COORDINATOR_PID"])
    require_independent(boundary)
    cpus = grade_cpus()
    requested = time.monotonic_ns()
    inherited = grade_fds(os.environ)
    with (os.fdopen(os.dup(inherited[0]), "a") if inherited else GRADE_LOCK.open("a")) as lease:
        if not inherited:
            fcntl.flock(lease, fcntl.LOCK_EX)
        free = available_mib()
        if free < MIN_AVAILABLE_MIB:
            raise RuntimeError(f"grading needs {MIN_AVAILABLE_MIB} MiB available, observed {free} MiB; retry the sealed capture")
        with pinned(cpus):
            yield lease, dict(pid=os.getpid(), cpus=sorted(os.sched_getaffinity(0)), lock=str(GRADE_LOCK),
                              requested_ns=requested, acquired_ns=time.monotonic_ns(), available_mib=free,
                              vm_mib=GRADE_MIB)
