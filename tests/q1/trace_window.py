"""Select the busiest publication window before placing any benchmark replicas."""
from collections import Counter


DAY_MS = 24*60*60*1000


def intersects(start, end, lo, hi):
    return start is not None and start < hi and max(start+1, end or start) > lo


def busiest(turns, width):
    """Each active interval votes for all integer-ms window starts that intersect it."""
    if not 0 < width <= DAY_MS:
        raise ValueError("window must fit in the published 24 hours")
    changes = Counter()
    for start,end in turns:
        if start is None:
            continue
        first = max(0,start-width+1)
        last = min(DAY_MS-width,max(start+1,end or start)-1)
        if first <= last:
            changes[first] += 1
            changes[last+1] -= 1
    count = peak = at = 0
    for t,delta in sorted(changes.items()):
        count += delta
        if count > peak:
            at,peak = t,count
    return at,at+width


def counts(groups):
    return dict(turns=sum(len(g["turns"]) for g in groups),
                model_segments=sum(p["kind"]=="model" for g in groups for t in g["turns"] for p in t["phases"]),
                messages=sum(len(g["messages"]) for g in groups))


def coverage(inside, totals):
    return {k:dict(inside=v,total_24h=totals[k],fraction=v/totals[k] if totals[k] else None)
            for k,v in inside.items()}


def crop(groups, turns, models, messages, width, idle_cap):
    from .trace import IdleClock

    lo,hi = busiest(turns.values(),width)
    def whole(tid):
        a,b = turns[tid]
        return a is not None and b is not None and lo<=a and b<=hi and a<hi

    unknown = sum(a is None and b is None and not whole(tid) and intersects(*turns[tid],lo,hi)
                  for a,b,tid in models)
    inside = dict(turns=sum(intersects(a,b,lo,hi) for a,b in turns.values()),
                  model_segments=sum(intersects(a if a is not None else b,b,lo,hi) if a is not None or b is not None
                                     else whole(tid) for a,b,tid in models),
                  messages=sum(t is not None and lo<=t<hi for t in messages))
    total = dict(turns=len(turns),model_segments=len(models),messages=len(messages))
    selected = counts(groups.values())
    spans = [(lo,lo)]
    carry = []
    for group in groups.values():
        for table in ("events","messages"):
            group[table] = [r for r in group[table] if r["at_ms"] is not None and lo<=r["at_ms"]<hi]
            spans.extend((r["at_ms"],r["at_ms"]) for r in group[table])
        event_ids = {e["event_id"] for e in group["events"]}
        group["steps"] = [s for s in group["steps"] if s["event_id"] in event_ids]
        group["route_plan"] = {e:edges for e,edges in group["route_plan"].items() if e in event_ids}
        group["turns"] = [t for t in group["turns"] if intersects(*turns[t["turn_id"]],lo,hi)]
        for turn in group["turns"]:
            start,end = turns[turn["turn_id"]]
            if start < lo:
                carry.append(turn["turn_id"])
                turn["window_carry_in"] = True
            turn["at_ms"] = max(start,lo)
            spans.append((turn["at_ms"],min(hi,max(turn["at_ms"],end or start))))
            if turn["end_ms"] is not None:
                turn["end_ms"] = min(hi,turn["end_ms"])
            kept = []
            for phase in turn["phases"]:
                at,duration = phase["at_ms"],phase["duration_ms"]
                if at is None:
                    if whole(turn["turn_id"]):
                        phase["window_anchor"] = "within fully retained turn; segment time unknown"
                        kept.append(phase)
                    continue
                stop = at+(duration or 0)
                if not intersects(at,stop,lo,hi):
                    continue
                phase["at_ms"] = max(at,lo)
                if duration is not None and (at<lo or stop>hi):
                    phase["original_duration_ms"] = duration
                    phase["duration_ms"] = min(stop,hi)-phase["at_ms"]
                kept.append(phase)
            turn["phases"] = kept
    # An original cause outside the window becomes a timed external entry. Keep its identity.
    events = {s["step_id"] for g in groups.values() for s in g["steps"]}
    message_ids = {m["message_id"] for g in groups.values() for m in g["messages"]}
    clock = IdleClock(spans,idle_cap)
    for group in groups.values():
        for row in [*group["turns"],*group["events"],*group["messages"]]:
            row["at_ms"] = clock.at(row["at_ms"])
        for turn in group["turns"]:
            turn["end_ms"] = clock.at(turn["end_ms"])
            for phase in turn["phases"]:
                phase["at_ms"] = clock.at(phase["at_ms"])
            for key,available in (("trigger_step_id",events),("trigger_message_id",message_ids)):
                if turn.get(key) and (turn.get("window_carry_in") or turn[key] not in available):
                    turn["original_"+key] = turn[key]
                    turn[key] = None
    return dict(start_ms=lo,end_ms=hi,duration_ms=width,publication=coverage(inside,total),
                templates=coverage(counts(groups.values()),selected),carry_in_turns=sorted(carry),
                ambiguous_untimed_model_segments=unknown)


def place_window(plan):
    """Keep the phase ends and arrivals of each staggered replica inside the same window."""
    groups,window = plan["groups"],plan["window"]
    room = {}
    for name,g in groups.items():
        arrivals = [r["at_ms"] for k in ("turns","events","messages") for r in g[k]]
        ends = [t["end_ms"] for t in g["turns"] if t["end_ms"] is not None]
        ends.extend(p["at_ms"]+(p["duration_ms"] or 0) for t in g["turns"] for p in t["phases"] if p["at_ms"] is not None)
        room[name] = max(0,window["duration_ms"]-max([0,*ends,*(a+1 for a in arrivals)]))
    for c in plan["copies"]:
        c["offset_ms"] = min(c["offset_ms"],room[c["template"]])
    placed = [groups[c["template"]] for c in plan["copies"]]
    plan["window"] = dict(window,replay=dict(counts(placed),carry_in_turns=sum(
        bool(t.get("window_carry_in")) for g in placed for t in g["turns"])))
    return plan
