"""Export every E1 cell and the fastest Linux configuration over usable paired replicates."""
from collections import defaultdict
import base64
import csv
import json
from statistics import median

from q1.row_archive import read_rows
from q1.bundle_compare import answer, fastest, original, recheck_pair
from q1.bundle_gateway import audit
from q1.clock_fields import check_rule, masked, rule_for


def workload_cpu(row):
    """Keep host VM accounting separate from CPU charged to the guest workload."""
    for side in ("gateway", "linux"):
        for part in ("user_ns", "system_ns"):
            old = f"{side}_{part}"
            if old in row:
                row[f"{side}_host_qemu_{part}"] = row.pop(old)
        row[side + "_cpu_ns"] = row.get(side + "_foreground_cpu_ns")
    linux, gateway = row["linux_cpu_ns"], row["gateway_cpu_ns"]
    row["cpu_speedup"] = linux / gateway if linux is not None and gateway else None


def switch_request_counts(directory, trial, rows):
    physical, expected = trial["actual_http"], trial["expected_http"]
    if trial.get("timing_unavailable"):
        raise ValueError(f"{directory}: {trial['timing_unavailable']}")
    plan_file = directory / "logical-plans.json"
    if plan_file.is_file() or (directory / "delay.jsonl").is_file():
        plans = json.loads(plan_file.read_bytes())
        if len(plans) != 1:
            raise ValueError(f"{directory}: expected one registered logical script")
        task, plan = next(iter(plans.items()))
        if trial["script_sha256"] != plan["sha256"] or any(row["task"] != task for row in rows):
            raise ValueError(f"{directory}: switch arm does not match the registered task and script")
        verified = audit(directory, rows, plan, physical)
        if (verified.get("floor_ns") != trial["floor_ns"] or verified["logical_responses"] != expected
                or verified.get("timing_unavailable")):
            raise ValueError(f"{directory}: unverified logical count or model delay")
        controls = verified["control_requests"]
    elif physical == expected and not trial.get("control_requests"):
        controls = 0
    else:
        raise ValueError(f"{directory}: extra requests have no per-lane control evidence")
    if trial.get("control_requests", controls) != controls:
        raise ValueError(f"{directory}: reported and verified shell control counts differ")
    return dict(actual_http=physical, logical_responses=expected, control_requests=controls)


def compare_switch(folder, sides):
    trials = [json.loads((folder / side / "data/trial.json").read_bytes()) for side in sides]
    left, right = trials
    fields = ("elf_sha256", "script_sha256", "expected_http", "floor_ns")
    if any(left[k] != right[k] for k in fields):
        raise ValueError("E6 arms differ in ELF, logical script, calls or model delay")
    arms = [sorted(t["rows"], key=lambda r: r["id"]) for t in trials]
    lanes = [r["id"] for r in arms[0]]
    if not lanes or lanes != list(range(len(lanes))) or lanes != [r["id"] for r in arms[1]]:
        raise ValueError("E6 arms have different or missing lanes")
    http_by_arm = {side: switch_request_counts(folder / side / "data", trial, rows)
                   for side, trial, rows in zip(sides, trials, arms)}
    differing = {}
    for a, b in zip(*arms):
        if a["task"] != b["task"]:
            raise ValueError("E6 lanes have different tasks")
        if a["answer_sha256"] != b["answer_sha256"]:
            rule = rule_for(a["task"], left["script_sha256"])
            if not rule:
                raise ValueError(f"{a['task']} lane {a['id']}: complete workspace deliveries differ")
            differing[a["id"]] = rule
    masked_arms = []
    for side, rows in zip(sides, arms):
        seen = set()
        digests = {}
        for event in read_rows(folder / side / "data/gateway-outputs.json"):
            lane = event["id"]
            if lane not in lanes or lane in seen:
                raise ValueError(f"{side}: exported lanes differ from the trial")
            seen.add(lane)
            row = rows[lane]
            payload = event["file"]
            sha = answer(payload)
            if sha != row["answer_sha256"]:
                raise ValueError(f"lane {lane}: original answer digest differs")
            original(folder / side / "data" / row["check_record"], row["task"], sha)
            if lane in differing:
                data = base64.b64decode(payload["base64"], validate=True)
                check_rule(folder / side / "data", differing[lane])
                digests[lane] = masked(data, differing[lane])
        if seen != set(lanes):
            raise ValueError(f"{side}: exported lanes differ from the trial")
        masked_arms.append(digests)
    proofs = []
    for lane, rule in differing.items():
        if masked_arms[0][lane]["masked_sha256"] != masked_arms[1][lane]["masked_sha256"]:
            raise ValueError(f"{arms[0][lane]['task']} lane {lane}: complete workspace deliveries differ")
        proofs.append(dict(lane=lane, rule=rule, **{s: arm[lane] for s, arm in zip(sides, masked_arms)}))
    clocks = len(differing)
    return dict(lanes=len(lanes), byte_equal=len(lanes)-clocks, clock_only=clocks,
                calls_per_arm=left["expected_http"], http_by_arm=http_by_arm, elf_sha256=left["elf_sha256"],
                **({"clock_fields": proofs} if proofs else {}))


def export(directory, results):
    groups = defaultdict(list)
    rows = []
    for key, summary in results.items():
        if summary.get("status") != ["complete"] or summary.get("excluded"):
            continue
        folder = directory / summary["directory"] / "terminal-pair/data"
        receipt = json.loads((folder / "pair.json").read_bytes())
        cells = receipt["metrics"]
        if "comparison" in receipt or any("comparison" in r for r in cells):
            recheck_pair(folder, receipt)
        if len(cells) != 8 or len({(r["cli"], r["scheduler"], r["interpreter"]) for r in cells}) != 8:
            raise ValueError(f"{key}: eight distinct Linux configurations are required")
        guest = json.loads((folder / "gateway/trial.json").read_bytes())
        mechanisms = [r.get("mechanisms") or {} for r in guest["rows"]]
        counters = {}
        for field in ("environment_missing", "rebinds"):
            values = [r.get(field) for r in mechanisms]
            counters[field] = sum(values) if all(isinstance(v, int) for v in values) else None
        for r in cells:
            workload_cpu(r)
            r.update(mode=receipt["mode"], pair=receipt["pair"], **counters)
        rows.extend(cells)
        cell = cells[0]
        groups[cell["task"], receipt["mode"], cell["width"], cell["delay"]].append(cells)
    fastest_cells = []
    for (task, mode, width, delay), replicas in sorted(groups.items()):
        result = fastest(replicas)
        def chosen(row):
            return all(row[k] == result[k] for k in ("cli", "scheduler", "interpreter"))
        selected = [r for cells in replicas for r in cells if chosen(r)]
        if all(r.get("comparison") for r in selected):
            result.update(legacy_match=all(r["legacy_match"] for cells in replicas for r in cells),
                          **{k: sum(r[k] for r in selected)
                             for k in ("byte_equal", "byte_different", "clock_only", "other_different")})
        for field in ("gateway_cpu_ns", "linux_cpu_ns", "gateway_peak_rss_bytes", "linux_peak_rss_bytes"):
            values = [r.get(field) for r in selected]
            result[field] = median(values) if None not in values else None
        result.update(mode=mode, delay=delay, cpu_speedup=result["linux_cpu_ns"] / result["gateway_cpu_ns"]
                      if result["gateway_cpu_ns"] and result["linux_cpu_ns"] is not None else None)
        fastest_cells.append(result)
    for filename, records in (("terminal.csv", rows), ("fastest.csv", fastest_cells)):
        destination = directory / filename
        with destination.open("w", newline="") as stream:
            if records:
                writer = csv.DictWriter(stream, fieldnames=dict.fromkeys(k for row in records for k in row))
                writer.writeheader()
                writer.writerows(records)
    return fastest_cells
