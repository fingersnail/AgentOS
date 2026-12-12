"""Reserve disjoint sets of functional CPUs for the original checkers."""
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextlib import ExitStack
import fcntl
import os
from pathlib import Path
from tempfile import gettempdir


def cores():
    available = os.sched_getaffinity(0)
    functional = available.intersection({8, 9, *range(18, 24)})
    return sorted(functional or available)[:8]


def checked_map(check, entries, *, task_name=None):
    cpus = cores()
    requested = int(os.environ.get("AGENT_OS_CHECKERS", len(cpus)))
    if not 1 <= requested <= len(cpus):
        raise ValueError(f"AGENT_OS_CHECKERS must be in 1..{len(cpus)}")
    root = Path(gettempdir()) / f"agent-os-original-checkers-{os.getuid()}"
    root.mkdir(mode=0o700, exist_ok=True)

    def run(entry, assigned):
        with ExitStack() as guards:
            for cpu in assigned:
                guard = guards.enter_context((root / str(cpu)).open("a"))
                fcntl.flock(guard, fcntl.LOCK_EX)
            os.sched_setaffinity(0, assigned)
            return check(entry)

    free = set(cpus)
    pending = {}
    results = []

    def collect():
        done, _ = wait(pending, return_when=FIRST_COMPLETED)
        for future in done:
            index, assigned = pending.pop(future)
            results[index] = future.result()
            free.update(assigned)

    with ThreadPoolExecutor(max_workers=requested) as pool:
        for entry in entries:
            name = task_name(entry) if task_name else None
            # This original checker uses os.cpu_count() to enable a two-process
            # speed test. Its children inherit the affinity of this worker.
            width = min(2, os.cpu_count() or 1) if name == "parallelize-compute-squares" else 1
            if width > len(cpus):
                raise ValueError(f"{name} requires {width} checker CPUs, available {cpus}")
            while len(pending) == requested or len(free) < width:
                collect()
            assigned = tuple(sorted(free)[:width])
            free.difference_update(assigned)
            pending[pool.submit(run, entry, assigned)] = (len(results), assigned)
            results.append(None)
        while pending:
            collect()
    return results
