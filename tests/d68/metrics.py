"""D68 measurements and the paired decision registered in Q387."""

from collections import Counter
from math import ceil
from statistics import median


RULES = {
    "decision": "Q387",
    "congested_gain": 0.20,
    "uncongested_absolute_change": 0.05,
    "cost_ratio": 1.10,
    "cost_allowance_ns_per_job": 1000,
    "retention": "D38: retain every scheduled arm and report failures and noise",
}


def percentiles(values):
    values = sorted(values)
    if not values:
        raise ValueError("missing latency observations")
    return {key: values[ceil(q * len(values)) - 1] for key, q in (("p50", .50), ("p99", .99), ("max", 1))}


def occupancy(samples, start, end, cores):
    ordered = sorted(samples, key=lambda row: row[0])
    if not ordered or any(n < 0 for _, n in ordered):
        raise ValueError("invalid ready-queue samples")
    durations, counts = Counter(), Counter()
    previous, last_t = 0, start
    for t, count in ordered:
        t = min(max(t, start), end)
        durations[previous] += t - last_t
        counts[count] += 1
        last_t, previous = t, count
    durations[previous] += end - last_t
    return [{"ready": n, "ready_per_vcpu": n / cores, "samples": counts[n], "ns": durations[n],
             "fraction": durations[n] / (end - start)} for n in sorted(durations.keys() | counts.keys())]


def measure(plan, guest, window, enabled):
    cores, load = plan["cores"], plan["load"]
    start, end = guest["start"], guest["end"]
    if guest["cpus"] != cores or guest["initial_ready"] != cores * load or start >= end:
        raise ValueError("wrong CPU count, initial ready population, or guest window")
    waves = range(len(plan["roots"]))
    if any(len(set(roots)) != len(roots) or len(roots) != cores * load for roots in plan["roots"]):
        raise ValueError("planned roots differ from the registered load")
    jobs = {(j["wave"], j["node"]): j for j in guest["jobs"]}
    expected = {(w, i) for w in waves for i in range(plan["nodes"])}
    if jobs.keys() != expected or len(guest["jobs"]) != len(expected):
        raise ValueError("missing, duplicate or unexpected activity")
    if guest["work_checksum"] != plan["iterations"] * (plan["iterations"] + 1) // 2:
        raise ValueError("wrong workload checksum")
    arrivals = guest["arrivals"]
    if len(arrivals) != len(waves) or arrivals != sorted(arrivals):
        raise ValueError("missing or unordered wave admissions")
    wake, chain = [], []
    for w in waves:
        if not start <= arrivals[w] <= min(jobs[w, node]["published"] for node in plan["roots"][w]):
            raise ValueError(f"invalid root arrival for wave {w}")
        for i in range(plan["nodes"]):
            row = jobs[w, i]
            if not start <= row["published"] <= row["entered"] <= row["finished"] <= end:
                raise ValueError(f"impossible timestamps for wave {w}, node {i}")
        for src, dst in plan["edges"]:
            child = jobs[w, dst]
            if child["published"] < jobs[w, src]["finished"]:
                raise ValueError(f"subscriber started from a different publication in wave {w}")
            if src == plan["hub"]:
                wake.append(child["entered"] - child["published"])
        chain.append(jobs[w, plan["tail"]]["finished"] - jobs[w, plan["hub"]]["published"])
    changes = guest.get("subscription_rank_changes")
    if type(changes) is not int or changes < 0:
        raise ValueError("missing or invalid committed scheduler counter")
    valid = changes == 0 if not enabled else (load == 1 or changes > 0)
    label = ("invalid-counter" if not valid else "no-opportunity-control" if enabled and changes == 0
             else "changed-winner" if enabled else "off")
    duration, count = end - start, len(jobs)
    if window["cpu_ns"] < 0 or window["wall_ns"] <= 0:
        raise ValueError("invalid QEMU CPU window")
    return dict(counter_valid=valid, counter_state=label, subscription_rank_changes=changes, jobs=count,
                initial_ready=guest["initial_ready"], wake_ns=percentiles(wake), wake_observations=len(wake),
                chain_ns=percentiles(chain), chain_median_ns=median(chain), chain_by_wave_ns=chain,
                elapsed_ns=duration, jobs_per_second=count * 1e9 / duration, wall_ns_per_job=duration / count,
                qemu_cpu_ns=window["cpu_ns"], cpu_ns_per_job=window["cpu_ns"] / count,
                host_wall_ns=window["wall_ns"], cpu_source=window["source"],
                ready=occupancy(guest["ready"], start, end, cores))


def summarize(pairs, smoke):
    """Per-engine/load paired estimates. One missing/invalid arm prevents a verdict."""
    groups = {}
    for pair in pairs:
        groups.setdefault((pair["engine"], pair["load"]), []).append(pair)
    result = []
    for (engine, load), group in groups.items():
        row = dict(engine=engine, load=load, pairs=len(group))
        result.append(row)
        if any(any(not p["arms"].get(a, {}).get("metrics", {}).get("counter_valid")
                   for a in ("off", "on")) for p in group):
            row["verdict"] = "incomplete-or-invalid"
            continue
        if smoke:
            row["verdict"] = "functional-only"
            continue
        paired = [(p["arms"]["off"]["metrics"], p["arms"]["on"]["metrics"]) for p in group]
        def improvement(series):
            if any(off <= 0 for off, on in series):
                return None
            return median(1 - on / off for off, on in series)
        gains = [improvement([(a["wake_ns"]["p99"], b["wake_ns"]["p99"]) for a,b in paired]),
                 improvement([(a["chain_median_ns"], b["chain_median_ns"]) for a,b in paired])]
        guardrails = {}
        for key in ("wall_ns_per_job", "cpu_ns_per_job"):
            series = [(a[key], b[key]) for a,b in paired]
            gain = improvement(series)
            delta = median(b - a for a,b in series)
            guardrails[key] = dict(relative_gain=gain, delta_ns_per_job=delta,
                                   passed=(gain is not None and 1 - gain <= RULES["cost_ratio"])
                                   or delta <= RULES["cost_allowance_ns_per_job"])
        row.update(wake_p99_paired_gain=gains[0], chain_paired_gain=gains[1], guardrails=guardrails)
        if None in gains:
            row["verdict"] = "undefined-relative-latency"
        elif load == 1:
            stable = all(abs(g) <= RULES["uncongested_absolute_change"] + 1e-12 for g in gains)
            row["verdict"] = "control-stable" if stable else "control-outside-margin"
        elif max(gains) + 1e-12 >= RULES["congested_gain"] and all(v["passed"] for v in guardrails.values()):
            row["verdict"] = "congested-threshold-met"
        else:
            row["verdict"] = "congested-threshold-missed"
    for row in result:
        if not smoke and row["load"] > 1:
            control = next((r for r in result if r["engine"] == row["engine"] and r["load"] == 1), {})
            row["benefit_with_control"] = (control.get("verdict") == "control-stable"
                                            and row["verdict"] == "congested-threshold-met")
    return result
