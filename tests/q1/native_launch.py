#!/usr/bin/env python3
"""Bind an isolated gateway launch to the selected kernel, after accounting wrappers."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory


def digest(path):
    with open(path, "rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def launch_spec(root, kernel, cpus, memory_mib):
    # run-qemu.sh converts the container for the Multiboot loader. Hash its
    # expected bytes independently before the emulator starts.
    with TemporaryDirectory() as tmp:
        converted = Path(tmp) / "expected.elf"
        subprocess.run(["objcopy", "--strip-all", "-O", "elf32-i386", kernel, converted], check=True)
        return json.dumps(dict(elf_sha256=digest(kernel), multiboot_sha256=digest(converted),
                               receipt=str(root / "native-launch.json"), cpus=cpus, memory_mib=memory_mib))


def verify_events(plan, rows):
    expected = [name for turn in plan["guest"] for name, _ in turn]
    allowed = {"native_run", "work.compute", "work.run_file", "work.declare_delivery", "file_write"}
    if plan.get("execution") != "native-tools" or not expected or not set(expected) <= allowed:
        raise ValueError("unknown or non-native tool in capture plan")
    for row in rows:
        audit = (row.get("mechanisms") or {}).get("tool_audit") or {}
        events = [event for group in audit.get("inputs", []) for event in group if event["kind"] != "request"]
        # A tool may legitimately return a negative result. Preserve its original
        # outcome separately from evidence that the requested operation ran.
        if (audit.get("serial_complete") is not True
                or [(e["kind"], e.get("tool")) for e in events] !=
                [(kind, name) for name in expected for kind in ("tool-call", "tool")]):
            raise ValueError(f"missing or substituted native tool events for lane {row['id']}")


def validate(argv, spec):
    guard = Path(__file__).resolve().parents[1] / "native-tools/guard.py"
    record = runpy.run_path(str(guard))["check"](argv, True, spec["cpus"], spec["memory_mib"])
    if argv.count("-kernel") != 1 or digest(argv[argv.index("-kernel") + 1]) != spec["multiboot_sha256"]:
        raise ValueError("emulator did not receive the selected kernel")
    return dict(record, argv=argv, guard_sha256=digest(guard), elf_sha256=spec["elf_sha256"],
                multiboot_sha256=spec["multiboot_sha256"])


if __name__ == "__main__":
    data = json.loads(os.environ.pop("Q1_NATIVE_LAUNCH"))
    emulator = os.environ.pop("Q1_NATIVE_EMULATOR")
    try:
        result = validate(sys.argv[1:], data)
    except Exception as error:
        with Path(data["receipt"]).with_suffix(".rejected.json").open("x") as stream:
            json.dump(dict(error=str(error), argv=sys.argv[1:], affinity=sorted(os.sched_getaffinity(0))), stream)
        raise
    with open(data["receipt"], "x") as stream:
        json.dump(result, stream)
    os.execv(emulator, [emulator, *sys.argv[1:]])
