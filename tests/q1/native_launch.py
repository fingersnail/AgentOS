#!/usr/bin/env python3
"""Bind an isolated gateway launch to the selected kernel, after accounting wrappers."""
from collections import Counter, defaultdict
import hashlib
import re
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


def read_capture(root, *, native, elf=None):
    """Bind the sealed plan to the requested route before either grader runs."""
    capture = json.loads((root / "capture.json").read_bytes())
    ((task, plan),) = json.loads((root / "logical-plans.json").read_bytes()).items()
    if (plan.get("execution") != ("native-tools" if native else None)
            or capture.get("execution") != plan.get("execution")):
        raise ValueError("gateway execution mode differs from captured plan")
    if native:
        path = root / "native-launch.json"
        if not capture.get("launch_sha256"):
            raise ValueError("missing native launch evidence")
        raw = path.read_bytes()
        if capture["launch_sha256"] != hashlib.sha256(raw).hexdigest():
            raise ValueError("native launch evidence changed before grading")
        launch = json.loads(raw)
        if (launch.get("native") is not True or not capture.get("elf_sha256")
                or launch.get("elf_sha256") != capture["elf_sha256"]
                or (elf is not None and elf != capture["elf_sha256"])
                or capture.get("native_evidence_error") or capture.get("script_sha256") != plan["sha256"]):
            raise ValueError("wrong native execution receipt")
    return task, plan, capture


def verify_events(plan, rows, physical=()):
    expected = [name for turn in plan["guest"] for name, _ in turn]
    allowed = {"native_run", "work.compute", "work.run_file", "work.declare_delivery", "file_write"}
    if plan.get("execution") != "native-tools" or not expected or not set(expected) <= allowed:
        raise ValueError("unknown or non-native tool in capture plan")
    # Continuations read a previously started native job. registered_work
    # verifies the page chain, offsets, terminal status and exact response count.
    waits = defaultdict(Counter)
    for call in physical:
        page = call["shell_control"]
        turn, index = page["round"], page["index"]
        activity = page["activity"]
        if (page["kind"] != "shell_output" or not re.fullmatch(r"native-job_[a-f0-9]{32}", activity)
                or page["output"] != activity.replace("native-job_", "native-output_")
                or f"{turn}/{index}" not in plan.get("terminal_observations", [])
                or plan["guest"][turn][index][0] != "native_run"):
            raise ValueError("poll does not belong to a native job")
        waits[call["message"]][turn] += 1
    for row in rows:
        counts = waits.pop(row.get("message"), {})
        sequence = expected
        if counts:
            sequence = []
            for i, turn in enumerate(plan["guest"]):
                sequence.extend(name for name, _ in turn)
                sequence.extend(["shell_output"] * counts.get(i, 0))
        audit = (row.get("mechanisms") or {}).get("tool_audit") or {}
        events = [event for group in audit.get("inputs", []) for event in group if event["kind"] != "request"]
        # A tool may legitimately return a negative result. Preserve its original
        # outcome separately from evidence that the requested operation ran.
        if (audit.get("serial_complete") is not True or len(audit.get("inputs", [])) != 1
                or [(e["kind"], e.get("tool")) for e in events] !=
                [(kind, name) for name in sequence for kind in ("tool-call", "tool")]):
            raise ValueError(f"missing or substituted native tool events for lane {row['id']}")
    if waits:
        raise ValueError("native polling event belongs to an unknown lane")


def validate(argv, spec):
    guard = Path(__file__).resolve().parents[1] / "native-tools/guard.py"
    record = runpy.run_path(str(guard))["check"](argv, True, spec["cpus"], spec["memory_mib"])
    if argv.count("-kernel") != 1 or digest(argv[argv.index("-kernel") + 1]) != spec["multiboot_sha256"]:
        raise ValueError("emulator did not receive the selected kernel")
    return dict(record, argv=argv, guard_sha256=digest(guard), elf_sha256=spec["elf_sha256"],
                multiboot_sha256=spec["multiboot_sha256"])


if __name__ == "__main__":
    stages = os.environ.get("AGENT_OS_BOOT_STAGES")
    if stages:
        sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
        from boot_stages import mark
        mark("wrapper")
    data = json.loads(os.environ.pop("Q1_NATIVE_LAUNCH"))
    emulator = os.environ.pop("Q1_NATIVE_EMULATOR")
    try:
        result = validate(sys.argv[1:], data)
    except Exception as error:
        with Path(data["receipt"]).with_suffix(".rejected.json").open("x") as stream:
            json.dump(dict(error=str(error), argv=sys.argv[1:], affinity=sorted(os.sched_getaffinity(0))), stream)
        raise
    if stages:
        mark("validated")
    with open(data["receipt"], "x") as stream:
        json.dump(result, stream)
    if stages:
        mark("wrapper-handoff")
    os.execv(emulator, [emulator, *sys.argv[1:]])
