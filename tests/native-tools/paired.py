#!/usr/bin/env python3
"""Run the immutable original and opt-in native guest at matched resource points."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import traceback

from cases import require
from evidence import CheckerRejected, CheckerUnavailable, digest, failure_route, read, review_pair, CATEGORIES
from receipts import CommandUnavailable
from isolation import ROOT, locked_vm, private_output
from registration import fingerprint, plans
sys.path.insert(0, str(ROOT / "tests"))
from joint.cpu_groups import E1_CPU_GROUPS, TERMINAL_GROUPS
from joint.timing_locks import reserve_group


def checker_pins(args):
    image = getattr(args, "checker_image", None)
    expected = getattr(args, "checker_image_sha256", None)
    if image is None and expected is None:
        return {}
    require(image and expected, "supply both checker image and digest")
    from campaigns.rebuttal.quality_check import image_identity
    require(image_identity(image) == expected, "checker image changed")
    return dict(checker_image_sha256=expected)


def materialize(registration, line, scratch):
    from inventory import bundles, canonical
    for number, row, root, pack, _, steps, _ in bundles(registration):
        if number != line:
            continue
        if row["mode"] == "A":
            return root, row
        # A B manifest is reconstructed from a digest-verified parent. Never edit A.
        out = scratch / "reconstructed"
        (out / "blobs").mkdir(parents=True)
        (out / "bundle.json").write_bytes(canonical(dict(pack, native_steps=steps)))
        require(digest(out / "bundle.json") == row["bundle_sha256"], "wrong B bundle")
        for path in (root / "blobs").iterdir():
            require(path.is_file() and not path.is_symlink(), "unexpected blob entry")
            # Copy bytes only. Even accidental changes to the scratch copy cannot affect A.
            with path.open("rb") as source, (out / "blobs" / path.name).open("xb") as destination:
                while data := source.read(1 << 20):
                    destination.write(data)
        return out, row
    raise ValueError("unknown CSV line")


@contextmanager
def allocation(group):
    previous = os.sched_getaffinity(0)
    with locked_vm(), reserve_group(group):
        try:
            cpus = TERMINAL_GROUPS[group]
            os.sched_setaffinity(0, cpus)
            require(sorted(os.sched_getaffinity(0)) == cpus, "CPU allocation unavailable")
            yield
        finally:
            os.sched_setaffinity(0, previous)


def invoke(args, settings, phase, arm, directory, bundle):
    native = arm == "native"
    image = getattr(args, "checker_image", None)
    if phase == "grade" and image:
        # Select the checker before collection. Do not retry a host grade in
        # the VM. Both captures are closed and the timing leases are released.
        argv = [sys.executable, "-B", str(ROOT / "tests/campaigns/rebuttal/checker_vm.py"),
                "--image", str(image), "--image-sha256", settings["checker_image_sha256"],
                "--arm", str(directory), "--capture-dir", str(directory),
                "--kernel-sha", settings[arm], "--bundle-sha", settings["bundle_sha256"],
                "--bundle", str(bundle), "--cache", str(args.cache), "--width", str(settings["width"])]
        if args.checker_volume:
            argv.extend(["--volume", str(args.checker_volume)])
    else:
        argv = [sys.executable, "-B", str(Path(__file__).with_name("gateway.py").resolve()),
                "--bundle", str(bundle), "--sha256", settings["bundle_sha256"],
                "--kernel", str(args.native if native else args.original), "--out", str(directory),
                "--width", str(settings["width"]), "--delay", settings["delay"], "--match-host-cpus",
                "--guest-memory-mib", str(settings["memory_mib"]), "--cache", str(args.cache),
                "--mechanism-counts", "--serial-tool-audit", "--full-tool-results",
                "--separate-shell-deadlines", "--no-recover-observer", "--" + phase + "-only"]
        if native:
            argv.append("--native-tools")
            if phase == "collect":
                argv.append("--native-isolation")
        # checked_task verifies the pinned volume even during collection. The native
        # guest receives neither the path nor its contents. Grading is a separate process.
        if args.checker_volume:
            argv.extend(["--tool-volume", str(args.checker_volume)])
    env = {k: v for k, v in os.environ.items() if k in {
        "HOME", "PATH", "LANG", "TMPDIR", "TEMP", "TMP", "XDG_CACHE_HOME",
        "AGENT_OS_TOOLCHAIN_DIR", "AGENT_OS_VM_RESERVED", "AGENT_OS_REMOTE_WORKER",
        "AGENT_OS_TIMING_LOCK_DIR", "AGENT_OS_REPLAY_EVIDENCE", "LD_LIBRARY_PATH", "QEMU_MODULE_DIR"}}
    env.update(NT_PLAN_SHA256=settings["plans"][arm], AGENT_OS_DISK_DIR=env["TMPDIR"], PYTHONDONTWRITEBYTECODE="1",
               AGENT_OS_D77_SCRIPT_SHA256=settings["script_sha256"],
               AGENT_OS_QEMU_CHECK_CPUS=",".join(map(str, settings["cpus"])))
    # Source installations may ship the offline Linux pack separately.
    if not native and phase == "collect" and os.environ.get("AGENT_OS_LINUX_TOOLS"):
        env["AGENT_OS_LINUX_TOOLS"] = os.environ["AGENT_OS_LINUX_TOOLS"]
    if args.registration:
        env["AGENT_OS_REPLAY_EVIDENCE"] = str(args.registration / "replay-evidence")
    with directory.with_suffix("." + phase + ".log").open("xb") as log:
        rc = subprocess.run(argv, cwd=ROOT, stdout=log, stderr=log, env=env).returncode
    return rc


def point(args, root, settings, bundle, script, index):
    root.mkdir()
    names = ["original", "native"]
    if index % 2:
        names.reverse()
    replay = getattr(args, "replay_only", False)
    if replay:
        settings["replay_only"] = True
    settings["order"] = names
    (root / "settings.json").write_text(json.dumps(settings))
    with (root/"stages.jsonl").open("x") as log:
        def stage(phase, arm):
            record = dict(phase=phase, arm=arm)
            print(json.dumps(dict(record, stage="start")), file=log, flush=True)
            rc = invoke(args, settings, phase, arm, root / arm, bundle)
            print(json.dumps(dict(record, stage="end", rc=rc)), file=log, flush=True)
            # A rejected submission may still have a complete original first grade.
            if phase == "collect" and not replay:
                require(rc == 0, f"{arm} collection exited {rc}")
            return rc
        with allocation(settings["group"]):
            collection = {arm: stage("collect", arm) for arm in names}
        if replay:
            return dict(width=settings["width"], delay=settings["delay"], collection=collection)
        for arm in names:
            stage("grade", arm)
    pair = review_pair(root, settings, script)
    return dict(width=settings["width"], delay=settings["delay"], seed=settings["seed"],
                group=settings["group"], memory_mib=settings["memory_mib"], **pair)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--registration", type=Path, required=True)
    p.add_argument("--line", type=int, required=True, help="private CSV line, header is 1")
    p.add_argument("--repeat", type=int, choices=(1, 2, 3), default=1)
    p.add_argument("--original", type=Path, required=True)
    p.add_argument("--native", type=Path, required=True)
    p.add_argument("--cache", type=Path, required=True, help="original pinned checker cache")
    p.add_argument("--checker-volume", "--tool-volume", type=Path)
    p.add_argument("--replay-only", action="store_true", help="collect both arms without grading or comparing")
    p.add_argument("--checker-image", type=Path)
    p.add_argument("--checker-image-sha256")
    p.add_argument("--width", action="append", type=int, choices=tuple(E1_CPU_GROUPS))
    p.add_argument("--delay", action="append", choices=["none", "uniform", "recorded"])
    p.add_argument("--memory-mib", type=int, default=4096)
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args()
    if args.replay_only and (args.checker_image or args.checker_image_sha256):
        p.error("replay-only does not accept a checker")
    for field in ("registration", "original", "native", "cache", "checker_volume", "checker_image"):
        if value := getattr(args, field):
            setattr(args, field, value.resolve(strict=True))
    pins = checker_pins(args)
    out = private_output(args.out)
    bundle, row = materialize(args.registration, args.line, out)
    pack = read(bundle / "bundle.json")
    script = read(bundle / "blobs" / pack["script"])
    targets = [(w, delay) for w in args.width or (1, 16, 128)
               for delay in args.delay or ("none", "uniform", "recorded")]
    require(len(set(targets)) == len(targets), "duplicate matrix point")
    report = dict(line=args.line, repeat=args.repeat, requested=len(targets), completed=[], failures=[], failure_routes={}, failure_kinds={},
                  lanes={k: 0 for k in CATEGORIES})
    if args.replay_only:
        report = dict(line=args.line, repeat=args.repeat, requested=len(targets), replay_only=True,
                      recorded=[], failures=[])
    base = dict(**pins, memory_mib=args.memory_mib, seed=17, repeat=args.repeat, bundle_sha256=row["bundle_sha256"],
                plans={arm: fingerprint(plan) for arm, plan in plans(pack, bundle / "blobs").items()},
                script_blob=pack["script"],
                script_sha256=row["script_sha256"], original=digest(args.original), native=digest(args.native))
    for i, (width, delay) in enumerate(targets):
        group = E1_CPU_GROUPS[width][-1]
        settings = dict(base, width=width, delay=delay, group=group, cpus=TERMINAL_GROUPS[group])
        name = f"w{width}-{delay}"
        try:
            result = point(args, out / name, settings, bundle, script, i+args.repeat-1)
            if args.replay_only:
                report["recorded"].append(result)
                print(name, "collector exits", result["collection"], flush=True)
                (out / "report.json").write_text(json.dumps(report, indent=2))
                continue
            report["completed"].append(result)
            for key, count in result["native"]["lanes"].items():
                report["lanes"][key] += count
            print(name, "both first checks passed", "byte differences", result["byte_different"],
                  "command output differences", result["command_output_different"], flush=True)
        except (OSError, ValueError, KeyError, RuntimeError, IndexError, TypeError) as error:
            # A missing artifact is an uncovered point. Retain all original captures.
            (out / (name + ".failure")).write_text(traceback.format_exc())
            report["failures"].append(name)
            if args.replay_only:
                (out / "report.json").write_text(json.dumps(report, indent=2))
                raise
            route = failure_route(out / name / "native")
            report["failure_routes"][name] = route
            report["failure_kinds"][name] = ("command-unavailable" if isinstance(error, CommandUnavailable)
                else "checker-unavailable" if isinstance(error, CheckerUnavailable)
                else "checker-rejected" if isinstance(error, CheckerRejected) else "incomplete-or-different")
            report["lanes"][route] += width
            print(name, "failed", type(error).__name__, flush=True)
        report["coverage"] = len(report["completed"]) / len(targets)
        report["tool_execution"] = ("observed" if report["coverage"] == 1 and not any(
            r["native"]["unverified_dispatch_lanes"] for r in report["completed"]) else "unverified")
        (out / "report.json").write_text(json.dumps(report, indent=2))
    return int(bool(report["failures"]))


if __name__ == "__main__":
    raise SystemExit(main())
