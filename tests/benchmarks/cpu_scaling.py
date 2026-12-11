"""Rates over the same guest interval, paired CPU baselines and per-trial placement."""
from collections import Counter

from .coordination import BASE, coordination
from .core import Experiment, integer, require, stats, sweep


def experiment():
    workload = BASE | {"agents": 128, "rate": 1_000_000, "capacity": 1, "lock_profile": 1}
    return Experiment("q2-cpus", "bench-q2", sweep("cpus", (1, 2, 4, 8), **workload), analyze)


def analyze(records, params, seed):
    metrics = coordination(records, params, seed)
    windows = {r["group"]: r for r in records if r["kind"] == "service-window"}
    published = {r["group"]: r["time_ns"] for r in records if r["kind"] == "published"}
    observed_wakes = Counter(r["group"] for r in records if r["kind"] == "wake")
    require(len(windows) == sum(r["kind"] == "service-window" for r in records)
            and set(windows) == set(published), "expected one service window per published group")
    events = wakes = 0
    for group, row in windows.items():
        require(row["published"] == params["burst"] and row["wakes"] == observed_wakes[group],
                f"unexpected serviced count in group {group}: {row}")
        events += row["published"]
        wakes += row["wakes"]
    drained = max(published[g] + integer(w["service_ns"], "service duration") for g, w in windows.items())
    span = drained - published[0]
    require(span > 0, "first publication to final drain has zero duration")
    metrics.update(events_per_s=1e9 * events / span, wakes_per_s=1e9 * wakes / span, drain_span_ns=span)
    if "dispatch" in params:
        metrics.update(dispatch_metrics(records, params["dispatch"], params["cpus"]))
    layers = {}
    for row in records:
        if row["kind"] != "lock-profile":
            continue
        phase, layer = row["phase"], row["layer"]
        require(phase in ("publish", "drain") and layer not in layers.setdefault(phase, set()),
                f"unexpected or duplicate lock profile {phase}/{layer}")
        layers[phase].add(layer)
        for field in ("calls", "overlap", "handoffs", "wait_ns", "held_ns"):
            metrics[f"lock_{phase}_{layer}_{field}"] = integer(row[field], field)
    require(layers.get("publish") and layers["publish"] == layers.get("drain"),
            "expected matching publish and drain lock layers")
    return metrics


def dispatch_metrics(records, entry, cpus):
    rows = [r for r in records if r["kind"] == "receiver-dispatch"]
    require(len(rows) == 1 and rows[0]["entry"] == entry, f"guest did not confirm {entry} dispatch")
    if entry == "oneshot":
        return {}
    row = rows[0]
    carriers = row["carriers"]
    require([c["lane"] for c in carriers] == list(range(min(cpus, 16))), "incomplete receiver lanes")
    jobs = [integer(c["jobs"], "carrier jobs") for c in carriers]
    require(all((c["cpu"] is None and not n) or
                (type(c["cpu"]) is int and 0 <= c["cpu"] < cpus) for c, n in zip(carriers, jobs)),
            "invalid receiver carrier CPU")
    require(0 < sum(jobs) == row["submitted"] == row["completed"], "unbalanced receiver submissions")
    return {"receiver_jobs": sum(jobs), "receiver_cpus": len({c["cpu"] for c, n in zip(carriers, jobs) if n})}


def base_record(metrics, line):
    _, phase, key, *values = line.split()
    fields = ["ns"] if key == "wall" else ["calls", "ns"]
    for field, value in zip(fields, values, strict=True):
        name = f"base_{phase}_{key}_{field}"
        require(name not in metrics, f"duplicate base profile {name}")
        metrics[name] = integer(value, name)


def placement(payload, cpus):
    tids = payload["vcpus"]
    require(len(tids) == cpus and len(set(tids)) == cpus, "vCPU thread count differs from requested SMP")
    return {k: payload[k] for k in ("requested", "assigned", "fallback", "vcpus", "prealloc")} | {
        "first_host_cpu": [payload["first"].get(str(t), {}).get("cpu") for t in tids],
        "last_host_cpu": [payload["last"].get(str(t), {}).get("cpu") for t in tids],
    }


def table(points):
    rows = []
    baselines = {}
    for p in points:
        if p["experiment"] != "q2-cpus" or p["status"] != "PASS":
            continue
        for scope in ("all", "clean"):
            trials = p.get("retries", []) + p["trials"]
            if scope == "clean":
                trials = [t for t in trials if t["quality"]["status"] == "clean"]
            row = dict(cpus=p["params"]["cpus"], medium=p["medium"], allocation=p["allocation"],
                       scope=scope, trials=len(trials), placement=[t.get("placement") for t in trials])
            for name in ("events_per_s", "wakes_per_s", "wake_latency_ns"):
                values = [v for t in trials for v in t["metrics"][name]]
                distribution = stats(values) if values else {}
                if name == "wake_latency_ns":
                    row["wake_median_ns"] = distribution.get("median")
                    row["wake_p99_ns"] = distribution.get("p99")
                else:
                    row[name] = distribution.get("median")
            if row["cpus"] == 1:
                baselines[scope, p["medium"], p["allocation"]] = row["wakes_per_s"]
            rows.append(row)
    for row in rows:
        one = baselines.get((row["scope"], row["medium"], row["allocation"]))
        row["efficiency_vs_1cpu"] = row["wakes_per_s"] / (one * row["cpus"]) if one and row["trials"] else None
    return rows
