"""Audit coverage of all published groups before selecting a causal regression."""
from collections import Counter, defaultdict

from .trace import records


def scan(source):
    counts = {g["group_id"]:Counter() for g in records(source,"groups")}
    owners = {a["agent_id"]:a["group_id"] for a in records(source,"agents")}
    turns, by_sender = {}, defaultdict(list)
    for t in records(source,"turns"):
        group = owners[t["agent_id"]]
        c = counts[group]
        c["turns"] += 1
        trigger = bool(t["trigger_message_id"] or t["trigger_step_id"])
        bad_time = None in (t["start_t"],t["end_t"])
        c["missing_trigger"] += not trigger
        c["missing_turn_time"] += bad_time
        info = dict(group=group,known=trigger and not bad_time,usage=None not in (t["input_tokens"],t["output_tokens"]))
        turns[t["turn_id"]] = info
        if not bad_time:
            by_sender[t["agent_id"]].append((t["start_t"],t["end_t"]))
    for s in records(source,"segments"):
        if s["kind"] not in ("model","tool"):
            continue
        t = turns[s["turn_id"]]
        c = counts[t["group"]]
        c["timed_phases"] += 1
        bad_time = None in (s["start_t"],s["end_t"])
        c["missing_time"] += bad_time
        if s["kind"]=="model":
            c["models"] += 1
            c["missing_usage"] += not t["usage"]
            c["complete_models"] += t["usage"] and not bad_time
            t["known"] &= t["usage"]
        t["known"] &= not bad_time
    for t in turns.values():
        counts[t["group"]]["complete_turns"] += t["known"]
    for a in records(source,"components"):
        if a["kind"] in ("filter","selector","reducer","loop"):
            counts[a["group_id"]]["missing_predicate"] += 1
    for m in records(source,"messages"):
        if m["sender_kind"]!="agent":
            continue
        g = owners.get(m["receiver_agent_id"]) or owners.get(m["sender_agent_id"])
        if g:
            c = counts[g]
            c["agent_messages"] += 1
            n = sum(s<=m["t"]<=e for s,e in by_sender.get(m["sender_agent_id"],()))
            c["unknown_sender"] += n!=1
    fields = {"missing_trigger":"turns","missing_time":"timed_phases","missing_turn_time":"turns",
              "missing_usage":"models","missing_predicate":"missing_predicate","unknown_sender":"agent_messages"}
    distribution = {}
    for field, total in fields.items():
        n = sum(c[field] for c in counts.values())
        d = sum(c[total] for c in counts.values())
        m = sum(c[field]>0 for c in counts.values())
        distribution[field] = dict(missing=n,total=d,fraction=n/d if d else None,groups=m,
                                   group_fraction=m/len(counts))
    strict = [g for g,c in counts.items() if c["turns"] and not any(c[k] for k in fields)]
    ranked = sorted(counts,key=lambda g:(-counts[g]["complete_turns"],-counts[g]["complete_models"],g))
    clean_except_trigger = [g for g in ranked if counts[g]["complete_turns"] and not any(
        counts[g][k] for k in fields if k not in ("missing_trigger","unknown_sender"))]
    return dict(group_count=len(counts),strict_complete=strict,distribution=distribution,groups=counts,
                ranked=ranked,clean_except_trigger=clean_except_trigger,
                rule="descending complete triggered turns, then complete model segments, then group ID")
