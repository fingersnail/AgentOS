"""Run a native-tools guest against generated, non-workload Python commands."""
from pathlib import Path
import os
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tests/native-tools"))
from isolation import locked_vm, private_output


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: worker.py KERNEL PRIVATE_OUTPUT")
    kernel = Path(sys.argv[1]).resolve(strict=True)
    out = private_output(Path(sys.argv[2]))
    with locked_vm():
        env = {k: v for k, v in os.environ.items() if k in {
            "PATH", "HOME", "TMPDIR", "TMP", "TEMP", "XDG_CACHE_HOME", "AGENT_OS_TOOLCHAIN_DIR",
            "AGENT_OS_VM_RESERVED", "AGENT_OS_QEMU_CHECK_CPUS", "QEMU_MODULE_DIR", "LD_LIBRARY_PATH",
            "AGENT_OS_REMOTE_WORKER"}}
        env["AGENT_OS_DISK_DIR"] = str(out)
        subprocess.run(["node", Path(__file__).with_suffix(".mjs"), kernel],
                       check=True, cwd=ROOT, env=env)
