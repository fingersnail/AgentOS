"""Run original checkers on the functional CPUs, with one checker per CPU."""
from itertools import islice
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
import fcntl
import os
from pathlib import Path
from tempfile import gettempdir
from threading import local


def cores():
    available = os.sched_getaffinity(0)
    functional = available.intersection({8, 9, *range(18, 24)})
    return sorted(functional or available)[:8]


def checked_map(check, entries):
    cpus = cores()
    requested = int(os.environ.get("AGENT_OS_CHECKERS", len(cpus)))
    if not 1 <= requested <= len(cpus):
        raise ValueError(f"AGENT_OS_CHECKERS must be in 1..{len(cpus)}")
    lanes = iter(cpus[:requested])
    state = local()
    root = Path(gettempdir()) / f"agent-os-original-checkers-{os.getuid()}"
    root.mkdir(mode=0o700, exist_ok=True)

    def bind():
        state.cpu = next(lanes)
        os.sched_setaffinity(0, {state.cpu})

    def run(entry):
        with (root / str(state.cpu)).open("a") as guard:
            fcntl.flock(guard, fcntl.LOCK_EX)
            return check(entry)

    with ThreadPoolExecutor(max_workers=requested, initializer=bind) as pool:
        entries = iter(entries)
        pending = {}
        results = []
        while True:
            for entry in islice(entries, requested - len(pending)):
                pending[pool.submit(run, entry)] = len(results)
                results.append(None)
            if not pending:
                return results
            # Refill a free checker even when an earlier submission is still running.
            done, _ = wait(pending, return_when=FIRST_COMPLETED)
            for future in done:
                results[pending.pop(future)] = future.result()
