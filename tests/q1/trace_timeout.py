"""Return the E3 replay timeout from recorded arrivals and phase durations."""


def trace_timeout(plan):
    ends = {}
    for name, group in plan["groups"].items():
        ends[name] = max((max(turn.get("end_ms") or 0, (turn.get("at_ms") or 0) +
                              sum(phase.get("duration_ms") or 0 for phase in turn["phases"]))
                          for turn in group["turns"]), default=0)
    horizon_ms = max((copy["offset_ms"] + ends[copy["template"]] for copy in plan["copies"]), default=0)
    return max(600, round(horizon_ms / 1000 * 1.25) + 180)
