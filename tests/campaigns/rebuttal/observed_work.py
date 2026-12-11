"""Work and measurements from registered capture receipts, including older collector exits."""
import csv
import json
import math
import statistics
from collections import defaultdict

from repro import read


class ShortWork(ValueError):
    """The number or identity of completed operations differs from the registration."""


def only(values):
    value, = values
    return value


def option(command, flag):
    return command[command.index(flag) + 1]


def evidence(folder, receipt, pattern):
    return only(p for p in folder.glob(pattern) if str(p.relative_to(folder)) in receipt["evidence"])


def rows(path):
    with path.open(newline="") as stream:
        return list(csv.DictReader(stream))


def linux_exit(folder, receipt, cpus):
    """The old Linux wrapper also returned 1 after a successful guest and emulator exit."""
    if (receipt.get("deployment_type") != "linux-kvm-gpusrv62" or receipt["exit_code"] != 1
            or receipt.get("collector_error") or not (folder / "guest-exit").is_file()
            or not (folder / "serial.log").is_file()):
        return False
    placement = read(folder / "placement.json")
    load = read(folder / "load.json")
    if ((folder / "guest-exit").read_text().strip() != "0" or placement.get("assigned") != cpus
            or read(folder / "guest-tree.json").get("exit_code") != 0
            or load.get("timing_cpus", cpus) != cpus
            or not (load.get("causes") or load.get("external_busy_fraction") is None)):
        return False
    with (folder / "serial.log").open("rb") as stream:
        stream.seek(max(0, (folder / "serial.log").stat().st_size - 16384))
        last = stream.read().splitlines()[-1:]
    return bool(last and last[0].startswith(b"qemu-host ") and json.loads(last[0][10:]).get("status") == 0)


def sample(path, folder, receipt, unit, expected, completed, metric, value, **fields):
    if not math.isfinite(value) or value < 0:
        raise ValueError(f"{path}: invalid {metric}")
    return dict(side=folder.name, unit=unit, expected=expected, completed=completed, metric=metric,
                value=value, file=str(path.relative_to(folder)), sha256=receipt["evidence"][str(path.relative_to(folder))],
                **fields)


def trace(folder, receipt):
    path = evidence(folder, receipt, "data/*/trials.csv" if folder.name == "guest" else "data/trial.csv")
    row = only(rows(path))
    check = read(evidence(folder, receipt, "data/**/model-check.json"))
    expected, completed = int(row["expected_turns"]), int(row["completed"])
    wall = int(row["wall_ns"])
    work = dict(workload=row["workload_sha256"], logical_calls=check["expected"],
                wire_calls=int(row["calls"]), input_tokens=int(row["input_tokens"]), output_tokens=int(row["output_tokens"]))
    if not work["workload"] or expected <= 0 or wall <= 0:
        raise ValueError("missing trace input or workload window")
    item = sample(path, folder, receipt, "turns", expected, completed, "wall_ns", wall, **work)
    if (completed != expected or (check.get("planned_turns", expected) != expected)
            or any(check[k] for k in ("missing", "duplicate", "wrong"))):
        return item, f"{folder.name}: {completed}/{expected} turns, model check {check['missing']}/{check['duplicate']}/{check['wrong']}"
    if row["status"] != "MEASURED" or row.get("reason"):
        raise ValueError(row.get("reason") or row["status"])
    return item, None


def bench_work(point, trial):
    p, m = point["params"], trial["metrics"]
    if point["case"] == "q2-cpus":
        return "published events", p["events"], len(m["publish_lateness_ns"]), "wakes_per_s", m["wakes_per_s"][0]
    if "events" in p:
        return "published events", p["events"], len(m["publish_lateness_ns"]), "wake_latency_median_ns", statistics.median(m["wake_latency_ns"])
    if "iterations" in p:
        return "calls", p["iterations"], len(m["cross_call_ns"]), "call_median_ns", statistics.median(m["cross_call_ns"])
    if "steps" in p:
        return "steps", p["steps"], len(m["step_exec_ns"]), "step_median_ns", statistics.median(m["step_exec_ns"])
    if "blocks" in p:
        return "blocks", p["blocks"], m["retained_blocks"][0] + m["recomputed_blocks"][0], "workload_ns", m["workload_ns"][0]
    raise ValueError(f"unknown measured work in {point['case']}")


def benchmark(folder, receipt, command):
    path = evidence(folder, receipt, "data/*/run.json")
    report = read(path)
    if report["kernel_sha256"] != receipt["elf_sha256"]:
        raise ValueError("benchmark kernel differs from its arm receipt")
    repeats = int(option(command, "--repeat"))
    paired = folder.name == "switch-pair"
    observations, pairs, points = [], defaultdict(dict), set()
    for point in report["points"]:
        params = point["params"]
        identity = (point["case"], json.dumps(params, sort_keys=True))
        if (identity, point["variant"]) in points:
            raise ValueError("duplicate benchmark parameter point")
        points.add((identity, point["variant"]))
        legacy = point.get("reason") == "Q555: all measured pairs have two attributed disturbances"
        if point["status"] != "PASS" and not (paired and legacy and point["status"] == "PENDING"):
            raise ValueError(point.get("reason") or point["status"])
        indices = set()
        for t in [*point.get("retries", []), *point["trials"]]:
            key = (t["trial"], t.get("attempt", 0))
            if key in indices or t.get("status") != "PASS":
                raise ValueError(t.get("reason") or "missing or duplicate trial")
            indices.add(key)
            args = bench_work(point, t)
            item = sample(path, folder, receipt, *args, variant=point["variant"], trial=key[0], attempt=key[1],
                          workload=identity[1], seed=t["seed"], outcome=json.dumps(t["outcome"], sort_keys=True))
            observations.append(item)
            if paired:
                pairs[identity, key][point["variant"]] = item
        if {ordinal for ordinal, attempt in indices if attempt == 0} != set(range(repeats)):
            raise ShortWork(f"{folder.name}: missing registered trials")
    if not observations:
        raise ValueError("missing benchmark observations")
    if paired:
        field, values = option(command, "--axis").split("=")
        if {str(json.loads(params)[field]) for (_, params), _ in points} != set(values.split(",")):
            raise ShortWork("incomplete registered parameter axis")
    for group in pairs.values():
        if len(group) != 2 or "full" not in group:
            raise ShortWork("missing paired control")
        left, right = group.values()
        if any(left[k] != right[k] for k in ("seed", "outcome", "expected", "completed", "unit")):
            raise ShortWork("paired control outcomes or work differ")
        for row in group.values():
            row["relative_to_full"] = row["value"] / group["full"]["value"] if group["full"]["value"] else None
    return observations


def native(folder, receipt, command):
    path = evidence(folder, receipt, "data/result.json")
    r = read(path)
    n = int(option(command, "--count"))
    if r["count"] != n or r.get("registered", n) != n or r.get("processes", n) != n:
        raise ShortWork(f"{folder.name}: requested or registered count differs from {n}")
    return [sample(path, folder, receipt, {"eventfd": "wakes", "socket": "calls", "python": "steps"}[r["probe"]],
                   n, len(r["samples_ns"]), "p99_ns", r["p99_ns"])]


def recovery(folder, receipt, command):
    path = evidence(folder, receipt, "data/**/recovery.csv")
    repeats = int(option(command, "--repeat"))
    planned = {(trial, fault) for trial in range(repeats) for fault in ("command", "dependency", "file")}
    results = []
    seen = set()
    for row in rows(path):
        trial, fault = int(row["trial"]), row["failure"]
        if (trial, fault) not in planned or (trial, fault) in seen:
            raise ShortWork("unexpected or repeated recovery trial")
        seen.add((trial, fault))
        if row["status"] != "MEASURED":
            raise ValueError(row.get("reason") or f"{fault} recovery failed")
        results.append(sample(path, folder, receipt, "recovered faults", 1, 1, "after_failure_ns",
                              int(row["after_failure_ns"]), variant=fault, trial=trial))
    if seen != planned:
        raise ShortWork(f"{len(seen)}/{len(planned)} registered recovery trials")
    return results


def waiting(folder, receipt, command):
    path = evidence(folder, receipt, "data/**/waiting-cli.csv")
    counts = set()
    for token in command[command.index("--counts") + 1:]:
        if token.startswith("--"):
            break
        counts.update(map(int, token.split(",")))
    repeats = int(option(command, "--repeat"))
    results = []
    for r in rows(path):
        n = int(r["size"])
        if n not in counts:
            continue
        if r["status"] != "MEASURED" or not r.get("lanes") or int(r["pss_bytes"] or 0) <= 0 or int(r["rss_bytes"] or 0) <= 0:
            raise ValueError(r.get("reason") or "missing waiting measurement")
        results.append(sample(path, folder, receipt, "waiting lanes", n, int(r["lanes"]), "pss_bytes",
                              int(r["pss_bytes"]), variant=r["cli"], trial=int(r["trial"]), rss_bytes=int(r["rss_bytes"])))
    expected = {(n, cli, t) for n in counts for cli in ("codex", "claude") for t in range(1, repeats + 1)}
    if {(r["expected"], r["variant"], r["trial"]) for r in results} != expected or len(results) != len(expected):
        raise ShortWork("incomplete registered waiting measurements")
    return results


def review(path, exp, key, arms, cpus, result):
    """Return a derived verdict alongside original per-arm statuses and measured amounts."""
    supported = exp in ("E3", "E5") or (exp, key) in {
        ("E0", "waiting"), ("E0", "recovery-guest"), ("E4", "subscription-order"), ("E6", "index"),
    }
    if not supported or not arms or not result or not cpus:
        return None
    samples, recovered, short = [], set(), []
    for side, command in arms:
        folder = path / side
        if not (folder / "receipt.json").is_file():
            return None
        receipt = read(folder / "receipt.json")
        if (receipt["experiment"], receipt["key"], receipt["side"]) != (exp, key, side):
            raise ValueError("arm identity differs from registration")
        legacy_pair = side == "switch-pair" and "PENDING Q555: all measured pairs have two attributed disturbances" in (receipt.get("collector_error") or "")
        if receipt.get("exit_code") or receipt["status"] != "complete" or receipt.get("collector_error"):
            if legacy_pair or linux_exit(folder, receipt, cpus):
                recovered.add(side)
            else:
                return None
        try:
            if exp == "E3":
                row, problem = trace(folder, receipt)
                samples.append(row)
                if problem:
                    short.append(problem)
            elif "--require-complete" in command:
                samples.extend(benchmark(folder, receipt, command))
            elif "baselines.e5" in command:
                samples.extend(native(folder, receipt, command))
            elif (exp, key, side) == ("E0", "recovery-guest", "linux"):
                samples.extend(recovery(folder, receipt, command))
            elif side == "linux-clis" or (exp, key, side) == ("E0", "waiting", "linux"):
                samples.extend(waiting(folder, receipt, command))
            else:
                return None
        except ShortWork as exc:
            short.append(str(exc))
        except (ValueError, KeyError, OSError, TypeError) as exc:
            return "collection-failed", str(exc), samples, recovered
    short += [f"{r['side']}: {r['completed']}/{r['expected']} {r['unit']}" for r in samples if r["completed"] != r["expected"]]
    if exp == "E3" and not short:
        if len(samples) != 2 or len({tuple(r[k] for k in ("expected", "workload", "logical_calls", "input_tokens", "output_tokens")) for r in samples}) != 1:
            short.append("trace input, logical calls or token work differs across the pair")
        else:
            guest = only(r for r in samples if r["side"] == "guest")
            for item in samples:
                item["relative_to_guest"] = item["value"] / guest["value"]
    if exp == "E5" and key.startswith(("call-", "stream-edit-", "missing-")) and samples:
        if len({(r["unit"], r["expected"], r["completed"]) for r in samples}) != 1:
            short.append("peer operation counts differ")
        if key.startswith("missing-") and len({r["outcome"] for r in samples}) != 1:
            short.append("peer workload outcomes differ")
    if short:
        return "incomplete-work", " | ".join(short), samples, recovered
    if (result["status"] == "complete" or result["status"] == "timing-ineligible" and result.get("timing_issues")
            and all(v.startswith("D71 disturbance ") for v in result["timing_issues"].values())
            or result["status"] == "failed" and recovered):
        return "complete", "", samples, recovered
    return None

