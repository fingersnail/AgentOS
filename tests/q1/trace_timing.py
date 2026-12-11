"""Observed guest-clock replay intervals (Q353), independent of D35 source coverage."""
import json


def covered(intervals):
    total = last = 0
    for start, end in sorted(intervals):
        total += max(0, end - max(last, start))
        last = max(last, end)
    return total


def turn_totals(path, expected):
    """Recover the same decomposition from older per-turn diagnostic receipts."""
    if not path.is_file():
        return None
    seen = set()
    totals = dict(wall_ns=0, model_wait_ns=0, tool_exclusive_ns=0, system_ns=0, max_closure_error_ns=0)
    with path.open() as stream:
        for line in stream:
            turn = json.loads(line)
            key = turn["instance"], turn["turn_id"]
            if key in seen:
                raise ValueError(f"duplicate finished turn {key}")
            seen.add(key)
            start, end = turn["delivered"], turn["finished"]
            intervals, models = [], []
            last_model = start
            for kind, begin, finish in turn["waits"]:
                if not start <= begin <= finish <= end:
                    raise ValueError(f"invalid replay phase for {key}")
                intervals.append((begin, finish))
                if kind == "model":
                    if begin < last_model:
                        raise ValueError(f"out-of-order model for {key}")
                    models.append((begin, finish))
                    last_model = finish
                elif kind != "tool":
                    raise ValueError(f"unknown replay phase {kind}")
            model = covered(models)
            tool = covered(intervals) - model
            wall = end - start
            system = turn["system_ns"]
            if min(wall, system) < 0:
                raise ValueError(f"invalid turn duration for {key}")
            totals["wall_ns"] += wall
            totals["model_wait_ns"] += model
            totals["tool_exclusive_ns"] += tool
            totals["system_ns"] += system
            totals["max_closure_error_ns"] = max(totals["max_closure_error_ns"], abs(wall-model-tool-system))
    return totals if len(seen) == expected else None


def guest_timing(summary, host_elapsed, expected, finished):
    elapsed = summary.get("elapsed_ns")
    result = dict(host_elapsed_ns=host_elapsed, wall_ns=elapsed, model_wait_ns=None,
                  system_ns=None, tool_exclusive_ns=None)
    if elapsed is None:
        return result
    if host_elapsed is not None:
        result["guest_minus_host_ns"] = elapsed - host_elapsed
    wall = summary.get("observed_wall") or {}
    parts = [wall.get(k) for k in ("model_ns", "tool_ns", "system_ns")]
    if all(type(v) is int and v >= 0 for v in parts):
        if sum(parts) != elapsed:
            raise ValueError("guest interval unions do not partition elapsed time")
        result.update(model_wait_ns=parts[0], tool_exclusive_ns=parts[1], system_ns=parts[2])
    if summary.get("completed_turns") != expected:
        return result
    totals = summary.get("turn_totals")
    if totals is None:
        totals = turn_totals(finished, expected)
    if totals is not None:
        result.update({"turn_sum_"+k: totals[k] for k in ("wall_ns","model_wait_ns","tool_exclusive_ns","system_ns")})
        result["turn_max_closure_error_ns"] = totals["max_closure_error_ns"]
        if totals["wall_ns"]:
            result["turn_system_fraction"] = totals["system_ns"] / totals["wall_ns"]
    return result
