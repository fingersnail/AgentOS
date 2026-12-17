#!/usr/bin/env python3
"""Run only the generated native worker scenarios with an exclusive VM lease."""
import argparse
import os
from pathlib import Path
import subprocess

from isolation import ROOT, locked_vm, private_output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    out = private_output(args.out)
    kernel = args.kernel.resolve(strict=True)
    with locked_vm(), (out / "worker.log").open("xb") as log:
        env = {k: v for k, v in os.environ.items() if k in {
            "PATH", "HOME", "TMPDIR", "TMP", "TEMP", "XDG_CACHE_HOME", "AGENT_OS_TOOLCHAIN_DIR",
            "AGENT_OS_VM_RESERVED", "AGENT_OS_QEMU_CHECK_CPUS", "QEMU_MODULE_DIR", "LD_LIBRARY_PATH",
            "AGENT_OS_REMOTE_WORKER"}}
        env["AGENT_OS_DISK_DIR"] = str(out)
        return subprocess.run(["node", "tests/native-tools/worker.mjs", "--kernel", str(kernel)],
                              cwd=ROOT, env=env, stdout=log, stderr=log).returncode


if __name__ == "__main__":
    raise SystemExit(main())
