"""Shared point definitions, sample validation and run-level exports."""
import csv
from dataclasses import dataclass, field
from datetime import datetime, timezone
import importlib.util
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile

from .subscription_order import CASE as ORDER_CASE, export_waves, valid_pair
from .censoring import center, finite, paired_ratio, worst

ROOT = Path(__file__).resolve().parents[2]


def load_module(name, filename):
    spec = importlib.util.spec_from_file_location(name, filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Pending(Exception):
    """An identified prerequisite is not available."""


class InvalidObservation(ValueError):
    def __init__(self, message, metrics):
        super().__init__(message)
        self.metrics = metrics


def require(condition, message):
    if not condition:
        raise ValueError(message)


def expect_equal(actual, expected, label):
    if actual != expected:
        raise InvalidObservation(f"{label}: expected {expected!r}, observed {actual!r}", {})


def integer(value, name):
    if isinstance(value, str) and value.isascii() and value.isdecimal():
        value = int(value)
    require(type(value) is int and value >= 0, f"{name}: expected nonnegative integer, observed {value!r}")
    return value


@dataclass(frozen=True)
class Experiment:
    name: str
    entry: str
    points: object
    analyze: object
    host: object = None
    variant: str = "full"
    switches: dict = field(default_factory=dict)
    workload: str = ""

    @property
    def case(self):
        return self.workload or self.name


def sweep(axis, defaults, **fixed):
    def points(overrides):
        for value in overrides.get(axis, defaults):
            if isinstance(defaults[0], int):
                require(type(value) is int and value > 0, f"{axis} requires positive integers")
            else:
                require(value in defaults, f"unknown {axis}: {value}")
            yield {**fixed, axis: value}
    points.axis = axis
    return points


def one(records, kind):
    found = [r for r in records if r.get("kind") == kind]
    require(len(found) == 1, f"expected one {kind}, observed {len(found)}")
    return found[0]


def nearest_rank(ordered, fraction):
    """Select a nearest-rank percentile from a nonempty, sorted sample."""
    return ordered[max(0, math.ceil(fraction * len(ordered)) - 1)]


def stats(values):
    ordered = sorted(values)
    median = statistics.median(ordered)
    return {"samples": len(ordered), "median": median, "p99": nearest_rank(ordered, .99),
            "mad": statistics.median(abs(x - median) for x in ordered)}


def measurement_gap(points, repeats):
    if not points:
        return "no benchmark points"
    # A paired control can have no usable timings while its peer has a real failure.
    for point in sorted(points, key=lambda p: p.get("status") not in ("FAIL", "INVALID", "TIMEOUT")):
        name = point.get("experiment", "unknown point")
        if point.get("status") != "PASS":
            return f"{name}: {point.get('status')} {point.get('reason', '')}".rstrip()
        trials = point.get("trials", [])
        if len(trials) != repeats or any(t.get("status") != "PASS" or not t.get("metrics") for t in trials):
            return f"{name}: expected {repeats} measured trials"
    return None


def collect(result, metrics):
    require(bool(metrics), "no measured metrics")
    normalized = {}
    for name, value in metrics.items():
        values = value if isinstance(value, list) else [value]
        require(values and all(type(x) in (int, float) and math.isfinite(x) for x in values),
                f"{name}: expected nonempty finite samples")
        normalized[name] = values
    result["metrics"] = normalized


def summarize(points, scope="selected"):
    summary = []
    case_metrics = {}
    for point in points:
        names = case_metrics.setdefault(point["case"], set())
        for trial in point["trials"]:
            names.update(trial.get("metrics", {}))
    for p in points:
        trials = p["trials"]
        if scope in ("all", "clean"):
            trials = p.get("retries", []) + trials
        if scope == "clean":
            trials = [t for t in trials if t.get("quality", {}).get("status") == "clean"]
        passed = [t for t in trials if t.get("status", "PASS") == "PASS" and t.get("metrics")]
        timeouts = sum(t.get("status") == "TIMEOUT" for t in trials)
        if not trials:
            continue
        metric_names = {k for t in passed for k in t["metrics"]} or case_metrics[p["case"]] or {"trial_completed"}
        for name in sorted(metric_names):
            measured = [t["metrics"][name] for t in passed if name in t["metrics"]]
            samples = [v for group in measured for v in group]
            trial_medians = [statistics.median(group) for group in measured]
            penalty = worst(name)
            ranked = trial_medians + ([penalty] * timeouts if penalty is not None else [])
            distribution = stats(samples) if samples else dict(samples=0, median=None, p99=None, mad=None)
            if name == "trial_completed":
                distribution = stats([int(t in passed) for t in trials])
            if timeouts and penalty is not None:
                # Give every seed one vote. A timed-out trial has no measured
                # event count, so it cannot contribute a fabricated event series.
                distribution.update(median=center(ranked), p99=finite(nearest_rank(sorted(ranked), .99)), mad=None)
            mean = statistics.fmean(trial_medians) if trial_medians else None
            cv = statistics.stdev(trial_medians) / abs(mean) if len(trial_medians) > 1 and mean and not timeouts else None
            summary.append({"experiment": p["experiment"], "case": p["case"], "variant": p["variant"],
                            "params": p["params"], "medium": p.get("medium"), "allocation": p.get("allocation"),
                            "metric": name, "scope": scope, "trials": len(trials), **distribution,
                            "completed_trials": len(measured), "timeouts": timeouts,
                            "trial_mad": stats(trial_medians)["mad"] if trial_medians and not timeouts else None, "trial_cv": cv})
    return summary


def exclusions(points):
    rows = []
    for point in points:
        for t in [*point.get("retries", []), *point["trials"]]:
            quality = t.get("quality", {"status": "unknown", "exceeded": [], "unavailable": []})
            if quality["status"] != "clean":
                rows.append({**{k: point[k] for k in ("experiment", "params", "medium", "allocation")},
                             **{k: t[k] for k in ("seed", "trial", "attempt")}, "status": quality["status"],
                             "exceeded": quality["exceeded"], "unavailable": quality["unavailable"]})
    return rows


def metadata():
    cpu = next((line.partition(":")[2].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")), platform.machine())
    mem = next(line for line in Path("/proc/meminfo").read_text().splitlines() if line.startswith("MemTotal:"))
    commit = subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip()
    return {"started_utc": datetime.now(timezone.utc).isoformat(), "hostname": platform.node(), "linux_release": platform.release(),
            "architecture": platform.machine(), "cpu_model": cpu, "logical_cpus": os.cpu_count(),
            "allowed_cpus": len(os.sched_getaffinity(0)), "ram_bytes": int(mem.split()[1]) * 1024,
            "kvm_accessible": os.access("/dev/kvm", os.R_OK | os.W_OK), "kernel_commit": commit,
            "provider_tcp_nodelay": True, "python": platform.python_version()}


def compare(points):
    """Signed variant minus full, paired on workload, parameters and seed."""
    def key(p):
        return p["case"], json.dumps(p["params"], sort_keys=True), p.get("medium"), p.get("allocation")
    full = {key(p): p for p in points if p["variant"] == "full"}
    rows = []
    for p in points:
        ref = full.get(key(p))
        if p["variant"] == "full" or ref is None:
            if ref is None and p["variant"].startswith("no-") and p["status"] == "PASS":
                p.update(status="PENDING", reason="missing full-system reference for this workload and parameter point")
            continue
        def by_seed(point):
            groups = {}
            for trial in [*point.get("retries", []), *point["trials"]]:
                if "d71_excluded" in trial:
                    continue
                groups.setdefault(trial["seed"], []).append(trial)
            return groups
        left, right = by_seed(p), by_seed(ref)
        seeds = left.keys() & right.keys()
        attempts = [t for groups in (left, right) for group in groups.values() for t in group]
        passed = [t for t in attempts if t.get("status", "PASS") == "PASS" and t.get("metrics")]
        if p["case"] == ORDER_CASE and p["variant"] == "no-wait" and any("pair_order" in t for t in attempts):
            if any(len(left.get(seed, [])) != 1 or len(right.get(seed, [])) != 1 or
                   "pair_order" not in left[seed][0] or "pair_order" not in right[seed][0] or
                   not valid_pair(right[seed][0], left[seed][0]) for seed in left.keys() | right.keys()):
                p.update(status="INVALID", reason="subscription boots lack adjacent alternating launch receipts")
                continue
        different = []
        for seed in sorted(seeds):
            ok = [t for t in left[seed] + right[seed] if t.get("status", "PASS") == "PASS"]
            if any(t.get("outcome") != ok[0].get("outcome") for t in ok):
                different.append(seed)
        if different:
            p.update(status="INVALID", reason="different workload outcome", differences=different)
            continue
        for metric in sorted({k for t in passed for k in t["metrics"]}):
            pairs, censored = [], 0
            for seed in sorted(seeds):
                medians, timeout = [], False
                for group in (left[seed], right[seed]):
                    values = []
                    for t in group:
                        if t.get("status", "PASS") == "PASS" and metric in t.get("metrics", {}):
                            values.append(statistics.median(t["metrics"][metric]))
                        elif t.get("status") == "TIMEOUT" and worst(metric) is not None:
                            values.append(worst(metric))
                            timeout = True
                    if values:
                        medians.append(statistics.median(values))
                if len(medians) == 2:
                    pairs.append(tuple(medians))
                    censored += int(timeout)
            deltas = [a-b for a,b in pairs if not (math.isinf(a) and math.isinf(b))]
            finite_deltas = list(filter(math.isfinite, deltas))
            rows.append({"case": p["case"], "params": p["params"], "variant": p["variant"], "reference": "full",
                         "medium": p.get("medium"), "allocation": p.get("allocation"), "metric": metric,
                         "pairs": len(pairs), "completed_pairs": len(pairs)-censored, "timeout_pairs": censored,
                         "median_delta": center(deltas), "p99_delta": finite(nearest_rank(sorted(deltas), .99)) if deltas else None,
                         "mad_delta": stats(finite_deltas)["mad"] if deltas and len(finite_deltas) == len(deltas) else None,
                         "full_median": center([b for a,b in pairs]), "variant_median": center([a for a,b in pairs]),
                         **paired_ratio(pairs, throughput=worst(metric) == 0),
                         "full_attempts": sum(map(len, right.values())), "variant_attempts": sum(map(len, left.values()))})
    return sorted(rows, key=lambda r: (r["case"], str(r["params"]), r["variant"], r["metric"]))


def csv_file(path, columns, rows):
    with path.open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fieldnames=columns)
        writer.writeheader()
        for row in rows:
            writer.writerow({k: json.dumps(v, sort_keys=True, separators=(",", ":")) if isinstance(v, (dict, list)) else v
                             for k, v in row.items()})


def export(report, output):
    output.mkdir(parents=True, exist_ok=True)
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    with tempfile.TemporaryDirectory(prefix=".partial-", dir=output) as tmp:
        stage = Path(tmp) / "run"
        stage.mkdir()
        report = dict(report, points=export_waves(report["points"], stage))
        (stage / "run.json").write_text(json.dumps(report, ensure_ascii=False, indent=2, allow_nan=False) + "\n")
        columns = ["experiment", "case", "variant", "params", "medium", "allocation", "metric", "trials", "samples",
                   "median", "p99", "mad", "trial_mad", "trial_cv", "scope", "completed_trials", "timeouts"]
        csv_file(stage / "summary.csv", columns, report["summary"])
        csv_file(stage / "dispersion.csv", columns, report["dispersion"])
        if "cpu_scaling" in report:
            csv_file(stage / "q2-cpus.csv", ["cpus", "medium", "allocation", "scope", "trials", "events_per_s",
                     "wakes_per_s", "wake_median_ns", "wake_p99_ns", "efficiency_vs_1cpu", "placement"], report["cpu_scaling"])
        csv_file(stage / "excluded.csv", ["experiment", "params", "medium", "allocation", "seed", "trial", "attempt",
                                         "status", "exceeded", "unavailable"], report["excluded"])
        if "baseline_comparison" in report:
            from .reporting import BASELINE_COLUMNS, markdown
            csv_file(stage / "baseline.csv", BASELINE_COLUMNS, report["baseline_comparison"])
            (stage / "summary.md").write_text(markdown(report), encoding="utf-8")
        if "comparisons" in report:
            csv_file(stage / "comparisons.csv", ["case", "params", "medium", "allocation", "variant", "reference", "metric", "pairs",
                                                 "median_delta", "p99_delta", "mad_delta", "full_median", "variant_median",
                                                 "full_attempts", "variant_attempts", "median_ratio", "ratio_pairs", "ratio_unbounded", "completed_pairs", "timeout_pairs"], report["comparisons"])
            if any(p["variant"].startswith("no-") for p in report["points"]):
                from .q5_effects import export_effects
                export_effects(report, stage)
        destination = output / (stamp + "-" + Path(tmp).name.removeprefix(".partial-"))
        stage.rename(destination)
    return destination
