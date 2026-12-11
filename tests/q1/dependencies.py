"""Join planned replay causes to turn observations on the guest monotonic clock (D45)."""
from collections import Counter
from copy import deepcopy

DEPENDENCY_METRICS = {f"{group}_handoff_{p}_ns": "ns" for group in ("hinted", "unhinted")
                      for p in ("p50", "p99")}
DEPENDENCY_METRICS["dependency_chain_max_ns"] = "ns"


def compress_arrivals(plan, factor):
    if factor == 1:
        return plan
    if plan.get("arrival_scale", 1) != 1:
        raise ValueError("arrival compression requires the original uncompressed plan")
    result = deepcopy(plan)
    result["arrival_scale"] = factor
    result["selection_rule"] = f"synthetic arrival compression x{factor:g} after D37 selection"
    for group in result["groups"].values():
        for table in ("events", "messages", "turns"):
            for row in group[table]:
                if row.get("at_ms") is not None:
                    if table == "turns":
                        row["recorded_at_ms"] = row["at_ms"]
                    row["at_ms"] = int(row["at_ms"] / factor)
    for copy in result["copies"]:
        copy["offset_ms"] = int(copy["offset_ms"] / factor)
    return result


def cap_tool_durations(plan, cap_ms):
    """Bound known tool waits after window selection, retaining the original input."""
    if cap_ms is None:
        return plan
    if type(cap_ms) is not int or cap_ms < 0:
        raise ValueError("tool duration cap must be a nonnegative integer in ms")
    if "tool_cap_ms" in plan:
        if plan["tool_cap_ms"] == cap_ms:
            return plan
        raise ValueError("use the uncapped input to change the tool duration cap")
    result = deepcopy(plan)
    result["tool_cap_ms"] = cap_ms
    for group in result["groups"].values():
        for turn in group["turns"]:
            for phase in turn["phases"]:
                if phase["kind"] == "tool" and phase.get("duration_ms") is not None:
                    phase["duration_ms"] = min(phase["duration_ms"], cap_ms)
    return result


def planned_links(plan):
    """Trace replay gives a step priority over a direct message trigger."""
    copies = plan["copies"]
    messages, causes, turns = {}, {}, {}
    for copy in copies:
        instance = copy["instance"]
        group = plan["groups"][copy["template"]]
        for m in group["messages"]:
            messages[instance, m["message_id"]] = m.get("sender_turn_id")
        events = {e["event_id"]: e.get("cause_turn_id") for e in group["events"]}
        for step in group["steps"]:
            causes[instance, step["step_id"]] = events.get(step["event_id"])
        for turn in group["turns"]:
            key = instance, turn["turn_id"]
            if key in turns:
                raise ValueError(f"duplicate planned turn {key}")
            turns[key] = turn
    links = {}
    for key, turn in turns.items():
        instance = key[0]
        step = turn.get("trigger_step_id")
        cause = causes.get((instance, step)) if step else messages.get((instance, turn.get("trigger_message_id")))
        parent = cause or turn.get("parent_turn_id")
        links[key] = ((instance, parent) if parent else None, "hinted" if cause else "unhinted")
    return links


def unique_rows(rows):
    result = {}
    for row in rows:
        key = (row["instance"], row["turn_id"])
        result[key] = None if key in result else row
    return result


def chain_roots(links):
    """Resolve each unique predecessor once, including broken chains and cycles."""
    roots = {}
    for node in links:
        trail = set()
        current = node
        root = None
        while current in links and current not in trail:
            if current in roots:
                root = roots[current]
                break
            trail.add(current)
            parent = links[current][0]
            if parent is None:
                root = current
                break
            current = parent
        roots.update(dict.fromkeys(trail, root))
    return roots


def observe(plan, wakes, finished):
    from q1.metrics import percentile
    links = planned_links(plan)
    entries, exits = unique_rows(wakes), unique_rows(finished)
    counts = Counter()
    times = {}
    for key in links:
        start, end = entries.get(key) or {}, exits.get(key) or {}
        stamps = (end.get("delivered"), start.get("elapsed_ns"), end.get("finished"))
        if any(type(x) is not int or x < 0 for x in stamps) or stamps[0] + stamps[1] > stamps[2]:
            counts["missing_or_invalid_timestamps"] += 1
            continue
        times[key] = (stamps[0] + stamps[1], stamps[2])
    roots = chain_roots(links)
    parents = {parent for parent, _ in links.values() if parent is not None}
    delays = {"hinted": [], "unhinted": []}
    chains, rows = [], []
    for key, (parent, group) in links.items():
        row = dict(instance=key[0], turn_id=key[1], predecessor=parent[1] if parent else None,
                   cohort=group, handoff_ns=None, chain_ns=None)
        if parent is None:
            counts["no_predecessor"] += 1
        elif parent not in links:
            counts["predecessor_outside_plan"] += 1
        elif key in times and parent in times:
            gap = times[key][0] - times[parent][1]
            row["handoff_ns"] = gap
            delays[group].append(gap)
            counts[group + "_overlap"] += int(gap < 0)
        root = roots[key]
        if parent and root is None:
            counts["unresolved_chain_turns"] += 1
        if parent and key not in parents and key in times and root in times:
            row["chain_root"] = root[1]
            row["chain_ns"] = times[key][1] - times[root][0]
            chains.append(row["chain_ns"])
        rows.append(row)
    metrics = {"dependency_chain_max_ns": max(chains, default=None)}
    for group, values in delays.items():
        counts[group + "_handoffs"] = len(values)
        for label, q in (("p50", .50), ("p99", .99)):
            metrics[f"{group}_handoff_{label}_ns"] = percentile(values, q) if values else None
    counts["chains"] = len(chains)
    missing = []
    if counts["missing_or_invalid_timestamps"]:
        missing.append("missing, duplicate or invalid wake.elapsed_ns / agent.finished.{delivered,finished}")
        metrics = dict.fromkeys(metrics)
    if not chains:
        missing.append("no completed dependency chain with both endpoints")
    for group, values in delays.items():
        if not values:
            missing.append(f"no observed {group} predecessor completion and receiver entry")
    return metrics, dict(counts=counts, missing=missing, turns=rows)
