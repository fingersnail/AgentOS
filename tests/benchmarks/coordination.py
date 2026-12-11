"""Q2. Generate expected recipients independently of kernel subscription matches."""
from collections import Counter, defaultdict
import hashlib

from .core import Experiment, InvalidObservation, expect_equal, integer, one, require, sweep

BASE = {"agents": 1000, "subscriptions": 2, "rate": 100, "fanout": 8, "events": 24, "burst": 1}


def recipients(agents, fanout, seed, group):
    buckets = (agents + fanout - 1) // fanout
    start = ((seed + group) % buckets) * fanout
    return set(range(start, min(start + fanout, agents)))


def coordination(records, p, seed):
    agents, fanout, groups = p["agents"], p["fanout"], p["events"]
    require(fanout <= agents, "fanout exceeds agent count")
    state = one(records, "sleep")
    require((state["sleeping"], state["registered"]) == (agents, agents * p["subscriptions"]),
            "sleeping population or actual registered subscription count differs")
    metrics = {}
    # Select swap occupancy when reported and object-volume allocation otherwise.
    storage = (("swap", "swap_before_bytes", "swap_after_bytes")
               if "swap_before_bytes" in state or "swap_after_bytes" in state
               else ("volume", "volume_before", "volume_after"))
    for name, before, after in (("ram", "ram_before", "ram_after"), storage):
        delta = integer(state[after], after) - integer(state[before], before)
        require(delta >= 0, "population allocation shrank: " + name)
        metrics[name + "_bytes_per_agent"] = delta / agents
        metrics[name + "_bytes"] = delta
    published, wakes = {}, defaultdict(list)
    for r in records:
        if r["kind"] == "published":
            g = integer(r["group"], "group")
            require(g not in published and r["copies"] == p["burst"], "duplicate group or wrong input burst")
            published[g] = (integer(r["due_ns"], "due"), integer(r["time_ns"], "published"))
        elif r["kind"] == "wake":
            g = integer(r["group"], "group")
            require(g < groups, "wake from unknown cause group")
            wakes[g].append((integer(r["agent"], "agent ordinal"), integer(r["time_ns"], "wake")))
        elif r["kind"] == "mechanisms":
            costs = r.get("costs", {})
            for name in ("dropped_inbox_events", "capacity_cycle_publications",
                         "capacity_cycle_max_excess", "capacity_cycle_steps"):
                if name in costs:
                    metrics[name] = integer(costs[name], name.replace("_", " "))
    require(set(published) == set(range(groups)), "expected all published input groups")
    latency, jitter, false, missed, duplicate, excess = [], [], 0, 0, 0, 0
    details, after_publish = [], []
    for g in range(groups):
        due, sent = published[g]
        require(due == published[0][0] + g * 1_000_000_000 // p["rate"], "offered arrival schedule differs")
        require(sent >= due and (g == 0 or sent >= published[g - 1][1]), "event published early or out of order")
        jitter.append(sent - due)
        wanted = recipients(agents, fanout, seed, g)
        actual = Counter(agent for agent, _ in wakes[g])
        extra, absent = actual.keys() - wanted, wanted - actual.keys()
        false += sum(actual[x] for x in extra)
        missed += len(absent)
        duplicate += sum(n - 1 for n in actual.values())
        excess_agents = {a: n for a, n in actual.items() if n > p["burst"]}
        excess += sum(n - p["burst"] for n in excess_agents.values())
        if extra or absent or excess_agents:
            details.append((g, sorted(extra), sorted(absent), excess_agents))
        first = {}
        for a, t in wakes[g]:
            require(t >= sent, f"wake for {a} precedes publish of {g}")
            if a in wanted:
                first[a] = min(first.get(a, t), t)
        latency.extend(t - due for t in first.values())
        after_publish.extend(t - sent for t in first.values())
    metrics.update(false_wakes=false, missed_wakes=missed, duplicate_wakes=duplicate, excess_wakes=excess,
                   publish_lateness_ns=jitter, offered_groups_hz=p["rate"])
    if groups > 1:
        span = published[groups - 1][1] - published[0][1]
        require(span > 0, "arrival span is zero")
        scheduled = published[groups - 1][0] - published[0][0]
        metrics["actual_events_hz"] = (groups - 1) * p["burst"] * 1e9 / span
        metrics["offered_events_hz"] = p["rate"] * p["burst"]
        metrics["achieved_rate_fraction"] = scheduled / span
        metrics["below_offered_rate"] = int(span > scheduled)
    if latency:
        metrics["wake_latency_ns"] = latency
        metrics["publish_to_wake_ns"] = after_publish
    if false or missed or excess:
        raise InvalidObservation(f"false={false}, missed={missed}, duplicates={duplicate}, excess={excess}; "
                                 f"groups {details[:4]}", metrics)
    return metrics


def pressure(records, p, seed):
    metrics = coordination(records, p, seed)
    state = one(records, "pressure")
    agents, size = p["agents"], p["working_bytes"]
    receivers = set()
    for g in range(p["events"]):
        receivers.update(recipients(agents, p["fanout"], seed, g))
    candidates = agents * p["evict_percent"] // 100
    first = min(recipients(agents, p["fanout"], seed, 0))
    require((state["working_set_bytes"], state["first_candidate"], state["candidate_count"]) ==
            (agents * size, first, candidates), "pressure working set or eligible population differs")
    content = hashlib.sha256()
    blocks = {}
    for agent in sorted(receivers):
        fill = (agent + seed) % 256
        if fill not in blocks:
            blocks[fill] = hashlib.sha256(bytes([fill]) * size).digest()
        content.update(blocks[fill])
    expect_equal((state["readers"], state["restored_sha256"]), (len(receivers), content.hexdigest()),
                 "awakened agents' working-set contents")
    return {**metrics, "working_set_bytes": agents * size, "eviction_candidates": candidates}


def waiting(records, p, seed):
    metrics = coordination(records, p, seed)
    expected = {(g, a) for g in range(p["events"]) for a in recipients(p["agents"], p["fanout"], seed, g)}
    latency = []
    for row in (r for r in records if r["kind"] == "wait-chain"):
        key = (row["group"], row["agent"])
        require(key in expected, f"unexpected or repeated wait chain {key}")
        expected.remove(key)
        order, background = row["completion_order"], row["runnable_background"]
        require(len(order) == len(set(order)) == p["chain"], f"incorrect chain length for {key}")
        require(len(background) == len(set(background)) == p["background"] and not set(order).intersection(background),
                f"incorrect competing activities for {key}")
        edges = row["blocked_on"]
        require(len(edges) == len(order) - 1 and {tuple(e) for e in edges} == set(zip(order[1:], order[:-1])),
                f"completion order contradicts blocking edges for {key}")
        ready, done = (integer(row[k], k) for k in ("leaf_ready_ns", "root_done_ns"))
        require(done >= ready, f"root completed before leaf became runnable for {key}")
        latency.append(done - ready)
    require(not expected, f"{len(expected)} expected wait chains missing")
    return {**metrics, "chain_latency_ns": latency}


def shared_context(records, p, seed):
    metrics = coordination(records, p, seed)
    r = one(records, "context")
    expected = hashlib.sha256()
    prefix = b"x" * p["prefix_bytes"]
    for i in range(p["agents"]):
        expected.update(hashlib.sha256(prefix + f"/{i}".encode()).digest())
    expect_equal((r["readers"], r["assembled_sha256"]), (p["agents"], expected.hexdigest()),
                 "readers' shared prefix and private suffix")
    for name in ("copied_bytes", "connections", "tls_handshakes", "prefix_cache_hits"):
        metrics[name] = integer(r[name], name)
    return metrics


def subscription_order(records, params, seed):
    from .core import Pending
    state = next((r for r in records if r.get("kind") == "subscription-order"), None)
    if not state:
        raise Pending("D68 congested subscription-order workload receipt unavailable")
    require(state["ready"] > state["carriers"] > 0 and state["hub_subscribers"] >= params["hub_subscribers"],
            "D68 workload did not create the requested contention and subscribed hub")
    require(state["ready"] == params["ready_activities"] and state["chain_depth"] == params["chain_depth"]
            and state["work_iterations"] == params["work_iterations"], "different D68 workload dimensions")
    rank = integer(state["hub_dispatch_ordinal"], "hub dispatch ordinal")
    require(rank < state["ready"], "hub did not dispatch within the cohort")
    return {**coordination(records, params, seed), "hub_dispatch_ordinal": rank,
            "hub_ready_to_claim_ns": integer(state["hub_ready_to_claim_ns"], "hub ready-to-claim")}


def experiments():
    scans = {"agents": [100, 1000, 10000], "subscriptions": [1, 4, 16], "rate": [10, 100, 1000],
             "fanout": [1, 8, 64]}
    result = [Experiment("q2-" + axis, "bench-q2", sweep(axis, values, **{k: v for k, v in BASE.items() if k != axis}),
                         coordination) for axis, values in scans.items()]
    fixed = {k: v for k, v in BASE.items() if k != "agents"}
    idle_load = dict(BASE, fanout=1)
    del idle_load["agents"]
    result.append(Experiment("q2-waiting-memory", "bench-q2", sweep("agents", [1, 16, 128], **idle_load), coordination))
    index_load = dict(fixed, fanout=64)
    result.append(Experiment("q2-index-scale", "bench-q2", sweep("agents", [10000], **index_load), coordination))
    result.append(Experiment("q2-context", "bench-q2", sweep("agents", [100, 1000], **fixed, prefix_bytes=4096),
                             shared_context))
    result.append(Experiment("q2-subscription-order", "bench-q2",
                             sweep("agents", [100, 1000], **fixed, hub_subscribers=16, ready_activities=32,
                                   chain_depth=4, work_iterations=2048), subscription_order))
    for name, change, analyze in (("burst", {"burst": 4}, coordination),
                                  ("pressure", {"working_bytes": 16384, "evict_percent": 50}, pressure),
                                  ("wait", {"chain": 4, "background": 8}, waiting)):
        result.append(Experiment("q2-" + name, "bench-q2", sweep("agents", [100, 1000], **(fixed | change)),
                                 analyze))
    return result
