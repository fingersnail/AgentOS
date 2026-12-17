"""Instrument q1.bundle_gateway in this child process only. Never supply tool output."""
import json
import os
from pathlib import Path
import sys

from cases import require
from evidence import read
from isolation import ROOT
from registration import fingerprint
sys.path.insert(0, str(ROOT / "tests"))
from q1 import bundle_gateway, workloads


def main():
    account = workloads.qemu_account
    original_batch = bundle_gateway.guest_batch
    native = "--native-tools" in sys.argv
    destination = Path(sys.argv[sys.argv.index("--out")+1])
    expected = os.environ.pop("NT_PLAN_SHA256")

    def guarded_account(directory, account_dir, env):
        env, stats = account(directory, account_dir, env)
        env.update(NT_GUARD=json.dumps(dict(
                       native=native, cpus=sorted(os.sched_getaffinity(0)),
                       memory_mib=int(sys.argv[sys.argv.index("--guest-memory-mib")+1]),
                       receipt=str(destination / "launch.json"), emulator=env["Q1_EMULATOR"])),
                   Q1_EMULATOR=str(Path(__file__).with_name("guard.py").resolve()))
        return env, stats

    def batch(*args, **kwargs):
        actual, = read(destination / "logical-plans.json").values()
        require(fingerprint(actual) == expected,
                "unregistered plan or budget")
        if native:
            require(not kwargs["boot_files"] and not kwargs["env"].get("AGENT_OS_TOOL_VOLUME"),
                    "toolbox or volume requested")
            require(kwargs["env"].get("Q1_NATIVE_LAUNCH"), "native isolation required")
        return original_batch(*args, **kwargs)

    # The native gateway already invokes guard.check at the final exec boundary.
    if not native:
        workloads.qemu_account = guarded_account
    bundle_gateway.guest_batch = batch
    return bundle_gateway.main()


if __name__ == "__main__":
    raise SystemExit(main())
