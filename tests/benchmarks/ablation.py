from dataclasses import replace
import hashlib

from .ablation_costs import direct_costs
from .coordination import recipients
from .core import Pending, expect_equal, integer, one, require

# Each row replaces exactly one mechanism while retaining the original workload.
MATRIX = {
    "index": ("agentos.subscription_index", ["q2-agents", "q2-subscriptions", "q2-rate", "q2-fanout", "q2-index-scale"]),
    "merge": ("agentos.event_coalesce", ["q2-burst"]),
    "swap": ("agentos.swap", ["q2-pressure"]),
    "wait": ("agentos.wait_sched", ["q2-subscription-order", "q4-missing"]),
    "context": ("agentos.context_sharing", ["q2-context"]),
    "model": ("agentos.model_io", ["q3-model"]),
    "native": ("agentos.native_stream", ["q3-stream", "q4-operations", "q4-missing"]),
}
COUNTERS = {
    "index": ("index_lookups", "linear_tests"), "merge": ("merged_events", "delivered_events"),
    "swap": ("swap_outs", "swap_ins", "swap_out_ns", "swap_in_ns"), "wait": ("subscription_rank_changes", "dispatches"),
    "context": ("shared_prefix_refs", "copied_bytes"), "model": ("model_io_requests", "direct_requests"),
    "native": ("native_steps", "interpreted_steps", "translation_ns"),
}


def variants(catalog):
    originals = {s.name: s for s in catalog}
    return [replace(originals[case], name=f"q5-no-{name}-{case}", workload=case, variant="no-" + name,
                    switches={switch: 0}) for name, (switch, cases) in MATRIX.items() for case in cases]


def switches_match(observed, requested):
    """Every requested setting must be reported. Extra inactive switches do not change a run."""
    return (isinstance(observed, dict)
            and all(observed.get(key) == value for key, value in requested.items())
            and all(value == 0 for key, value in observed.items() if key not in requested))


def evidence(spec, records, p, seed):
    state = one(records, "mechanisms")
    expected = {key: spec.switches.get(key, 1) for key, _ in MATRIX.values()}
    expected.update(spec.switches)
    require(switches_match(state["effective"], expected),
            f"mechanism state differs: expected {expected}, observed {state['effective']}")
    costs = state["costs"]
    storage = "swap_bytes" if "swap_bytes" in costs else "volume_bytes"
    measured = {k: integer(costs[k], k) for k in ("copied_bytes", "ram_bytes", storage, "connections",
                                                  "tls_handshakes", "prefix_cache_hits")}
    for name, (key, cases) in MATRIX.items():
        if spec.case not in cases:
            continue
        if name == "wait":
            if spec.case == "q4-missing":
                if "subscription_rank_changes" in costs:
                    expect_equal(costs["subscription_rank_changes"], 0, "Q4 has no competing repair activity")
                continue
            if "subscription_rank_changes" not in costs:
                raise Pending("dispatcher does not export subscription_rank_changes")
            changes = integer(costs["subscription_rank_changes"], "subscription_rank_changes")
            require((changes > 0) == bool(expected[key]), "D68 changed-dispatch count differs from requested policy")
            measured["subscription_rank_changes"] = changes
            continue
        active, alternate, *extra = COUNTERS[name]
        for counter in [active, alternate, *extra]:
            measured[counter] = integer(costs[counter], counter)
        if expected[key]:
            require(measured[active] > 0, f"workload did not exercise {key}: {active}=0")
            if name == "swap":
                require(measured[alternate] > 0, "pressure population was never fetched back")
        else:
            require(measured[active] == 0, f"{key} disabled but {active}={measured[active]}")
            if name == "swap":
                require(measured[alternate] == 0, "resident-only run swapped in an agent")
                require(not any(measured[k] for k in extra), "resident-only run reported time spent swapping")
            else:
                require(measured[alternate] > 0, f"no evidence for the alternative implementation: {alternate}")
    measured.update(direct_costs(spec.case, records, costs))
    out = one(records, "outcome")
    require(set(out) == {"kind", "reply", "result", "input_tokens", "output_tokens"}, "incomplete D20 outcome")
    if spec.case != "q3-model":
        expect_equal((out["input_tokens"], out["output_tokens"], out["reply"]), (0, 0, ""), "non-model outcome")
    if spec.case.startswith("q2-"):
        digest = hashlib.sha256()
        for g in range(p["events"]):
            for a in sorted(recipients(p["agents"], p["fanout"], seed, g)):
                digest.update(f"{g}:{a}\n".encode())
        expect_equal(out["result"], digest.hexdigest(), "Q2 recipients processed")
    if spec.case == "q4-operations":
        expected_sum = sum(seed+i+7 for i in range(p["iterations"]))
        expect_equal(out["result"], expected_sum, "cross-call sum")
    return {"cost_" + k: v for k, v in measured.items()}
