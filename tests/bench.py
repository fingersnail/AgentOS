#!/usr/bin/env python3
"""Run M5 experiments and publish the complete run and statistics together."""
import sys
sys.dont_write_bytecode = True

import argparse
import hashlib
import os
from copy import copy
from itertools import islice
from pathlib import Path
import shlex
import subprocess
import tempfile
import time

from benchmarks.core import InvalidObservation, Pending, ROOT, collect, compare, exclusions, export, metadata, require, summarize
from benchmarks.guest import build_probe, launcher_help, prepare_images, run_guest
from benchmarks.ablation import evidence
from benchmarks.suite import experiments
from benchmarks.subscription_order import CASE as ORDER_CASE, ARMS as ORDER_ARMS
from benchmarks.storage import MEDIA, location
from benchmarks.host_state import LIMITS, assess, limit_value, snapshot
from benchmarks.reporting import attach_baseline, baseline_path
from benchmarks.cpu_scaling import table as cpu_table


def positive(text):
    n = int(text)
    if n < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return n


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("experiments", nargs="*", metavar="EXPERIMENT")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--quick", action="store_true", help="first default numeric point of each scan, retain all failure kinds")
    parser.add_argument("--baseline", type=Path, metavar="RUN", help="previous result directory or run.json")
    parser.add_argument("--axis", action="append", default=[], metavar="NAME=V1,V2")
    parser.add_argument("--q2-dispatch", choices=["parked", "oneshot"], default="parked",
                        help="q2-cpus receiver entry (Q288)")
    parser.add_argument("--repeat", type=positive, default=5)
    parser.add_argument("--require-complete", action="store_true",
                        help="fail unless every requested repeat produced measured metrics")
    for name, value in LIMITS.items():
        parser.add_argument("--max-" + name.replace("_", "-"), type=limit_value, default=value)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--seed", type=int, default=17)
    parser.add_argument("--first-token-ms", type=int, default=15)
    parser.add_argument("--token-interval-ms", type=int, default=3)
    parser.add_argument("--trace", choices=["auto", "disk", "serial"], default="auto")
    parser.add_argument("--accel", choices=["auto", "kvm", "tcg"], default="auto")
    parser.add_argument("--smp", type=positive, default=2)
    parser.add_argument("--memory-mib", type=positive)
    parser.add_argument("--disk-mib", type=positive, default=128)
    parser.add_argument("--sparse", action="store_true", help="use sparse raw images instead of fully allocated images")
    parser.add_argument("--medium", choices=MEDIA, default="disk", help="filesystem for raw images and Linux workload files")
    parser.add_argument("--trace-mib", type=positive, default=64)
    parser.add_argument("--timeout", type=positive, default=90)
    parser.add_argument("--runner", type=Path, default=ROOT / "tools/run-qemu.sh")
    parser.add_argument("--kernel", type=Path, help="exact guest benchmark ELF")
    parser.add_argument("--out", type=Path, default=ROOT / "tests/results")
    args = parser.parse_args(argv)
    require(min(args.warmup, args.seed, args.first_token_ms, args.token_interval_ms) >= 0,
            "warmup, seed and provider delays must be nonnegative")
    args.runner = str(args.runner.resolve())
    return args


def select(names, catalog):
    selected = []
    for name in names:
        found = [s for s in catalog if s.name == name or s.name.startswith(name + "-")]
        require(found, "unknown experiment or group: " + name)
        selected.extend(s for s in found if s not in selected)
    if not names:
        return catalog
    reference_cases = {s.case for s in selected if s.name.startswith("q5-")}
    return [s for s in catalog if s in selected or (s.variant == "full" and s.case in reference_cases)]


def axes(entries):
    result = {}
    for entry in entries:
        key, sep, values = entry.partition("=")
        parts = values.split(",")
        require(sep and key.isidentifier() and key not in result and all(parts), "invalid or repeated --axis " + entry)
        result[key] = [int(v) if v.isdecimal() else v for v in parts]
        require(len(set(result[key])) == len(parts), "repeated parameter point: " + entry)
    return result


def run_trial(spec, params, args, trial):
    storage = location(args.medium)
    trial["storage"] = {**storage, "allocation": "sparse" if args.sparse else "full"}
    with tempfile.TemporaryDirectory(prefix="agent-os-vol-", dir=storage["directory"]) as tmp:
        options = copy(args)
        options.pair_order = trial.get("pair_order")
        options.smp = params.get("cpus", args.smp)
        options.volume_dir = Path(tmp)
        if not spec.host:
            prepare_images(options)
        trial["before"] = snapshot(tmp)
        try:
            records, detail = (spec.host or run_guest)(spec, params, trial["seed"], options)
            trial.update(detail)
        finally:
            trial["after"] = snapshot(tmp)
            trial["quality"] = assess(trial["before"], trial["after"], trial.get("qemu", {}).get("host_contention"),
                                      0 if spec.host else options.smp, {k: getattr(args, "max_" + k) for k in LIMITS})
    outcomes = [r for r in records if r["kind"] == "outcome"]
    if outcomes:
        require(len(outcomes) == 1, "expected one workload outcome")
        trial["outcome"] = {k: v for k, v in outcomes[0].items() if k != "kind"}
    metrics = spec.analyze(records, params, trial["seed"])
    if spec.name == "q2-cpus":
        metrics.update(detail["base_profile"])
    if spec.case in getattr(args, "ablation_cases", ()) and not spec.host:
        metrics.update(evidence(spec, records, params, trial["seed"]))
    if "qemu" in detail:
        metrics.update({"qemu_" + k: detail["qemu"][k] for k in ("user_ns", "system_ns", "peak_rss_bytes")})
    if "provider_requests" in detail:
        metrics.update({k: detail[k] for k in ("provider_requests", "provider_connections", "provider_request_connections")})
        if "cost_tls_handshakes" in metrics:
            require(metrics["cost_tls_handshakes"] == detail["provider_connections"],
                    "guest TLS handshake count differs from local TLS relay connections")
            direct = spec.variant == "no-model"
            counter = "cost_direct_requests" if direct else "cost_model_io_requests"
            require(metrics[counter] == detail["provider_requests"], "guest and provider request counts differ")
            if direct:
                require(detail["provider_request_connections"] == detail["provider_requests"],
                        "direct requests reused a provider connection")
    collect(trial, metrics)


def new_point(spec, params, args):
    return {"experiment": spec.name, "case": spec.case, "params": params, "variant": spec.variant,
            "switches": spec.switches, "medium": args.medium, "allocation": "sparse" if args.sparse else "full",
            "status": "PASS", "trials": [], "retries": [], "warmups": []}


def observe_trial(spec, params, args, trial, unavailable):
    try:
        run_trial(spec, params, args, trial)
        trial["status"] = "PASS"
    except InvalidObservation as exc:
        if exc.metrics:
            collect(trial, exc.metrics)
        trial.update(status="INVALID", reason=str(exc))
    except Pending as exc:
        trial.update(status="PENDING", reason=str(exc))
        if str(exc) == "kernel entry unavailable: " + spec.entry:
            unavailable[spec.entry] = str(exc)
    except (subprocess.TimeoutExpired, TimeoutError) as exc:
        trial.update(status="TIMEOUT", reason=str(exc))
    except (KeyError, ValueError, OSError, TypeError, AssertionError, subprocess.SubprocessError) as exc:
        trial.update(status="FAIL", reason=f"{type(exc).__name__}: {exc}")


def run_series(entries, args, unavailable, *, labels=None, observe=observe_trial):
    if labels is None:
        labels = [spec.variant for spec, _ in entries]
    elif len(labels) != len(entries) or len(set(labels)) != len(entries):
        raise ValueError("each control slot requires a distinct label")
    points = [new_point(spec, params, args) for spec, params in entries]
    launches = 0
    for ordinal in range(-args.warmup, args.repeat):
        order = list(range(len(entries)))
        if len(entries) == 2 and ordinal >= 0 and ordinal % 2:
            order.reverse()
        for attempt in range(2):
            observed = []
            for position, index in enumerate(order, 1):
                spec, params = entries[index]
                point = points[index]
                if spec.entry in unavailable:
                    if point["status"] == "PASS":
                        point.update(status="PENDING", reason=unavailable[spec.entry])
                    continue
                trial = {"trial": ordinal, "attempt": attempt, "seed": args.seed + max(ordinal, 0)}
                if len(entries) == 2:
                    launches += 1
                    trial["pair_order"] = {"ordinal": ordinal, "position": position, "launch": launches,
                                           "arms": [labels[i] for i in order], "start_ns": time.monotonic_ns()}
                observe(spec, params, args, trial, unavailable)
                observed.append((point, trial))
            disturbed = ordinal >= 0 and len(observed) == 2 and any(
                t.get("quality", {}).get("d71", {}).get("causes") for _, t in observed)
            for point, trial in observed:
                if disturbed:
                    trial["d71_excluded"] = bool(attempt)
                    point["retries"].append(trial)
                else:
                    point["warmups" if ordinal < 0 else "trials"].append(trial)
                # A disturbed first attempt gets a replacement. Its replacement
                # can still reveal a functional failure even when timing is excluded.
                if (not disturbed or attempt == 1) and trial["status"] != "PASS" and point["status"] == "PASS":
                    point.update(status=trial["status"], reason=trial["reason"], invalid_trial=trial)
            if not disturbed:
                break
    for point in points:
        valid = point["trials"]
        if not valid and point["status"] == "PASS" and point["retries"]:
            point.update(status="PENDING", reason="Q555: all measured pairs have two attributed disturbances")
        if point["status"] == "PASS" and any(t["metrics"].keys() != valid[0]["metrics"].keys() for t in valid):
            point.update(status="INVALID", reason="metric set changed between trials")
    return points


def run_point(spec, params, args, unavailable):
    point, = run_series([(spec, params)], args, unavailable)
    return point


def run_points(entries, args, unavailable):
    controls = {ORDER_CASE: ORDER_ARMS, "q2-index-scale": ("full", "no-index")}
    pairs = {}
    for index, (spec, params) in enumerate(entries):
        if spec.variant in controls.get(spec.case, ()):
            key = spec.case, tuple(sorted(params.items()))
            pairs.setdefault(key, {})[spec.variant] = index
    completed = {}
    for index, (spec, params) in enumerate(entries):
        if index not in completed:
            arms = controls.get(spec.case, ())
            group = pairs.get((spec.case, tuple(sorted(params.items()))), {})
            if spec.variant in arms and all(arm in group for arm in arms):
                indices = [group[arm] for arm in arms]
                results = run_series([entries[i] for i in indices], args, unavailable)
                completed.update(zip(indices, results))
            else:
                completed[index] = run_point(spec, params, args, unavailable)
        yield completed.pop(index)


def main(argv):
    if argv[:1] == ["q5-report"]:
        from benchmarks.q5_effects import main as q5_report
        return q5_report(argv[1:])
    if argv[:1] == ["m6"]:
        from bench_m6 import main as run_m6
        return run_m6(argv[1:])
    if argv[:1] == ["d57"]:
        from d57.run import main as d57
        return d57(argv[1:])
    if argv[:1] == ["d68"]:
        from d68.run import main as d68
        return d68(argv[1:])
    if argv[:1] == ["d55"]:
        from d55.run import main as d55
        return d55(argv[1:])
    if argv[:1] == ["m9-joint"]:
        from joint.run import main as joint
        return joint(argv[1:])
    if argv[:1] == ["m8"]:
        from m8.run import main as m8
        return m8(argv[1:])
    if argv[:1] in (["d52"], ["d53"]):
        from d52.bench import main as probes
        return probes(argv[1:], series=argv[0])
    if argv[:1] == ["q284"]:
        from benchmarks.paired import main as idle_comparison
        return idle_comparison(argv[1:])
    if argv[:1] == ["structural"]:
        from structural import main as structural
        return structural(argv[1:])
    if argv[:1]==["q1"]:
        from bench_q1 import main as run_q1
        return run_q1(argv[1:])
    args = arguments(argv)
    overrides = axes(args.axis)
    names = ["q2-cpus" if name == "q2" and set(overrides) - {"medium"} == {"cpus"} else name
             for name in args.experiments]
    selected = select(names, experiments())
    if args.list:
        for spec in selected:
            print(spec.name, spec.entry, spec.variant)
        return 0
    media = overrides.pop("medium", [args.medium])
    require(all(m in MEDIA for m in media), f"expected medium disk or tmpfs, observed {media}")
    points = []
    for spec in selected:
        scan = spec.points(overrides)
        if args.quick and spec.points.axis != "failure" and spec.points.axis not in overrides:
            scan = islice(scan, 1)
        for params in scan:
            if spec.name == "q2-cpus":
                params = dict(params, dispatch=args.q2_dispatch)
            points.append((spec, params))
    require(points and set(overrides) <= {s.points.axis for s in selected}, "unknown or empty parameter scan")
    command = shlex.join(["python3", "tests/bench.py", *argv])
    baseline = baseline_path(args.baseline, args.out, points, media, args.sparse)
    needs_guest = any(not spec.host for spec in selected)
    if not args.kernel and os.environ.get("AGENT_OS_KERNEL"):
        args.kernel = Path(os.environ["AGENT_OS_KERNEL"])
    if not args.kernel and needs_guest and Path(args.runner) == ROOT / "tools/run-qemu.sh":
        args.kernel = build_probe()
    if args.kernel:
        args.kernel = args.kernel.resolve()
    report = {"schema": 2, "host": metadata(), "command": command, "settings": {k: str(v) if isinstance(v, Path) else v
              for k, v in vars(args).items()}, "points": []}
    args.ablation_cases = {s.case for s in selected if s.name.startswith("q5-")}
    if args.kernel:
        with args.kernel.open("rb") as elf:
            report["kernel_sha256"] = hashlib.file_digest(elf,"sha256").hexdigest()
    args.launcher_help = launcher_help(args.runner) if needs_guest else ""
    unavailable = {}
    for medium in media:
        options = copy(args)
        options.medium = medium
        for point in run_points(points, options, unavailable):
            report["points"].append(point)
            print(point["status"], point["experiment"], medium, point["params"], point.get("reason", ""), flush=True)
    before_pairing = [p["status"] for p in report["points"]]
    report["comparisons"] = compare(report["points"])
    for prior, p in zip(before_pairing, report["points"]):
        if p["status"] != prior:
            print(p["status"], p["experiment"], p["reason"], p.get("differences", ""), flush=True)
    report["summary"] = summarize(report["points"], "all")
    report["dispersion"] = report["summary"] + summarize(report["points"], "clean")
    report["excluded"] = exclusions(report["points"])
    if any(s.name == "q2-cpus" for s in selected):
        report["cpu_scaling"] = cpu_table(report["points"])
    attach_baseline(report, baseline)
    print("Export", export(report, args.out).resolve())
    if args.require_complete:
        from benchmarks.core import measurement_gap
        reason = measurement_gap(report["points"], args.repeat)
        if reason:
            print(reason, "Reproduce:", command, file=sys.stderr)
            return 1
    if any(p["status"] in ("FAIL", "INVALID") for p in report["points"]):
        print("Reproduce:", command, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
