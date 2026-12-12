"""Aggregate measured intervals and concurrent processes on a common host clock."""
import csv
from datetime import datetime
from io import StringIO
import json
from pathlib import Path
import statistics
from benchmarks.core import nearest_rank
from benchmarks.censoring import center, finite, paired_ratio, worst
import math
from q1.dependencies import DEPENDENCY_METRICS


def read(path, default=None):
    return json.loads(path.read_bytes()) if path.is_file() else default


def csv_bytes(rows, fields=None):
    fields = fields or list(dict.fromkeys(k for row in rows for k in row))
    stream = StringIO(newline="")
    writer = csv.DictWriter(stream, fieldnames=fields)
    writer.writeheader()
    writer.writerows(rows)
    return stream.getvalue().encode()


def csv_rows(path, rows, fields=None):
    path.write_bytes(csv_bytes(rows, fields))


def interval_union(rows, first, last):
    if not rows or first is None or last is None:
        return None
    spans = []
    for row in rows:
        a,b = row.get("start_ns"),row.get("end_ns")
        if not isinstance(a,int) or not isinstance(b,int) or b<a:
            return None
        if b>=first and a<=last:
            spans.append((max(first,a),min(last,b)))
    end,total = first,0
    for a,b in sorted(spans):
        total += max(0,b-max(a,end))
        end = max(end,b)
    return total


def percentile(values,q):
    return nearest_rank(sorted(values), q) if values else None


def resources(directories):
    usage = [read(p/"usage.json") for p in directories]
    if not usage or not all(usage):
        return dict(cpu_ns=None,peak_rss_bytes=None)
    cpu = sum(r["user_ns"]+r["system_ns"] for r in usage)
    if len(usage)==1:
        return dict(cpu_ns=cpu,peak_rss_bytes=usage[0]["peak_rss_bytes"])
    changes = []
    for i,path in enumerate(directories):
        series = read(path/"rss.json")
        if not series or series[-1][1]!=0:
            return dict(cpu_ns=cpu,peak_rss_bytes=None)
        changes.extend((at,i,size) for at,size in series)
    peak,total,last = 0,0,{}
    for _,i,size in sorted(changes):
        total += size-last.get(i,0)
        peak = max(peak,total)
        last[i] = size
    return dict(cpu_ns=cpu,peak_rss_bytes=peak)


def qemu_resources(directory):
    """Keep process-lifetime diagnostics separate from the QMP workload window."""
    lifetime = resources([directory])
    out = dict(lifetime_cpu_ns=lifetime["cpu_ns"], lifetime_peak_rss_bytes=lifetime["peak_rss_bytes"],
               cpu_ns=None, peak_rss_bytes=None, host_window_ns=None, initial_rss_bytes=None,
               peak_rss_growth_bytes=None, resource_window="unavailable")
    w = read(directory/"vcpu-window.json", {})
    out.update({k: w.get(k) for k in ("guest_memory_mib", "guest_disk_mib")})
    a, b = w.get("start", {}), w.get("end", {})
    first, last = a.get("qemu"), b.get("qemu")
    if not first or not last or first["start_ticks"] != last["start_ticks"] or not w.get("host_tick_hz"):
        return out
    deltas = [last[k]-first[k] for k in ("user_ticks", "system_ticks")]
    elapsed = b["at_ns"] - a["at_ns"]
    if min(deltas) < 0 or elapsed <= 0:
        raise ValueError("inconsistent QEMU process window")
    peak = None if w.get("rss_error") else w["peak_rss_bytes"]
    out.update(cpu_ns=sum(deltas)*1_000_000_000//w["host_tick_hz"], host_window_ns=elapsed,
               peak_rss_bytes=peak, initial_rss_bytes=first["rss_bytes"], resource_window="workload",
               peak_rss_growth_bytes=peak-first["rss_bytes"] if peak is not None else None)
    return out


def adjusted_window(window, first, last, completed):
    """Subtract mean runnable wait of the same vCPUs between the workload boundaries."""
    if not window or first is None or last is None or last <= first:
        return {}
    before, after = (window.get(k, {}) for k in ("start", "end"))
    a, b = before.get("threads", {}), after.get("threads", {})
    if (not a or a.keys() != b.keys() or len(a) != window.get("expected_cpus")
            or before.get("at_ns", first + 1) > first or after.get("at_ns", last - 1) < last):
        return {}
    deltas = []
    for tid, pair in a.items():
        final = b[tid]
        if not all(isinstance(x, list) and len(x) == 2 and all(type(n) is int for n in x) for x in (pair, final)):
            return {}
        if pair[0] > final[0] or pair[1] > final[1]:
            return {}
        deltas.append((final[0] - pair[0], final[1] - pair[1]))
    if not any(run for run, _ in deltas):
        return {}
    stolen = sum(wait for _, wait in deltas)
    adjusted = last - first - round(stolen / len(a))
    if adjusted <= 0:
        return {}
    return dict(steal_core_ns=stolen, adjusted_wall_ns=adjusted,
                adjusted_throughput_per_s=completed*1e9/adjusted if completed is not None else None)


def trace_clocks(summary, calls, first, last):
    """Keep receiver intervals on the host clock and native partitions on the guest clock."""
    out = {}
    if calls and all(c.get("status") == "complete" and not c.get("extra")
                     and c.get("usage_source") in ("placeholder", "recorded") for c in calls):
        model = interval_union(calls, first, last)
        unknown = [c for c in calls if c["usage_source"] == "placeholder"]
        missing = interval_union(unknown, first, last) if unknown else 0
        if model is not None and missing is not None:
            out.update(wire_model_ns=model, wire_placeholder_model_ns=missing,
                       wire_placeholder_model_fraction=missing/model if model else None)
    for key, prefix in (("wall", "guest_"), ("observed_wall", "observed_guest_")):
        wall = summary.get(key) or {}
        parts = [wall.get(k) for k in ("model_ns", "tool_ns", "system_ns")]
        if not all(type(n) is int and n >= 0 for n in parts) or sum(parts) != summary.get("elapsed_ns"):
            continue
        out[prefix+"wall_ns"] = sum(parts)
        for name, value in zip(("model_ns","tool_ns","system_ns"), parts):
            out[prefix+name] = value
        missing = wall.get("model_placeholder_ns")
        if type(missing) is int and 0 <= missing <= parts[0]:
            out[prefix+"placeholder_model_ns"] = missing
            out[prefix+"placeholder_model_fraction"] = missing/parts[0] if parts[0] else None
    return out


def forward_calls(path,offset,clock_offset):
    if not path or offset is None:
        return None
    calls = []
    with path.open("rb") as log:
        if log.seek(0,2)<offset:
            raise ValueError("dedicated forward log was rotated during trial")
        log.seek(offset)
        for line in log:
            row = json.loads(line)
            start = round(datetime.fromisoformat(row["timestamp"].replace("Z","+00:00")).timestamp()*1e9)-clock_offset
            calls.append(dict(start_ns=start,end_ns=start+round(row["total_ms"]*1e6),
                         **{k:row.get(k) for k in ("input_tokens","output_tokens","first_token_ms","status")}))
    return calls


def metrics(rows,calls,first,last,*,coverage,quality,requested):
    elapsed = last-first if isinstance(last,int) and isinstance(first,int) and last>first else None
    complete = sum(r.get("completed") is True for r in rows)
    passed = sum(r.get("passed") is True for r in rows)
    latencies = [r["elapsed_ns"] for r in rows if r.get("completed") and isinstance(r.get("elapsed_ns"),int)]
    wait = interval_union(calls,first,last) if coverage and calls is not None else None
    if coverage and calls==[] and elapsed:
        wait = 0
    def total(key):
        if calls is not None and all(type(r.get(key)) is int for r in calls):
            return sum(r[key] for r in calls)
    first_tokens = [c["first_output_ns"] if c.get("first_output_ns") is not None else round(c["first_token_ms"]*1e6)
                    for c in calls or [] if c.get("first_output_ns") is not None or c.get("first_token_ms") is not None]
    connections = (len({c["connection_id"] for c in calls})
                   if calls is not None and all(c.get("connection_id") is not None for c in calls) else None)
    return dict(wall_ns=elapsed,model_wait_ns=wait,system_ns=elapsed-wait if wait is not None and elapsed else None,
                first_token_p50_ns=percentile(first_tokens,.5),first_token_samples=len(first_tokens),connections=connections,
                completed=complete,throughput_per_s=complete*1e9/elapsed if elapsed else None,
                latency_p99_ns=percentile(latencies,.99),latency_samples=len(latencies),
                calls=None if calls is None else len(calls),input_tokens=total("input_tokens"),
                output_tokens=total("output_tokens"),passed=passed if quality else None,
                pass_rate=passed/requested if quality and requested else None)


def trace_paths(counts, variant):
    """A selected setting is insufficient without a measured branch or fallback."""
    def positive(k):
        return isinstance(counts.get(k), int) and counts[k] > 0
    wait = (counts.get("subscription_rank_changes") == 0 and positive("scheduler_decisions")
            if variant == "no-wait" else positive("subscription_rank_changes"))
    context = (counts.get("shared_reads") == 0 and positive("copied_bytes")
               if variant == "no-context" else positive("shared_reads"))
    direct = variant == "no-model"
    model = positive("direct_requests" if direct else "model_io_requests") and counts.get(
        "model_io_requests" if direct else "direct_requests") == 0
    return {"wait": wait and counts.get("lost_measurements") == 0, "context": context, "model": model}


def summarize(trials):
    keys = ("wall_ns","model_wait_ns","system_ns","throughput_per_s","latency_p99_ns","cpu_ns","peak_rss_bytes",
            "calls","input_tokens","output_tokens","pass_rate","after_recheck_pass_rate","unstable_checks","reference_compared",
            "reference_equal_count","checker_timing","fixed_answer_errors","scheduler_decisions","peak_wait_edges",
            "interpreter_steps","interpreter_duration_ns","interpreter_workers","interpreter_bytes",
            "adjusted_wall_ns","adjusted_throughput_per_s","wake_p99_ns","owner_queue_p50_ns","owner_queue_p99_ns","system_wake_p50_ns","system_wake_p99_ns","invalid_wakes","copied_bytes","context_build_ns",
            "guest_peak_bytes","turn_system_p99_ns","first_token_p50_ns","connections",*DEPENDENCY_METRICS)
    def group(row):
        return row["side"],row["size"],row["variant"],row.get("model_delay","none")
    def pair(row):
        return row["trial"],row["seed"],tuple(row.get("task_order",())),row.get("workload_sha256"),row.get("arrival_scale",1)
    points = sorted({group(r) for r in trials})
    summary,comparisons = [],[]
    for side,size,variant,delay in points:
        point = [r for r in trials if not r["warmup"] and group(r)==(side,size,variant,delay)]
        rows = [r for r in point if r["status"]=="MEASURED"]
        clock_keys = ("timer_phases", "host_elapsed_ns", "guest_minus_host_ns", "tool_exclusive_ns",
                      "turn_sum_wall_ns", "turn_sum_model_wait_ns", "turn_sum_tool_exclusive_ns",
                      "turn_sum_system_ns", "turn_system_fraction", "turn_max_closure_error_ns")
        backends = {r.get("replay_tool_backend") for r in rows}
        for key in (*keys, *(k for k in clock_keys if any(k in r for r in point))):
            values = [r[key] for r in rows if r.get(key) is not None]
            timeout_count = sum(r["status"] == "TIMEOUT" for r in point)
            penalty = worst(key)
            ranked = values + ([penalty] * timeout_count if penalty is not None else [])
            mean = statistics.mean(values) if values else None
            dev = statistics.stdev(values) if len(values)>1 else None
            summary.append(dict(side=side,size=size,variant=variant,model_delay=delay,scope="all",metric=key,attempts=len(point),
                samples=len(values),timeouts=timeout_count,median=center(ranked),p99=finite(percentile(ranked,.99)),
                stdev=dev if not timeout_count else None,cv=dev/mean if dev is not None and mean and not timeout_count else None))
            if len(backends) == 1 and None not in backends:
                backend, = backends
                summary[-1]["replay_tool_backend"] = backend
                if backend == "timer" and key.startswith("interpreter_"):
                    summary[-1]["applicability"] = "not applicable to timer replay"
            if key == "turn_max_closure_error_ns":
                summary[-1]["maximum"] = max(values, default=None)
            if variant=="full":
                continue
            full = {pair(r):r for r in trials if not r["warmup"] and group(r)==(side,size,"full",delay)}
            matched, censored = [], 0
            for r in point:
                ref = full.get(pair(r))
                if not ref:
                    continue
                values = []
                for arm in (r, ref):
                    if arm["status"] == "TIMEOUT" and penalty is not None:
                        values.append(penalty)
                    elif (arm["status"] == "MEASURED" and arm.get(key) is not None and arm.get("switch_verified")
                          and arm.get("trace_paths", {}).get(variant.removeprefix("no-"), "trace_paths" not in arm)):
                        values.append(arm[key])
                if len(values) == 2:
                    matched.append(values)
                    censored += int(any(arm["status"] == "TIMEOUT" for arm in (r, ref)))
            deltas = [v-b for v,b in matched if not (math.isinf(v) and math.isinf(b))]
            comparisons.append(dict(side=side,size=size,variant=variant,model_delay=delay,scope="all",metric=key,
                                    pairs=len(matched),completed_pairs=len(matched)-censored,timeout_pairs=censored,
                                    attempts=len(point),full_attempts=len(full),median_full=center([b for v,b in matched]),
                                    median_disabled=center([v for v,b in matched]), **paired_ratio(matched, throughput=penalty == 0),
                                    paired_sd=statistics.stdev(deltas) if len(deltas)>1 and all(map(math.isfinite, deltas)) else None,
                                    arrival_scale=point[0].get("arrival_scale",1),workload_sha256=point[0].get("workload_sha256"),
                                    median_delta=center(deltas)))
    return summary,comparisons


def trial_tables(trials):
    flat = [{k:v for k,v in row.items() if not isinstance(v,(dict,list))} for row in trials]
    summary, delta = summarize(trials)
    fields = ["side","size","variant","model_delay","scope","metric","pairs","median_delta",
              "attempts","median_full","median_disabled","paired_sd","arrival_scale","workload_sha256", "full_attempts", "completed_pairs", "timeout_pairs",
              "median_ratio", "ratio_pairs", "ratio_unbounded"]
    return {"trials.csv": csv_bytes(flat), "summary.csv": csv_bytes(summary), "ablation.csv": csv_bytes(delta, fields)}
