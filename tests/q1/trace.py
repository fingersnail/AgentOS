"""Project the published anonymous tables to timed, namespaced group templates."""
from bisect import bisect_right
from collections import Counter, defaultdict
import gzip
import hashlib
import json
from pathlib import Path
import random
import subprocess
from .trace_window import crop, place_window


PUBLICATION = "repo_71117e1ed4f1"
COMMIT = "643ef9bd652b8182d76d231dd09f828d74ec5df9"
MANIFEST = "8b302bf7faf10ad9321ae0d007d3fa3758e2eb52aee6e006204f811e91085c07"
COMPONENTS = {"event_source":"event", "seed":"event", "effect":"program", "function_block":"program",
              "filter":"predicate", "reducer":"program", "loop":"program", "selector":"predicate"}


def records(source, table):
    with gzip.open(source/"data"/(table+".jsonl.gz"), "rt") as stream:
        for line in stream:
            yield json.loads(line)


def project(row, names):
    return {k:row[k] for k in names.split()}


def milliseconds(seconds):
    return None if seconds is None else round(1000*seconds)


def select_groups(counts, target, seed, required):
    if required:
        if set(required)-counts.keys():
            raise ValueError("unknown group ID")
        return list(dict.fromkeys(required))
    candidates = sorted(counts)
    random.Random(seed).shuffle(candidates)
    selected = []
    used = 0
    for group in candidates:
        if counts[group] and counts[group]+used <= target:
            selected.append(group)
            used += counts[group]
    return selected or [min(counts, key=counts.get)]


def copies(groups, target, stagger):
    placements, total, generation = [], 0, 0
    while total < target:
        previous = total
        for group, data in groups.items():
            n = len(data["agents"])
            if not n or (total and total+n > target):
                continue
            placements.append(dict(instance=f"r{generation}", template=group, offset_ms=stagger*generation))
            total += n
        if previous == total:
            break
        generation += 1
    return placements, total


class IdleClock:
    def __init__(self, spans, idle_cap):
        self.boundaries, self.dropped = [], []
        saved = 0
        end = None
        for start, stop in sorted(spans):
            if end is None:
                saved = start
            elif start > end + idle_cap:
                saved += start-end-idle_cap
            self.boundaries.append(start)
            self.dropped.append(saved)
            end = max(start, stop, end if end is not None else stop)

    def at(self, t):
        if t is None or not self.boundaries:
            return t
        i = bisect_right(self.boundaries, t)-1
        return max(0, t-self.dropped[max(0,i)])


def allocate(total, weights):
    if total is None:
        return [None]*len(weights)
    if not sum(weights):
        weights = [1]*len(weights)
    weight = sum(weights)
    result, used, previous = [], 0, 0
    for w in weights:
        used += w
        bound = total*used//weight
        result.append(bound-previous)
        previous = bound
    return result


def scale(plan, target):
    placements,actual = copies(plan["groups"],target,plan["stagger_ms"])
    result = dict(plan,copies=placements,requested_agents=target,actual_agents=actual)
    return place_window(result) if plan.get("window") else result


def convert(source, target, seed, idle_cap, stagger, required=(), window_min=15):
    revision = subprocess.check_output(["git","-C",str(source),"rev-parse","HEAD"], text=True).strip()
    fingerprint = hashlib.sha256((source/"manifest.json").read_bytes()).hexdigest()
    if (revision, fingerprint) != (COMMIT, MANIFEST):
        raise ValueError("expected the D31 publication and manifest")
    agents = list(records(source,"agents"))
    counts = Counter(r["group_id"] for r in agents)
    selected = select_groups(counts, min(target,100), seed, required)
    groups = {g:dict(agents=[], components=[], wires=[], events=[], steps=[], edges=[], messages=[], turns=[])
              for g in selected}
    owner = {}
    for row in agents:
        g = row["group_id"]
        if g in groups:
            owner[row["agent_id"]] = g
            groups[g]["agents"].append(project(row,"agent_id parent_agent_id parent_kind fork_context"))
    for table, keys in (("components","component_id kind event_type timer queue_pressure"),
                        ("wires","wire_id kind source source_port target target_port")):
        for row in records(source,table):
            if row["group_id"] in groups:
                data = project(row,keys)
                if table == "components":
                    data["primitive"] = COMPONENTS[row["kind"]]
                groups[row["group_id"]][table].append(data)
    events, steps, turns = {}, {}, {}
    day_turns,open_turns,day_models,day_messages = {},set(),[],[]
    spans = []
    for row in records(source,"events"):
        g = row["group_id"]
        if g in groups:
            data = project(row,"event_id type cause source_component_id subject_agent_id cause_turn_id status")
            data["at_ms"] = milliseconds(row["t"])
            groups[g]["events"].append(data)
            events[row["event_id"]] = g
            spans.append((data["at_ms"],data["at_ms"]))
    for row in records(source,"steps"):
        if row["event_id"] in events:
            g = events[row["event_id"]]
            steps[row["step_id"]] = g
            groups[g]["steps"].append(project(row,"step_id event_id kind node status woken_message_id"))
    for row in records(source,"step_edges"):
        g = steps.get(row["to_step_id"])
        if g is not None:
            groups[g]["edges"].append(project(row,"from_step_id to_step_id wire_id"))
    for row in records(source,"messages"):
        if window_min:
            day_messages.append(milliseconds(row["t"]))
        g = owner.get(row["receiver_agent_id"]) or owner.get(row["sender_agent_id"])
        if g:
            data = project(row,"message_id sender_kind sender_agent_id receiver_agent_id reply_to_message_id message_kind tokens cross_group")
            data["at_ms"] = milliseconds(row["t"])
            groups[g]["messages"].append(data)
            spans.append((data["at_ms"],data["at_ms"]))
    for row in records(source,"turns"):
        if window_min:
            tid = row["turn_id"]
            day_turns[tid] = [milliseconds(row["start_t"]),milliseconds(row["end_t"])]
            if row["end_t"] is None:
                open_turns.add(tid)
        g = owner.get(row["agent_id"])
        if g:
            data = project(row,"turn_id agent_id status parent_turn_id root_class trigger_message_id trigger_step_id input_tokens output_tokens cached_input_tokens")
            data.update(at_ms=milliseconds(row["start_t"]), end_ms=milliseconds(row["end_t"]), phases=[])
            spans.append((data["at_ms"],data["at_ms"]))
            if data["end_ms"] is not None:
                spans.append((data["end_ms"],data["end_ms"]))
            groups[g]["turns"].append(data)
            turns[row["turn_id"]] = data
    for row in records(source,"segments"):
        if window_min:
            if row["kind"]=="model":
                day_models.append((milliseconds(row["start_t"]),milliseconds(row["end_t"]),row["turn_id"]))
            if row["turn_id"] in open_turns:
                span = day_turns[row["turn_id"]]
                observed = [x for x in (span[1],milliseconds(row["start_t"]),milliseconds(row["end_t"])) if x is not None]
                if observed:
                    span[1] = max(observed)
        turn = turns.get(row["turn_id"])
        if turn is None:
            continue
        start, stop = milliseconds(row["start_t"]), milliseconds(row["end_t"])
        duration = None if start is None or stop is None else max(0,stop-start)
        phase = project(row,"segment_id kind agent_id tool_category tool_status tokens")
        phase["duration_ms"] = duration
        if window_min and start is None and stop is not None:
            start = stop
            phase["window_anchor"] = "recorded end only"
        turn["phases"].append((start,phase))
        if start is not None and phase["kind"] in ("model","tool"):
            spans.append((start,stop if stop is not None else start))
    # Window selection uses original publication time. Compress idle time after clipping it.
    clock = IdleClock([] if window_min else spans,idle_cap)
    sessions = defaultdict(list)
    triggered = {}
    ancestry = {a["agent_id"]:a for group in groups.values() for a in group["agents"]}
    for group in groups.values():
        route_for_step = {step["step_id"]:step["event_id"] for step in group["steps"]}
        plan = {event["event_id"]:[] for event in group["events"]}
        for edge in group.pop("edges"):
            event = route_for_step[edge["to_step_id"]]
            plan[event].append(edge)
        group["route_plan"] = plan
        for turn in group["turns"]:
            sessions[turn["agent_id"]].append(turn)
            if turn["trigger_message_id"]:
                triggered[turn["trigger_message_id"]] = turn["turn_id"]
    for group in groups.values():
        for msg in group["messages"]:
            candidates = [t for t in sessions[msg["sender_agent_id"]] if t["end_ms"] is not None
                          and t["at_ms"] <= msg["at_ms"] <= t["end_ms"]]
            msg["sender_turn_id"] = candidates[0]["turn_id"] if len(candidates)==1 else None
            msg["receiver_turn_id"] = triggered.get(msg["message_id"])
            msg["sender_attribution"] = "unique active interval" if len(candidates)==1 else "unresolved"
    for group in groups.values():
        for obj in [*group["turns"], *group["messages"], *group["events"]]:
            obj["at_ms"] = clock.at(obj["at_ms"])
        for turn in group["turns"]:
            agent = ancestry[turn["agent_id"]]
            turn["prefix_model"] = dict(tokens=turn["cached_input_tokens"],
                family=agent["parent_agent_id"] if agent["fork_context"] and agent["parent_agent_id"] else turn["agent_id"],
                fork_context=agent["fork_context"], source="cached_input_tokens; ancestry estimate")
            turn["end_ms"] = clock.at(turn["end_ms"])
            for at,phase in turn["phases"]:
                phase["at_ms"] = clock.at(at)
            turn["phases"] = [p for _,p in sorted(turn["phases"],key=lambda r:(r[0] is None,r[0]))]
            models = [p for p in turn["phases"] if p["kind"] == "model"]
            weights = [p["tokens"] or p["duration_ms"] or 1 for p in models]
            for field in ("input_tokens","output_tokens","cached_input_tokens"):
                for p,amount in zip(models,allocate(turn[field],weights)):
                    p[field] = amount
            turn["call_token_source"] = "turn total" if len(models)==1 else "apportioned turn total"
    window = crop(groups,day_turns,day_models,day_messages,round(window_min*60000),idle_cap) if window_min else None
    audit = {g:evidence(v) for g,v in groups.items()}
    digest = hashlib.sha256(json.dumps({g:v["route_plan"] for g,v in groups.items()},sort_keys=True,
                            separators=(",",":")).encode()).hexdigest()
    plan = dict(schema=1,source=PUBLICATION,commit=revision,manifest_sha256=fingerprint,seed=seed,
                idle_cap_ms=idle_cap,stagger_ms=stagger,groups=groups,evidence=audit,route_plan_sha256=digest)
    if window:
        plan.update(window=window,selection_rule="D37 busiest publication window before replication")
    result = scale(plan,target if not required else sum(len(g["agents"]) for g in groups.values()))
    result["requested_agents"] = target
    return result


def evidence(group):
    missing, totals = Counter(),Counter()
    excluded = {}
    for turn in group["turns"]:
        why = set()
        for phase in turn["phases"]:
            if phase["kind"] in ("model","tool"):
                totals["time"] += 1
                if phase["duration_ms"] is None:
                    missing["time"] += 1
                    why.add("time")
            if phase["kind"] == "model":
                totals["usage"] += 1
                if None in (phase.get("input_tokens"),phase.get("output_tokens")):
                    missing["usage"] += 1
                    why.add("usage")
        totals["turn_time"] += 1
        if turn["end_ms"] is None:
            missing["turn_time"] += 1
            why.add("turn_time")
        totals["trigger"] += 1
        if not (turn["trigger_message_id"] or turn["trigger_step_id"]):
            missing["trigger"] += 1
            why.add("trigger")
        if why:
            excluded[turn["turn_id"]] = sorted(why)
    for msg in group["messages"]:
        if msg["sender_kind"]=="agent":
            totals["sender"] += 1
            if not msg["sender_turn_id"]:
                missing["sender"] += 1
    for c in group["components"]:
        if c["kind"] in ("filter","selector","reducer","loop"):
            totals["predicate"] += 1
            missing["predicate"] += 1
    stats = {k:dict(missing=missing[k],total=totals[k],fraction=missing[k]/totals[k] if totals[k] else None)
             for k in ("time","turn_time","usage","sender","predicate","trigger")}
    return dict(complete=bool(group["turns"]) and not any(missing.values()),categories=stats,
                excluded_turns=excluded,turn_count=len(group["turns"]))


def synthetic(n, seed, rate, fanout, failure_ratio):
    if n<1 or rate<=0 or not 1<=fanout<=n or not 0<=failure_ratio<=1:
        raise ValueError("invalid synthetic dimensions")
    rng = random.Random(seed)
    ids = [f"A{i}" for i in range(n)]
    group = dict(agents=[dict(agent_id=a,parent_agent_id=None,parent_kind=None,fork_context=None) for a in ids],
                 components=[],wires=[],events=[],steps=[],route_plan={},messages=[],turns=[])
    now = 0
    for event in range(n):
        now += round(1000*rng.expovariate(rate))
        for recipient in rng.sample(ids,fanout):
            key = f"{event}-{recipient}"
            group["messages"].append(dict(message_id="M"+key, at_ms=now, sender_agent_id=None,
                                          receiver_agent_id=recipient, sender_kind="external",tokens=16))
            failed = rng.random()<failure_ratio
            phases = [dict(segment_id="SG"+key,kind="model",at_ms=now,duration_ms=55,input_tokens=16,
                           output_tokens=4,cached_input_tokens=0)]
            if failed:
                phases.append(dict(segment_id="ST"+key,kind="tool",tool_category=rng.choice(("command","dependency","file")),
                                   tool_status="failed",at_ms=now+55,duration_ms=1))
            group["turns"].append(dict(turn_id="T"+key,agent_id=recipient,at_ms=now,end_ms=now+55+int(failed),trigger_message_id="M"+key,
                                       trigger_step_id=None, status="failed" if failed else "completed",cached_input_tokens=0,
                                       input_tokens=16,output_tokens=4,phases=phases))
    return dict(schema=1,source="synthetic",seed=seed,rate=rate,fanout=fanout,failure_ratio=failure_ratio,
                requested_agents=n,actual_agents=n,groups={"G":group},
                route_plan_sha256=hashlib.sha256(b'{"G":{}}').hexdigest(),
                copies=[dict(instance="g0",template="G",offset_ms=0)])


def planned_wakes(trace):
    for c in trace["copies"]:
        for turn in trace["groups"][c["template"]]["turns"]:
            trigger = turn.get("trigger_message_id"), turn.get("trigger_step_id")
            # The published receiver and cause identify a wake independently of
            # model usage, predicate text or the sender's active turn.
            reasons = [] if any(trigger) else ["trigger"]
            yield (c["instance"], turn["turn_id"]), (turn["agent_id"], *trigger), reasons


def wake_expectations(trace, complete_only=False):
    for key, target, reasons in planned_wakes(trace):
        if any(target[1:]) and not (complete_only and reasons):
            yield *key, *target


def check_wakes(trace, observed):
    planned, expected, excluded, unknown_senders = {}, set(), [], []
    for key, target, reasons in planned_wakes(trace):
        if key in planned:
            raise ValueError(f"duplicate turn in plan {key}")
        planned[key] = target
        if reasons:
            excluded.append(dict(instance=key[0], turn_id=key[1], reasons=reasons))
        else:
            expected.add(key)
    for c in trace["copies"]:
        for m in trace["groups"][c["template"]]["messages"]:
            if m.get("sender_kind") == "agent" and not m.get("sender_turn_id"):
                unknown_senders.append(dict(instance=c["instance"], template=c["template"],
                    message_id=m["message_id"], sender_agent_id=m.get("sender_agent_id"),
                    receiver_agent_id=m.get("receiver_agent_id"), receiver_turn_id=m.get("receiver_turn_id"),
                    reason="发送轮未知"))
    seen, wrong, unexpected = Counter(), [], []
    invalid = 0
    for row in observed:
        key = row["instance"],row["turn_id"]
        seen[key] += 1
        actual = row["agent_id"],row.get("trigger_message_id"),row.get("trigger_step_id")
        invalid += seen[key]>1 or actual!=planned.get(key)
        if key not in planned:
            unexpected.append(key)
        elif actual != planned[key]:
            wrong.append(dict(turn=key, expected=planned[key], observed=actual))
    wrong_keys = {r["turn"] for r in wrong}
    missing = sorted(planned.keys()-seen.keys())
    duplicates = {key:n for key,n in seen.items() if n>1}
    return dict(planned_turns=len(planned), expected=len(expected), excluded_turns=len(excluded),
                verified=sum(seen[k]==1 and k not in wrong_keys for k in expected),
                external_verified=sum(seen[k]==1 and k not in wrong_keys for k in planned.keys()-expected),
                observed=sum(seen.values()), invalid_wakes=invalid, missed=len(missing), wrong=len(wrong), unexpected=len(unexpected),
                duplicate=sum(n-1 for n in duplicates.values()), excluded=excluded, unknown_senders=unknown_senders,
                differences=dict(missing=missing, wrong=wrong, unexpected=unexpected,
                                 duplicates=[dict(turn=k,count=n) for k,n in duplicates.items()]))
