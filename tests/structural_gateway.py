"""D49 gateway timings and Q050 fixed-provider and tool-job observations."""
from collections import defaultdict
from fractions import Fraction
import json
import statistics

from benchmarks.core import ROOT, require
from q1.terminal_fixed import provider_conflicts
from structural_sources import PY, load, module, quantile, run


def tool_states(body):
    """Keep only the job identifier and state from actual tool replies."""
    for msg in body.get("messages", []):
        if msg.get("role") != "tool":
            continue
        try:
            stack = [json.loads(msg["content"])]
        except (KeyError, TypeError, ValueError):
            continue
        while stack:
            item = stack.pop()
            if isinstance(item, list):
                stack.extend(item)
            elif isinstance(item, dict):
                aid, state = item.get("activity"), item.get("state")
                if isinstance(aid, str) and aid.startswith("activity_") and isinstance(state, str):
                    yield aid, state
                # Job stdout is opaque. A program can print arbitrary JSON.
                stack.extend(v for v in item.values() if isinstance(v, (list, dict)))


def model_stages(lines):
    columns, seen = [], set()
    for line in lines:
        if line.startswith("model-stage-columns "):
            columns = line.split()[1].split(",")
        elif line.startswith("model-stage "):
            _, aid, payload = line.split(" ", 2)
            require(aid not in seen, "重复的调用标识")
            seen.add(aid)
            yield aid, dict(zip(columns, json.loads(payload), strict=True))


def call_times(path):
    calls, partial = [], []
    with path.open() as trace:
        for aid, stages in model_stages(trace):
            start, sent, received, end = (stages[k] for k in ("admitted","sent","first_byte","taken"))
            if not end:
                partial.append(aid)
                continue
            require(0 < start <= sent <= received <= end, "调用阶段时戳不完整或顺序错误")
            calls.append((end-start, (sent-start) + (end-received)))
    require(bool(calls), "缺完整调用阶段记录")
    return calls, partial


def overhead(path):
    calls, partial = call_times(path)
    return [net for _, net in calls], partial


def job_times(path, states):
    reader = module("d49_gateway_stages", ROOT/"tests/guest-probes/workloads/terminal/gateway_stages.py")
    _, ready, leaving, _, _ = reader.guest_events(path)
    totals = []
    for aid in states:
        waits = ready.get(aid, [])
        starts = {b for _, b in waits}
        runs = [(a,b) for a,b in leaving.get(aid,[]) if a in starts]
        require(bool(starts) and len(waits) == len(starts) == len(runs)
                and starts == {a for a,_ in runs}, f"工具作业 {aid} 的运行区间不完整")
        require(all(0 <= a <= b for a,b in waits + runs), "调度区间无效")
        totals.append((sum(b-a for a,b in waits), sum(b-a for a,b in runs)))
    require(bool(totals), "没有可归属的工具作业")
    return totals


def gateway(count, path, kernel, smoke, sample, *, calls_only=False):
    n = 1 if smoke else count
    dest = path/"trials"
    run(path,sample,[PY,"-B","tests/bench.py","q1","tasks","--size",n,"--fixed-provider",
                     "--model-delay","none","--side","guest","--warmup",0,"--repeat",1,
                     "--kernel",kernel,"--timeout",90 if smoke else 3600,
                     "--out",path,"--checkpoint-dir",dest,
                     *(["--task","processing-pipeline"] if smoke else [])],
        extra={"AGENT_OS_STRUCTURAL_GATEWAY":"1"}, timeout=140 if smoke else (4 if n==1 else 1)*3900)
    gateway_readings(count, dest, smoke, sample, calls_only=calls_only)


def gateway_readings(count, dest, smoke, sample, *, calls_only=False, trials=None):
    """Pool completed calls across trials. Calls-only measurements also return exact gross and net mean ns."""
    n = 1 if smoke else count
    if trials is None:
        trials = load(dest/"run.json")["trials"]
    require(len(trials)==(4 if n==1 and not smoke else 1), "缺少预定的完整路径试次")
    conflicts, calls, partial = [], [], []
    complete = all(t.get("completed")==n for t in trials)
    key = f"call_{count}"
    for trial in trials:
        folder = dest/trial["directory"]
        conflict_lines = provider_conflicts(folder/"provider.jsonl")
        conflicts.extend([trial["directory"],line] for line in conflict_lines)
        timing = folder/"gateway-outputs.json.timing.log"
        if not conflict_lines and complete:
            try:
                ns, unfinished = call_times(timing)
                calls.extend(ns)
                partial.extend(unfinished)
            except (OSError, KeyError, ValueError) as exc:
                sample["errors"][key] = str(exc)
    if count == 128 and (conflicts or complete):
        sample["values"]["conflicts"] = len(conflicts)
    sample.update(provider_conflict_lines=conflicts, completed=sum(t.get("completed") or 0 for t in trials),
                  requested=n*len(trials))
    if conflicts:
        sample["errors"][key] = "偏离固定脚本，时延不计入 Q1"
    elif complete and key not in sample["errors"]:
        sample.update(completed_call_samples=len(calls), unfinished_background_calls=partial)
        net_ns = statistics.mean(Fraction(net) for _, net in calls)
        sample["values"][key] = float(net_ns)/1e6
        if calls_only:
            gross_ns = statistics.mean(Fraction(total) for total, _ in calls)
            sample["values"][f"gross_call_{count}"] = float(gross_ns)/1e6
            return gross_ns, net_ns
    if count != 128 or calls_only:
        require(complete, trial.get("reason") or "完整路径未收到所有回复")
        return
    states = defaultdict(set)
    for entries in load(folder/"tool-states.json").values():
        for aid, state in entries:
            states[aid].add(state)
    expired = sum("timed_out" in values for values in states.values())
    finished = {"completed", "interrupted", "cancelled", "timed_out"}
    if expired or complete and states and all(values & finished for values in states.values()):
        sample["values"]["expired"] = expired
    else:
        sample["errors"]["expired"] = "工具作业终态记录不完整"
    if complete and not conflicts:
        spans = job_times(timing, states)
        for i,kind in enumerate(("ready","run")):
            values = [row[i] for row in spans]
            for p in (50,99):
                sample["values"][f"{kind}_p{p}"] = quantile(values,p/100)/1e6
