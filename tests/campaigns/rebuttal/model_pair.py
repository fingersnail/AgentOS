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
            checked = subprocess.call([arg for arg in command if arg != "--native-isolation"] + ["--grade-only"])
    return rc or checked


def paired_timing(group, arms, cpus):
    from repro import load_issue, read
    issues = {}
    for side, _ in arms:
        folder = group / side
        load = read(folder / "load.json") if (folder / "load.json").is_file() else {}
        placement = read(folder / "placement.json") if (folder / "placement.json").is_file() else {}
        assigned = placement.get("assigned")
        # Earlier captures recorded the CPU assignment only in the placement receipt.
        load.setdefault("timing_cpus", assigned)
        if problem := load_issue([load] if assigned == list(cpus) else [], cpus):
            issues[side] = problem
    return issues


def comparison(group, arms, kernel_sha, cpus, task=None):
    from q1.clock_fields import compare_gateway_deliveries
    from repro import diagnostics

    observed = {}
    for side, cmd in arms:
        width = int(cmd[cmd.index("--width") + 1])
        folder = group / side
        diagnostic = diagnostics(folder, width)
        if (diagnostic["valid"] != width or diagnostic["delivered"] != width
                or diagnostic["elf_sha256"] != kernel_sha or diagnostic["status"] != "complete"
                or diagnostic["model_io"] != int(side == "on") or not diagnostic["wall_ns"]
                or diagnostic["bundle_sha256"] != cmd[cmd.index("--sha256") + 1]
                or not diagnostic["script_sha256"]):
            return dict(reason=f"{side} lacks valid deliveries, original grades or replay measurements", off_over_on=None)
        observed[side] = diagnostic
    on, off = observed["on"], observed["off"]
    if any(on[key] != off[key] for key in ("bundle_sha256", "script_sha256")):
        return dict(reason="paired inputs or delivered hashes differ", off_over_on=None)
    try:
        clocks = compare_gateway_deliveries(group, task, on["script_sha256"], on["answers_sha256"], off["answers_sha256"])
    except (KeyError, TypeError, ValueError, OSError) as exc:
        return dict(reason=str(exc), off_over_on=None)
    pair = dict(reason=None, off_over_on=None, **({"clock_fields": clocks} if clocks else {}))
    if issues := paired_timing(group, arms, cpus):
        pair["timing_issues"] = issues
    else:
        pair["off_over_on"] = off["wall_ns"] / on["wall_ns"]
    return pair


def native_comparison(group, arms, kernel_sha, cpus):
    from experiments.terminal import compare_switch
    from repro import diagnostics
    elapsed = {}
    for side, cmd in arms:
        folder = group/side
        width = int(cmd[cmd.index("--width")+1])
        expected_bundle = cmd[cmd.index("--sha256")+1]
        result = diagnostics(folder, width)
        if (result["status"] != "complete" or result["valid"] != width or result["delivered"] != width
                or not result["wall_ns"] or result["elf_sha256"] != kernel_sha
                or result["bundle_sha256"] != expected_bundle):
            raise ValueError(f"{side}: native comparison lacks valid deliveries, original grades or replay measurements")
        elapsed[side] = result["wall_ns"]
    delivery = compare_switch(group, ("B","A"))
    if issues := paired_timing(group, arms, cpus):
        return dict(a_over_b=None, delivery=delivery, timing_issues=issues)
    return dict(a_over_b=elapsed["A"]/elapsed["B"], delivery=delivery)


def replay_pair_result(group, key, arms, kernel_sha, cpus):
    try:
        if key.startswith("native-"):
            result = native_comparison(group, arms, kernel_sha, cpus)
        else:
            task = key.removeprefix("model-io-").rsplit("-", 2)[0]
            result = comparison(group, arms, kernel_sha, cpus, task)
    except (KeyError, ValueError, OSError) as exc:
        return "failed", dict(reason=str(exc))
    if result.get("reason"):
        return "failed", result
    return ("timing-ineligible" if result.get("timing_issues") else "complete"), result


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
