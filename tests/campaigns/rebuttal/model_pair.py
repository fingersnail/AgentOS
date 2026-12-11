"""Capture one model-I/O arm and grade the delivered workspaces after timing."""
import argparse
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from benchmarks.artifacts import digest_file
from checker_vm import run as grade_vm
from slots import grade_lease

DEFAULT_CELL_TIMEOUT = 7200


def positive_seconds(value):
    seconds = int(value)
    if seconds <= 0:
        raise argparse.ArgumentTypeError("timeout must be positive")
    return seconds


def run(command, image, phase="all", checker_timeout=None):
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--out", required=True, type=Path)
    argv = [str(arg) for arg in command]
    location, _ = parser.parse_known_args(argv)
    data = location.out
    rc = 0 if phase == "grade" else subprocess.call([*command, "--collect-only"])
    if not (data / "capture.json").is_file():
        return rc or 1
    if phase == "capture":
        return rc
    if image:
        for name in ("bundle", "cache", "kernel"):
            parser.add_argument("--" + name, type=Path, required=True)
        parser.add_argument("--sha256", required=True)
        parser.add_argument("--width", type=int, required=True)
        parser.add_argument("--tool-volume", type=Path)
        parser.add_argument("--timeout", type=positive_seconds)
        replay, _ = parser.parse_known_args(argv)
        if checker_timeout is None:
            checker_timeout = replay.timeout if replay.timeout is not None else DEFAULT_CELL_TIMEOUT
        args = SimpleNamespace(image=image, arm=data.parent, cache=replay.cache,
            bundle=replay.bundle, bundle_sha=replay.sha256, kernel_sha=digest_file(replay.kernel),
            width=replay.width, timeout=checker_timeout, volume=replay.tool_volume)
        checked = grade_vm(args)
    else:
        with grade_lease():
            checked = subprocess.call([*command, "--grade-only"])
    return rc or checked


def comparison(group, arms, kernel_sha, cpus, task=None):
    from q1.clock_fields import compare_gateway_deliveries
    from repro import diagnostics, read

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
    from repro import diagnostics, read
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


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--phase", choices=("all", "capture", "grade"), default="all")
    parser.add_argument("--checker-timeout", type=positive_seconds,
                        help=f"checker VM limit in seconds (default: explicit replay --timeout, otherwise {DEFAULT_CELL_TIMEOUT})")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("a replay command is required")
    return run(command, args.image, args.phase, args.checker_timeout)


if __name__ == "__main__":
    sys.exit(main())
