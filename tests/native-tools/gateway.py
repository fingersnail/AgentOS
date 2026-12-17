"""Instrument q1.bundle_gateway in this child process only. Never supply tool output."""
import json
import os
from pathlib import Path
import sys

from cases import require
from evidence import read, validate_plan
from isolation import ROOT
sys.path.insert(0, str(ROOT / "tests"))
from q1 import bundle_gateway, workloads
from q1.task_protocol import declaration


def main():
    account = workloads.qemu_account
    original_batch = bundle_gateway.guest_batch
    native = "--native-tools" in sys.argv
    bundle = Path(sys.argv[sys.argv.index("--bundle")+1])
    destination = Path(sys.argv[sys.argv.index("--out")+1])
    pack = read(bundle / "bundle.json")
    script = read(bundle / "blobs" / pack["script"])

    def guarded_account(directory, account_dir, env):
        env, stats = account(directory, account_dir, env)
        env.update(Q1_TOOL_AUDIT="1",
                   NT_GUARD=json.dumps(dict(
                       native=native, cpus=sorted(os.sched_getaffinity(0)),
                       memory_mib=int(sys.argv[sys.argv.index("--guest-memory-mib")+1]),
                       receipt=str(destination / "launch.json"), emulator=env["Q1_EMULATOR"])),
                   Q1_EMULATOR=str(Path(__file__).with_name("guard.py").resolve()))
        return env, stats

    def batch(*args, **kwargs):
        if native:
            require(not kwargs["boot_files"] and not kwargs["env"].get("AGENT_OS_TOOL_VOLUME"),
                    "toolbox or volume requested")
            plan, = read(destination / "logical-plans.json").values()
            validate_plan(plan, script, pack, declaration(pack["task"])["workdir"], args[0][0].delivery_paths)
        return original_batch(*args, **kwargs)

    workloads.qemu_account = guarded_account
    bundle_gateway.guest_batch = batch
    return bundle_gateway.main()


if __name__ == "__main__":
    raise SystemExit(main())
