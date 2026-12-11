"""Bound a Linux measurement segment and preserve interrupted pairs for audit."""
import ctypes
import multiprocessing
import os
from pathlib import Path
import signal
import time


def preserve(root, paths):
    existing = [p for p in paths if p.exists()]
    if existing:
        archive = root / "interrupted" / str(time.time_ns())
        archive.mkdir(parents=True)
        for path in existing:
            path.rename(archive / path.name)


def pair_paths(folder, tag, pair, order):
    return [folder / f"{tag}-{pair + 1:02d}-{pos}-{side}" for pos, side in enumerate(order, 1)]


def bounded(worker, args, seconds):
    # The bench CLI is a dedicated process. Adopt orphaned descendants, including
    # QEMU drivers that start their own sessions, when an interrupted worker exits.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), "cannot supervise measurement descendants")
    children = Path("/proc/thread-self/children")
    if children.read_text().split():
        raise RuntimeError("segment supervisor needs its own process")
    proc = multiprocessing.get_context("fork").Process(target=worker, args=args)
    proc.start()

    def stop(signum, frame):
        raise KeyboardInterrupt

    previous = signal.signal(signal.SIGTERM, stop)
    try:
        proc.join(seconds)
        if proc.exitcode is None:
            return False
        if proc.exitcode:
            raise RuntimeError(f"measurement worker exited {proc.exitcode}")
        return True
    finally:
        if proc.is_alive():
            proc.kill()
        proc.join()
        while children.read_text().split():
            for pid in map(int, children.read_text().split()):
                try:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                except (ProcessLookupError, ChildProcessError):
                    pass
        signal.signal(signal.SIGTERM, previous)
