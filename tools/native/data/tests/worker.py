"""Run the synthetic data scenario under a VM lease."""
from contextlib import contextmanager
from pathlib import Path
import os
import runpy
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tests/native-tools"))
from isolation import locked_vm, RESULTS


@contextmanager
def lease():
    if RESULTS.is_dir() or os.environ.get("AGENT_OS_REMOTE_WORKER") or os.environ.get("AGENT_OS_TOOLCHAIN_DIR"):
        with locked_vm():
            yield
        return
    placement = runpy.run_path(str(ROOT / "tools/qemu-placement.py"))
    old = os.sched_getaffinity(0)
    cpus, sockets = placement["lease_cores"](2, {}, ordered=True)
    if not cpus:
        raise RuntimeError("no two local physical cores available")
    try:
        os.sched_setaffinity(0, cpus)
        yield
    finally:
        os.sched_setaffinity(0, old)
        for sock in sockets:
            sock.close()


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        raise SystemExit("usage: worker.py AGENT_PROBE_KERNEL [case-index]")
    image = Path(sys.argv[1]).resolve(strict=True)
    with lease():
        subprocess.run(["node", Path(__file__).with_suffix(".mjs"), image, *sys.argv[2:]], cwd=ROOT, check=True)
