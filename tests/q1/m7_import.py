"""Read signed experiment exports without changing the source directories."""
import json
import re
import statistics
from collections import Counter, defaultdict
from pathlib import Path

from benchmarks.artifacts import csv_rows
from q1.terminalbench import SUITE


def load_json(path):
    return json.loads(path.read_bytes())


def number(value):
    if value in ("", None, "NA", "N/A"):
        return None
    try:
        return int(value)
    except ValueError:
        return float(value)


TRACE_METRICS = {
    "elapsed_ns": ("wall_ns", "ns"), "completed_turns_per_s": ("throughput_per_s", "turns/s"),
    "model_ns": ("guest_model_ns", "ns"), "tool_ns": ("guest_tool_ns", "ns"),
    "system_ns": ("guest_system_ns", "ns"), "wake_p99_ns": ("wake_p99_ns", "ns"),
    "turn_system_p99_ns": ("turn_system_p99_ns", "ns"),
    "qemu_cpu_ns": ("cpu_ns", "CPU ns"), "qemu_peak_rss_bytes": ("peak_rss_bytes", "bytes"),
    "wire_calls": ("calls", "requests"), "verified_input_tokens": ("verified_input_tokens", "tokens"),
    "verified_output_tokens": ("verified_output_tokens", "tokens"), "missing_usage": ("missing_usage", "segments"),
    "model_placeholder_ns": ("guest_placeholder_model_ns", "ns"),
    "steal_adjusted_elapsed_ns": ("adjusted_wall_ns", "ns"),
}
SWITCH_METRICS = {
    "turn_system_p99_ns": ("turn_system_p99_ns","ns"),
    "elapsed_ns": ("wall_ns", "ns"), "model_ns": ("model_wait_ns", "ns"),
    "wake_p99_ns": ("wake_p99_ns", "ns"), "dependency_hints": ("dependency_hints", "hints"),
    "copied_bytes": ("copied_bytes", "bytes"), "context_create_ns": ("context_build_ns", "ns"),
    "request_connections": ("connections", "connections"), "guest_peak_bytes": ("guest_peak_bytes", "bytes"),
    "false_wakes": ("invalid_wakes", "wakes"), "first_token_p50_ns": ("first_token_p50_ns", "ns"),
}


def trace_tables(report, root):
    scale, summary, samples, audit, pairs = [root/(name+".csv") for name in
        ("scale", "summary", "samples", "audit", "paired-differences")]
    signed = {(r["agents"], r["kernel"]): r for r in csv_rows(scale)}
    runs = csv_rows(samples)
    checks = {(r["agents"], r["variant"], r["kernel"], r["plan"], r["directory"]): r for r in csv_rows(audit)}
    for (size, kernel), point in signed.items():
        cohort = [r for r in runs if (r["agents"], r["kernel_sha256"], r["variant"]) == (size, kernel, "full")
                  and r["finished"] == r["passed"] == "True"]
        if len(cohort) != int(point["trials"]):
            raise ValueError(f"{scale}: {size} has {len(cohort)} completed samples, expected {point['trials']}")
        for row in cohort:
            directory = Path(row["directory"]).relative_to(root.parent).as_posix()
            check = checks[size, "full", kernel, row["plan_sha256"], directory]
            if check["verified"] != "True" or check["finished"] != "True":
                raise ValueError(f"{audit}: missing verified completion for {directory}")
        dims = ("trace", size, "guest", "formal kernel="+kernel)
        reason = f"{len(cohort)} completed trials; disturbed={point['disturbed']}, unknown={point['unknown']}"
        report.put(0, dims, "formal_trials", len(cohort), "trials", paths=[scale,samples,audit], reason=reason)
        partition = ("partition_wall_ns", "model_ns", "tool_exclusive_ns", "system_ns")
        wall, model, tool, system = (int(point[k]) for k in partition)
        if wall != model + tool + system:
            raise ValueError(f"{scale}: time partition does not sum to wall for {size}")
        for metric, value in zip(partition, (wall,model,tool,system), strict=True):
            report.put(0, dims, metric, value, "ns", stat="representative trial",
                       reason=point["partition_trial"]+"; model first, tool exclusive, remaining system", paths=[scale])
    for row in csv_rows(summary):
        if (row["agents"], row["kernel_sha256"]) not in signed or row["variant"] != "full" or row["metric"] not in TRACE_METRICS:
            continue
        metric, unit = TRACE_METRICS[row["metric"]]
        dims = ("trace", row["agents"], "guest", "formal kernel="+row["kernel_sha256"])
        for field, stat in (("median","median"), ("sample_sd","sample SD")):
            value = number(row[field]) if int(row["observations"]) else None
            report.put(0, dims, metric, value, unit, stat=stat, paths=[summary],
                       reason=f"{row['observations']}/{row['trials']} measured; plan={row['plan_sha256']}")
    for row in csv_rows(pairs):
        if row["metric"] not in SWITCH_METRICS:
            continue
        metric, unit = SWITCH_METRICS[row["metric"]]
        condition = f"{row['variant']} plan={row['plan']} kernel={row['kernel']}"
        dims = ("trace", row["load"], "guest", condition)
        why = f"{row['observations']}/{row['pairs']} pairs; disturbed={row['disturbed_pairs']}; disabled minus full"
        for field, stat in (("median_full","full median"), ("median_disabled","disabled median"),
                            ("median_paired_difference","paired delta"), ("sample_sd_paired_difference","paired sample SD")):
            report.put(2, dims, metric, number(row[field]) if int(row["observations"]) else None, unit,
                       stat=stat, paths=[pairs], reason=why)


STAGE_METRICS = {
    "wall_s": ("wall_ns", 10**9, "ns"), "tasks_s": ("throughput_per_s", 1, "tasks/s"),
    "p99_s": ("latency_p99_ns", 10**9, "ns"), "host_rss_mib": ("peak_rss_bytes", 2**20, "bytes"),
    "adjusted_wall_s": ("adjusted_wall_ns", 10**9, "ns"),
    **{k+"_s": ("mean_task_"+k+"_ns", 10**9, "ns/task") for k in
       ("model","ready","stream","env_linux","gateway_harness")},
}


def count_checks(check, label):
    return sum(map(int, re.findall(r"(\d+) "+label+r"\b", check)))


def terminal_tables(report, root):
    summary, stages = root/"d38/summary.json", root/"d38/stages.json"
    attempts = [r for r in load_json(stages) if not r["warmup"]]
    for size, data in load_json(summary).items():
        rounds = data["rounds"]
        dims = ("tasks", size, "guest", "D38 original four fixed-tool-calls / delay=none")
        selected = [r for r in attempts if r["size"] == int(size)]
        tasks = [t for r in selected for t in r["tasks"]]
        if ({t["task"] for t in tasks} != set(SUITE) or len(tasks) != sum(r["completed"] for r in rounds)
                or sum(t["passed"] for t in tasks) != sum(r["passed"] for r in rounds)):
            raise ValueError(f"{stages}: task/round totals disagree at size {size}")
        reason = f"{len(rounds)} formal rounds; all submissions including failed checks; warmups excluded"
        report.put(0,dims,"original_tasks",len({t["task"] for t in tasks}),"distinct tasks",paths=[stages],reason=reason)
        for field, (metric, factor, unit) in STAGE_METRICS.items():
            for key in ("median", "mad"):
                value = (data["stats"][field] or {}).get(key)
                report.put(0, dims, metric, value*factor if value is not None else None, unit,
                           stat=key, paths=[summary], reason=reason if value is not None else "same-window vCPU counters unavailable")
        cpus = [(r["metrics"]["host_user_s"]+r["metrics"]["host_system_s"])*10**9 for r in rounds]
        totals = defaultdict(int)
        for stage in selected:
            totals[stage["trial_index"]] += sum(t["completed_model_calls"] for t in stage["tasks"])
        for metric, values, unit in (("cpu_ns",cpus,"CPU ns"), ("calls",list(totals.values()),"completed calls")):
            report.put(0, dims, metric, statistics.median(values), unit, stat="median", paths=[summary,stages], reason=reason)
        for metric, value in (("submitted",len(tasks)), ("first_passed",sum(t["passed"] for t in tasks)),
                              ("assertions_passed",sum(count_checks(t["check"],"passed") for t in tasks)),
                              ("assertions_failed",sum(count_checks(t["check"],"failed") for t in tasks))):
            report.put(1, dims, metric, value, "count", paths=[summary,stages], reason=reason)
    for path in sorted((root/"diagnostic-128").glob("*/128-*/gateway-answers/report.json")):
        data = load_json(path)
        for metric in ("completed","identical","first_passed","rechecked","after_recheck_passed","unstable_checks"):
            report.put(1, ("tasks",128,"guest","D41 diagnostic "+path.parents[2].name), metric, data[metric], "answers",
                       reason="separate diagnostic; historical D38 failure has no archived answer", paths=[path])
        report.put(1, ("tasks",128,"guest","D41 diagnostic "+path.parents[2].name), "assertions_passed",
                   sum(count_checks(a["first_check"]["output"],"passed") for a in data["answers"]),
                   "assertions", reason="unchanged original check", paths=[path])


def cohort_tables(report, root):
    manifest, batches, sessions = (root/p for p in ("summary.json","batches.csv","sessions.csv"))
    if load_json(manifest).get("schema") != "agent-os.linux-cli-cohort.v1":
        raise ValueError(f"{manifest}: unsupported Linux cohort schema")
    groups = defaultdict(dict)
    def key(r):
        return tuple(r[k] for k in ("requested","cli","scheduler","interpreter","task"))
    for row in csv_rows(sessions):
        group = groups[key(row)]
        if row["session"] in group:
            raise ValueError(f"{sessions}: duplicate session {key(row)} {row['session']}")
        group[row["session"]] = row
    rows = csv_rows(batches)
    if Counter(key(r) for r in rows) != Counter({k:1 for k in groups}):
        raise ValueError(f"{batches}: batch/session keys disagree")
    baselines = {(r["requested"],r["cli"],r["task"]): r for r in rows
                 if (r["scheduler"],r["interpreter"]) == ("off","default")}
    for row in rows:
        size, cli, scheduler, interpreter, task = key(row)
        group = list(groups[key(row)].values())
        if sum(r["passed"]=="True" for r in group) != int(row["checked"]) or len(group) != int(row["checked"])+int(row["failed"]):
            raise ValueError(f"{batches}: session outcomes disagree for {key(row)}")
        dims = ("linux-cohort",size,cli,f"{task} scheduler={scheduler} interpreter={interpreter} fixed-tool-calls")
        why = "single batch per cell; checked throughput includes rendezvous; task="+task
        for col, unit in (("checked_per_s","checks/s"),("window_ns","ns"),("wall_p99_ns","ns"),
                          ("model_wait_p50_ns","ns/session"),("other_p50_ns","ns/session"),("observed_concurrency","sessions"),
                          ("host_cpu_ns","CPU ns"),("host_peak_rss_bytes","bytes")):
            report.put(0,dims,col,number(row[col]),unit,reason=why,paths=[batches])
        report.put(0,dims,"calls",sum(int(s["model_requests"]) for s in group),"requests",reason=why,paths=[sessions])
        for col in ("checked","failed"):
            report.put(1,dims,col,int(row[col]),"sessions",reason=why,paths=[batches,sessions])
        base = baselines.get((size,cli,task))
        for col, unit in (("window_ns","ns"),("checked_per_s","checks/s"),("wall_p99_ns","ns"),("host_cpu_ns","CPU ns")):
            here = number(row[col])
            ref = number(base[col]) if base else None
            report.put(4,dims,col,here-ref if ref is not None and here is not None else None,unit,
                       stat="batch difference",reason="difference from same CLI/task/size with both switches off",paths=[batches])


def ingest(report, root):
    if (root/"run.json").is_file() and (root/"ablation.csv").is_file():
        trace_pairs(report,root)
    elif (root/"scale.csv").is_file():
        trace_tables(report, root)
    elif (root/"d38/summary.json").is_file():
        terminal_tables(report, root)
    elif (root/"batches.csv").is_file():
        cohort_tables(report, root)
    else:
        raise ValueError(f"{root}: expected trace scale.csv, d38/summary.json or Linux cohort batches.csv")


def trace_pairs(report, root):
    """Re-export paired trace statistics from a standalone or nested Q1 batch."""
    from q1.m7_report import ABLATION, D44, LEGACY_TRANSPORT
    pairs = root/"ablation.csv"
    if not pairs.is_file():
        return
    run = load_json(root/"run.json")
    eligible = {(str(t["size"]),t.get("workload_sha256")):t for t in run["trials"]
                if t.get("model_source")=="trace-fixture" and not t.get("warmup")}
    marker = run.get("host",{}).get("provider_tcp_nodelay")
    report.trial_transport[pairs] = D44 if marker is True else LEGACY_TRANSPORT
    for row in csv_rows(pairs):
        ref = eligible.get((row["size"],row.get("workload_sha256")))
        mode, metric = row["variant"],row["metric"]
        if not ref or metric not in ({"wall_ns":"ns"} | ABLATION.get(mode,{})) or "paired_sd" not in row:
            continue
        factor = float(row["arrival_scale"] or 1)
        recorded = factor==1 and bool(ref.get("window")) and ref.get("trace_source")!="synthetic"
        timing = "D37" if recorded else f"synthetic-x{factor:g}" if factor!=1 or ref.get("trace_source")=="synthetic" else "supplied"
        kernel = run.get("kernel_sha256")
        condition = f"{mode} plan={row['workload_sha256']} kernel={kernel or 'unknown'} timing={timing}"
        dims = ("trace",row["size"],"guest",condition)
        unit = ABLATION.get(mode,{}).get(metric,"ns")
        count, total = int(row["pairs"]),int(row["attempts"])
        reason = f"{count}/{total} pairs; disabled minus full; {timing}"
        status = "MEASURED" if kernel and count==total and count else "PENDING"
        for field,stat in (("median_full","full median"),("median_disabled","disabled median"),
                           ("median_delta","paired delta"),("paired_sd","paired sample SD")):
            report.put(2,dims,metric,number(row[field]),unit,stat=stat,status=status,
                       reason=reason,paths=[pairs],cmd=run["command"])
