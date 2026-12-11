"""Build a readable run summary and compare measurements under matching conditions."""
import csv
import json
from collections import Counter, defaultdict
from pathlib import Path

from .host_state import LIMITS

BASELINE_COLUMNS = ["experiment", "params", "medium", "allocation", "metric", "scope", "status", "reason",
                    "current_trials", "baseline_trials", "current_median", "baseline_median", "delta", "delta_pct"]


def workload(row):
    return row["experiment"], json.dumps(row["params"], sort_keys=True)


def point_key(row):
    return (*workload(row), row.get("medium"), row.get("allocation"))


def baseline_path(explicit, output, points, media, sparse):
    if explicit is not None:
        path = explicit / "run.json" if explicit.is_dir() else explicit
        if not path.is_file():
            raise ValueError(f"missing baseline run.json: {path}")
        return path.resolve()
    wanted = {(s.name, json.dumps(p, sort_keys=True)) for s, p in points}
    allocation = "sparse" if sparse else "full"
    fallback = None
    for path in sorted(output.glob("*/run.json"), reverse=True):
        table = path.with_name("summary.csv")
        if path.parent.name.startswith(".") or not table.is_file():
            continue
        with table.open() as stream:
            for row in csv.DictReader(stream):
                if (row["experiment"], json.dumps(json.loads(row["params"]), sort_keys=True)) in wanted:
                    if row.get("medium") in media and row.get("allocation") == allocation:
                        return path.resolve()
                    if fallback is None:
                        fallback = path.resolve()
    return fallback


def conditions(report, point):
    host, settings = report.get("host", {}), report.get("settings", {})
    result = {k: host.get(k) for k in ("hostname", "cpu_model", "linux_release", "allowed_cpus", "ram_bytes")}
    result.update({k: settings.get(k) for k in ("warmup", "seed")})
    trials = [*point.get("retries", []), *point["trials"]]
    for k in ("filesystem", "source"):
        result[k] = sorted({t.get("storage", {}).get(k, "") for t in trials})
    if trials and trials[0].get("channel") != "host":
        result.update({k: settings.get(k) for k in ("disk_mib", "trace_mib")})
        result["smp"] = point["params"].get("cpus", settings.get("smp"))
        for k in ("accel", "memory_arg"):
            result[k] = sorted({t.get("qemu", {}).get(k) or "" for t in trials})
        result["channel"] = sorted({t.get("channel", "") for t in trials})
    if point["case"] == "q3-model":
        result.update({k: settings.get(k) for k in ("first_token_ms", "token_interval_ms")})
    return result


def comparison_rows(current, base):
    old_points = {point_key(p): p for p in base["points"] if p["status"] == "PASS"}
    old_work = {workload(p) for p in base["points"]}
    current_points = {point_key(p): p for p in current["points"]}
    old_rows = {}
    for r in [*base["summary"], *base.get("dispersion", [])]:
        old_rows[point_key(r), r["metric"], r.get("scope", "selected")] = r
    reasons = {}
    for key, p in current_points.items():
        if key not in old_points:
            reasons[key] = "medium, allocation or point status differs" if workload(p) in old_work else "no matching workload"
            continue
        a, b = conditions(current, p), conditions(base, old_points[key])
        reasons[key] = ", ".join(k for k in a if a[k] != b.get(k) or a[k] is None or a[k] == [""])
    tunables = ["max_" + k for k in LIMITS]
    quality_diff = [k for k in tunables if current["settings"].get(k) != base["settings"].get(k)]
    rows = []
    for r in [*current["summary"], *(r for r in current["dispersion"] if r["scope"] == "clean")]:
        key, scope = point_key(r), r["scope"]
        old = old_rows.get((key, r["metric"], scope))
        reason = reasons[key]
        if not reason and scope == "clean" and quality_diff:
            reason = ", ".join(quality_diff)
        if not reason and (old is None or r["median"] is None or old["median"] is None):
            reason = "no comparable samples"
        result = {k: r[k] for k in ("experiment", "params", "medium", "allocation", "metric", "scope")}
        result.update(current_trials=r["trials"], baseline_trials=old["trials"] if old else None,
                      current_median=r["median"], baseline_median=old["median"] if old else None,
                      status="unmatched" if reason else "matched", reason=reason, delta=None, delta_pct=None)
        if not reason:
            result["delta"] = r["median"] - old["median"]
            if old["median"]:
                result["delta_pct"] = 100 * result["delta"] / abs(old["median"])
        rows.append(result)
    return rows


def attach_baseline(report, path):
    report["baseline"] = None
    report["baseline_comparison"] = []
    if path:
        base = json.loads(path.read_text())
        if not isinstance(base, dict) or not {"points", "summary", "settings", "host"} <= base.keys():
            raise ValueError(f"invalid benchmark baseline: {path}")
        report["baseline"] = {"path": str(path), "kernel_commit": base["host"].get("kernel_commit"),
                              "started_utc": base["host"].get("started_utc")}
        report["baseline_comparison"] = comparison_rows(report, base)


def fmt(value):
    return "—" if value is None else format(value, ".6g")


def markdown(report):
    host = report["host"]
    status = Counter(p["status"] for p in report["points"])
    lines = ["# M5 基准运行汇总", "", f'内核提交 `{host["kernel_commit"]}`，宿主 `{host["hostname"]}`，'
             f'{host["cpu_model"]}，可用 CPU {host["allowed_cpus"]}，内存 {host["ram_bytes"]} 字节，'
             f'Linux {host["linux_release"]}。开始于 {host["started_utc"]}。', "",
             "```sh", report["command"], "```", "",
             "参数点状态　" + "，".join(f"{k} {v}" for k, v in sorted(status.items())) + "。", ""]
    base = report["baseline"]
    if base:
        matched = sum(r["status"] == "matched" for r in report["baseline_comparison"])
        lines.append(f'历史基线 `{base["path"]}`，提交 `{base["kernel_commit"]}`。共有 {matched} 项指标与样本范围可比。')
    else:
        lines.append("本次没有匹配工作负载的历史基线。可用 --baseline 指定结果目录。")
    lines += ["", "## 宿主条件", "", "| 介质与文件系统 | 分配方式 | 后端 | 正式尝试 | clean / disturbed / unknown | "
              "前后一分负载范围 | CPU / I/O PSI 峰值 (%) | fdatasync 中位数范围 (ms) | 最忙 vCPU 排队峰值 (%) |",
              "| --- | --- | --- | ---: | --- | --- | --- | --- | ---: |"]
    groups = defaultdict(list)
    for p in report["points"]:
        for t in [*p["trials"], *p["retries"]]:
            if not all(k in t for k in ("storage", "quality", "before", "after")):
                continue
            disk, qemu = t["storage"], t.get("qemu", {})
            backend = f'{qemu["accel"]} / {qemu["memory_arg"]}' if qemu else "Linux"
            groups[(disk["medium"], disk["filesystem"], disk["source"], disk["allocation"], backend)].append(t)
    for (medium, fs, source, alloc, backend), trials in sorted(groups.items()):
        states = [s for t in trials for s in (t["before"], t["after"])]
        loads = [s["loadavg"][0] for s in states]
        syncs = [s["fdatasync"]["median_ns"] / 1e6 for s in states]
        waits = [t["quality"]["observed"]["vcpu_wait_pct"] for t in trials if "vcpu_wait_pct" in t["quality"]["observed"]]
        counts = Counter(t["quality"]["status"] for t in trials)
        pressure = [max((t["quality"]["observed"][k] for t in trials if k in t["quality"]["observed"]), default=None)
                    for k in ("cpu_pressure_pct", "io_pressure_pct")]
        lines.append(f'| {medium} · {fs} · {source} | {alloc} | {backend} | {len(trials)} | '
                     f'{counts["clean"]} / {counts["disturbed"]} / {counts["unknown"]} | {fmt(min(loads))}–{fmt(max(loads))} | '
                     f'{fmt(pressure[0])} / {fmt(pressure[1])} | {fmt(min(syncs))}–{fmt(max(syncs))} | {fmt(max(waits, default=None))} |')
    lines += ["", "## 各参数点", "", "表内计入每个种子的全部正式尝试。CV 是各次试验中位数的样本标准差除以均值绝对值。"
              "下表给出每个参数点的主指标，各指标完整数据见 [summary.csv](summary.csv)。",
              "", "| 实验 | 介质 | 参数 | 状态 | 主指标 | 中位数 | p99 | CV | 较历史基线差值 |",
              "| --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: |"]
    summary = {(point_key(r), r["metric"]): r for r in report["summary"]}
    delta = {(point_key(r), r["metric"]): r["delta"] for r in report["baseline_comparison"] if r["scope"] == "all"}
    for p in report["points"]:
        case = p["case"]
        metric = {"overhead": "instrumentation_ns_per_record", "q4-operations": "cross_call_ns",
                  "q3-model": "first_token_ns"}.get(case, "wake_latency_ns" if case.startswith("q2-") else "workload_ns")
        key = (point_key(p), metric)
        row = summary.get(key, {})
        params = json.dumps(p["params"], sort_keys=True, separators=(",", ":"))
        outcome = p["status"] + (" " + p["reason"].replace("|", "\\|").replace("\n", " ") if "reason" in p else "")
        lines.append(f'| {p["experiment"]} | {p["medium"]} | `{params}` | {outcome} | {metric} | '
                     f'{fmt(row.get("median"))} | {fmt(row.get("p99"))} | {fmt(row.get("trial_cv"))} | {fmt(delta.get(key))} |')
    lines += ["", "全部样本和 clean 样本的离散度见 [dispersion.csv](dispersion.csv)，干扰标记及缺失观测见 [excluded.csv](excluded.csv)。"
              "同次运行的 Linux、消融对照见 [comparisons.csv](comparisons.csv)，历史差值和匹配条件见 [baseline.csv](baseline.csv)。"
              "宿主压力、vCPU 原始计数和逐次数据见 [run.json](run.json)。", ""]
    if "cpu_scaling" in report:
        lines += ["核数扩展的全部、剔除受扰后的吞吐、时延、效率与 vCPU 放置见 [q2-cpus.csv](q2-cpus.csv)。", ""]
    return "\n".join(lines)
