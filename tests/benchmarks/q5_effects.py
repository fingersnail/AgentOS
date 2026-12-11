"""Report each M5 ablation in the units of the mechanism that changed."""
import argparse
import json
from pathlib import Path

from .ablation_costs import SOURCES, arm_value, restore_metrics, trace_costs
from .core import compare, csv_file

# Representative workload for the paper, followed by the direct counters for all its scans.
MECHANISMS = {
    "index": ("q2-agents", "agents", ("cost_linear_tests",)),
    "merge": ("q2-burst", "agents", ("cost_delivered_events", "cost_merged_events", "cost_batch_elapsed_ns")),
    "swap": ("q2-pressure", "agents", ("ram_bytes", "cost_swap_ins", "cost_swap_in_bytes", "cost_swap_in_ns")),
    "wait": ("q2-subscription-order", "agents", ("cost_subscription_rank_changes",)),
    "context": ("q2-context", "agents", ("cost_copied_bytes", "cost_context_build_ns", "cost_guest_peak_bytes")),
    "model": ("q3-model", "steps", ("cost_direct_requests",)),
    "native": ("q3-stream", "steps", ("cost_interpreted_steps",)),
}
LATENCY = {"q2-subscription-order": ("hub_ready_to_claim_ns",), "q2-wait": ("wake_latency_ns", "chain_latency_ns"), "q3-stream": ("step_exec_ns",),
           "q3-model": ("first_token_ns",), "q4-operations": ("cross_call_ns",), "q4-missing": ("missing_to_finish_ns",)}
FIELDS = ("case", "params", "medium", "allocation", "variant", "metric", "unit", "status", "reason",
          "pairs", "full_attempts", "variant_attempts", "full_median", "variant_median", "median_delta", "p99_delta",
          "median_ratio", "ratio_pairs", "ratio_unbounded", "completed_pairs", "timeout_pairs")
HEADING = "### 七种机制的配对结果"


def point_key(row):
    return (row["variant"], row["case"], json.dumps(row["params"], sort_keys=True), row.get("medium"), row.get("allocation"))


def effects(report):
    comparisons = {(point_key(c), c["metric"]): c for c in report["comparisons"]}
    refs = {point_key(p)[1:]:p for p in report["points"] if p["variant"] == "full"}
    rows = []
    for point in report["points"]:
        name = point["variant"].removeprefix("no-")
        if name not in MECHANISMS:
            continue
        if name == "wait" and point["case"] == "q4-missing":
            row = {k: point.get(k) for k in FIELDS[:5]}
            rows.append(dict(row, metric="cost_subscription_rank_changes", unit="count",
                             status="N/A", reason="Q361：无排序机会", **dict.fromkeys(FIELDS[9:])))
            continue
        for metric in (*LATENCY.get(point["case"], ("wake_latency_ns",)), *MECHANISMS[name][2]):
            match = comparisons.get((point_key(point), metric), {})
            status = "MEASURED" if match.get("pairs") else point["status"] if point["status"] != "PASS" else "PENDING"
            field = "mechanisms.costs."+metric[5:] if metric.startswith("cost_") else metric
            row = {key: point.get(key) for key in FIELDS[:5]}
            row.update(metric=metric, unit="ns" if metric.endswith("_ns") else "B" if metric.endswith("_bytes") else "count",
                       status=status, reason="paired by seed" if match else point.get("reason") or f"missing {field}")
            row.update({k: match.get(k, status) for k in FIELDS[9:]})
            if status == "PENDING" and metric.removeprefix("cost_") in SOURCES:
                row["reason"] = "缺少同批直接计数，应由 " + SOURCES[metric[5:]][3] + " 产出"
                for label, arm in (("full_median", refs.get(point_key(point)[1:])), ("variant_median", point)):
                    value = arm_value(arm, metric)
                    if value is not None:
                        row[label] = value
            rows.append(row)
    return rows


def markdown(rows):
    lines = [HEADING, "", "每个机制选用下表工作负载的最大扫描点。所有正式尝试都参与统计，包括旧数据中受干扰后的重试。"
             "先取每次尝试内的中位数，再取同一 seed 所有尝试的中位数。Δ 为同一 seed 的关闭值减完整值。"
             "两侧数值是各自的 seed 中位数，Δ 两列取配对差值的 p50 和 p99。", "",
             "| 开关与工作负载 | 指标 | 单位 | 完整 | 关闭 | Δ p50 | Δ p99 | 配对 seed（完整/关闭尝试数） |",
             "| --- | --- | --- | ---: | ---: | ---: | ---: | --- |"]
    for name, (case, axis, _) in MECHANISMS.items():
        selected = [r for r in rows if r["variant"] == "no-"+name and r["case"] == case]
        if not selected:
            continue
        maximum = max(r["params"][axis] for r in selected)
        for r in selected:
            if r["params"][axis] != maximum:
                continue
            cells = [f"{name} · {case} {axis}={maximum}", "`"+r["metric"]+"`", r["unit"]]
            if r["status"] == "MEASURED":
                cells += [(f"{r[k]:,.2f}".rstrip("0").rstrip(".") if r[k] is not None else "—") for k in ("full_median","variant_median","median_delta","p99_delta")]
                cells.append(f"{r['pairs']}（{r['full_attempts']}/{r['variant_attempts']}）")
            else:
                cells += [str(r[k]) for k in ("full_median","variant_median","median_delta","p99_delta")]
                cells.append(r["reason"].replace("|","／"))
            lines.append("| "+" | ".join(cells)+" |")
    return "\n".join(lines)+"\n"


def export_effects(report, directory):
    rows = effects(report)
    csv_file(directory/"q5-effects.csv", FIELDS, rows)
    text = markdown(rows)
    (directory/"q5-effects.md").write_text(text)
    return text


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path, help="M5 run directory or its run.json")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--trace-root", type=Path, help="same-ELF formal/raw/trace directory for paired trace costs")
    parser.add_argument("--update-report", type=Path, help="replace the Q5 section in an existing M5 report")
    args = parser.parse_args(argv)
    path = args.run/"run.json" if args.run.is_dir() else args.run
    report = json.loads(path.read_bytes())
    if not any(p["variant"].startswith("no-") for p in report["points"]):
        parser.error("no M5 ablations in this run")
    restore_metrics(report["points"])
    report["comparisons"] = compare(report["points"])
    args.out.mkdir(parents=True, exist_ok=True)
    table = export_effects(report, args.out)
    if args.trace_root:
        if not args.trace_root.is_dir():
            parser.error("--trace-root is not a directory")
        rows = trace_costs(args.trace_root, report["kernel_sha256"], args.out)
        table += "\n同一 ELF 的轨迹消融逐对读数见 [q5-trace-costs.csv](q5-trace-costs.csv)。\n"
        if rows:
            table += "\n| 轨迹 | 试次 | 指标 | 完整 | 关闭共享 |\n| --- | --- | --- | ---: | ---: |\n"
            for r in rows:
                table += f"| {r['batch']} | {r['trial']} | {r['metric']} | {r['full']} | {r['disabled']} |\n"
        (args.out/"q5-effects.md").write_text(table)
    if args.update_report:
        doc = args.update_report.read_text()
        first = doc.index(HEADING+"\n")
        end = doc.index("\n### ", first+len(HEADING))
        args.update_report.write_text(doc[:first]+table+doc[end:])
    print(args.out/"q5-effects.csv")
    return 0
