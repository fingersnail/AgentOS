"""Direct M5 cost counters and separately paired trace-workload measurements."""
import hashlib
import json
from statistics import median

from .core import csv_file, integer

# Only observations with the same workload, interval and unit are aliases.
SOURCES = {
    "batch_elapsed_ns": ("q2-burst", "batch", ("batch_elapsed_ns",),
                         "bench_q2::Work::exercise 首次发布至最后一次收件处理完成的来宾时钟差"),
    "swap_in_bytes": ("q2-pressure", "pressure", ("swap_in_bytes",),
                      "objstore::paging 取回载荷的累计读取字节，在 bench_q2 的压力窗口前后取差"),
    "context_build_ns": ("q2-context", "context", ("context_create_ns", "context_build_ns"),
                         "bench_q2 的 member_context 创建与前缀装配累计时间"),
    "guest_peak_bytes": ("q2-context", "context", ("guest_peak_bytes",),
                         "bench_q2 上下文负载起止间 MemoryAccounting 的 used_bytes 高水位"),
}


def direct_costs(case, records, costs):
    out = {}
    for field, (workload, kind, aliases, _) in SOURCES.items():
        if costs.get(field) is not None:
            out[field] = integer(costs[field], field)
        elif case == workload:
            values = [integer(row[k], k) for row in records if row["kind"] == kind
                      for k in aliases if row.get(k) is not None]
            if values:
                if len(set(values)) != 1:
                    raise ValueError(f"conflicting {kind} observations for {field}")
                out[field] = values[0]
            elif field == "swap_in_bytes" and costs.get("swap_ins") == 0:
                out[field] = 0
    return out


def restore_metrics(points):
    """Recover directly recorded same-trial fields when exporting an earlier run."""
    for point in points:
        for field, (case, _, aliases, _) in SOURCES.items():
            if case != point["case"]:
                continue
            for trial in [*point.get("retries", []), *point["trials"]]:
                metrics = trial["metrics"]
                dest = "cost_" + field
                if dest in metrics:
                    continue
                src = next((k for k in aliases if k in metrics), None)
                if src is not None:
                    metrics[dest] = metrics[src]
                elif field == "swap_in_bytes" and metrics.get("cost_swap_ins") == [0]:
                    metrics[dest] = [0]


def arm_value(point, metric):
    if not point or point["status"] != "PASS":
        return None
    seeds = {}
    for trial in [*point.get("retries", []), *point["trials"]]:
        samples = trial["metrics"].get(metric)
        if not samples:
            return None
        seeds.setdefault(trial["seed"], []).append(median(samples))
    return median(median(values) for values in seeds.values()) if seeds else None


def trace_costs(root, kernel, directory):
    """Match a full and no-context trace on ELF, input, seed and non-warmup trial."""
    rows = []
    for path in sorted(root.glob("*/q1-trace-final/run.json")):
        run = json.loads(path.read_bytes())
        if run["kernel_sha256"] != kernel:
            raise ValueError(f"{path}: trace and Q5 ELF differ")
        pairs = {}
        for trial in run["trials"]:
            if (trial["side"] != "guest" or trial["warmup"] or trial["status"] != "MEASURED"
                    or trial["variant"] not in ("full", "no-context")):
                continue
            key = trial["workload_sha256"], trial["seed"], trial["trial"], trial["size"]
            arms = pairs.setdefault(key, {})
            if trial["variant"] in arms:
                raise ValueError(f"{path}: duplicate {trial['variant']} receipt for {key}")
            arms[trial["variant"]] = trial
        for (workload, seed, trial, size), arms in sorted(pairs.items()):
            if set(arms) != {"full", "no-context"}:
                continue
            measures = {}
            for which, arm in arms.items():
                source = path.parent/arm["directory"]/"guest-summary.json"
                raw = source.read_bytes()
                values = json.loads(raw)
                if values["effective"]["agentos.context_sharing"] != int(which == "full"):
                    raise ValueError(f"{source}: wrong context switch")
                measures[which] = (values, str(source.relative_to(root)), hashlib.sha256(raw).hexdigest())
            for metric, keys in (("context_build_ns", ("context_create_ns", "context_build_ns")),
                                 ("guest_peak_bytes", ("guest_peak_bytes",))):
                full, off = measures["full"], measures["no-context"]
                def value(receipt):
                    return next((integer(receipt[0][k], k) for k in keys if receipt[0].get(k) is not None), None)
                a, b = value(full), value(off)
                rows.append(dict(batch=path.parents[1].name, size=size, seed=seed, trial=trial, metric=metric,
                                 full=a, disabled=b, delta=b-a if None not in (a,b) else None,
                                 input_sha256=workload, kernel_sha256=kernel, full_source=full[1],
                                 full_sha256=full[2], disabled_source=off[1], disabled_sha256=off[2]))
    fields = ("batch","size","seed","trial","metric","full","disabled","delta","input_sha256","kernel_sha256",
              "full_source","full_sha256","disabled_source","disabled_sha256")
    csv_file(directory/"q5-trace-costs.csv", fields, rows)
    return rows
