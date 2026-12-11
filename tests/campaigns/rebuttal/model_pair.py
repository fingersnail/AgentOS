"""Capture one model-I/O arm and grade the delivered workspaces after timing."""
import argparse
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

from checker_vm import run as grade_vm
from repro import diagnostics, digest_file, read
from q1.clock_fields import compare_gateway_deliveries
from slots import grade_lease


def run(command, image, phase="all"):
    def option(flag):
        return command[command.index(flag) + 1]

    data = Path(option("--out"))
    rc = 0 if phase == "grade" else subprocess.call([*command, "--collect-only"])
    if not (data / "capture.json").is_file():
        return rc or 1
    if phase == "capture":
        return rc
    if image:
        args = SimpleNamespace(image=image, arm=data.parent, cache=Path(option("--cache")),
            bundle=Path(option("--bundle")), bundle_sha=option("--sha256"),
            kernel_sha=digest_file(Path(option("--kernel"))), width=int(option("--width")),
            timeout=int(option("--timeout")),
            volume=Path(option("--tool-volume")) if "--tool-volume" in command else None)
        checked = grade_vm(args)
    else:
        with grade_lease():
            checked = subprocess.call([*command, "--grade-only"])
    return rc or checked


def comparison(group, arms, kernel_sha, cpus, task=None):
    observed = {}
    for side, cmd in arms:
        width = int(cmd[cmd.index("--width") + 1])
        folder = group / side
        diagnostic = diagnostics(folder, width)
        load = read(folder / "load.json") if (folder / "load.json").is_file() else {}
        placement = read(folder / "placement.json") if (folder / "placement.json").is_file() else {}
        if (diagnostic["valid"] != width or diagnostic["delivered"] != width
                or diagnostic["elf_sha256"] != kernel_sha or diagnostic["status"] != "complete"
                or diagnostic["model_io"] != int(side == "on") or not diagnostic["wall_ns"]
                or diagnostic["bundle_sha256"] != cmd[cmd.index("--sha256") + 1]
                or not diagnostic["script_sha256"] or placement.get("assigned") != list(cpus)
                or load.get("external_busy_fraction") is None or load.get("causes") != []):
            return dict(reason=f"{side} delivery, checker, timing, placement or load ineligible", off_over_on=None)
        observed[side] = diagnostic
    on, off = observed["on"], observed["off"]
    if any(on[key] != off[key] for key in ("bundle_sha256", "script_sha256")):
        return dict(reason="paired inputs or delivered hashes differ", off_over_on=None)
    try:
        clocks = compare_gateway_deliveries(group, task, on["script_sha256"], on["answers_sha256"], off["answers_sha256"])
    except (KeyError, TypeError, ValueError, OSError) as exc:
        return dict(reason=str(exc), off_over_on=None)
    return dict(reason=None, off_over_on=off["wall_ns"] / on["wall_ns"], **({"clock_fields": clocks} if clocks else {}))


def native_comparison(group, arms, kernel_sha, cpus):
    from experiments.terminal import compare_switch
    elapsed = {}
    for side, cmd in arms:
        folder = group/side
        width = int(cmd[cmd.index("--width")+1])
        expected_bundle = cmd[cmd.index("--sha256")+1]
        result = diagnostics(folder, width)
        load = read(folder/"load.json")
        if (result["status"] != "complete" or result["valid"] != width or result["delivered"] != width
                or not result["wall_ns"] or result["elf_sha256"] != kernel_sha
                or result["bundle_sha256"] != expected_bundle or read(folder/"placement.json").get("assigned") != list(cpus)
                or load.get("external_busy_fraction") is None or load.get("causes") != []):
            raise ValueError(f"{side}: native comparison lacks complete deliveries, original grades or a clean timed window")
        elapsed[side] = result["wall_ns"]
    delivery = compare_switch(group, ("B","A"))
    return dict(a_over_b=elapsed["A"]/elapsed["B"], delivery=delivery)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--phase", choices=("all", "capture", "grade"), default="all")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    sys.exit(run(args.command[1:], args.image, args.phase))
