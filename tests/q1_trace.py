#!/usr/bin/env python3
"""Convert published group templates, generate parameter sweeps, or score an actual wake stream."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile

sys.dont_write_bytecode = True
from q1.trace import check_wakes, convert, synthetic, wake_expectations


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as tmp:
        json.dump(data, tmp, separators=(",",":"), ensure_ascii=False)
        tmp.write("\n")
    os.replace(tmp.name, path)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=["audit","convert","synthetic","check","guest","serve"])
    p.add_argument("--source", type=Path, help="read-only published checkout")
    p.add_argument("--agents", type=int, default=100)
    p.add_argument("--group", action="append", default=[])
    p.add_argument("--regression", action="store_true", help="two small groups with distinct recorded triggers")
    p.add_argument("--window-min",type=float,default=15,help="busiest published window in minutes; 0 selects the full day")
    p.add_argument("--audit", type=Path, help="coverage report from this publication")
    p.add_argument("--seed", type=int, default=17)
    p.add_argument("--idle-cap-ms", type=int, default=100)
    p.add_argument("--stagger-ms", type=int, default=17)
    p.add_argument("--rate", type=float, default=100)
    p.add_argument("--fanout", type=int, default=8)
    p.add_argument("--failure-ratio", type=float, default=0)
    p.add_argument("--trace", type=Path)
    p.add_argument("--timeout", type=int, default=90)
    p.add_argument("--kernel", type=Path)
    p.add_argument("--observations", type=Path, help="runtime-produced wake JSON lines")
    p.add_argument("--timing-out", type=Path, help="write same-owner queue and system wake percentiles for the observed wakes")
    p.add_argument("--guest-summary", type=Path, help="guest attempt and retry evidence")
    p.add_argument("--allow-empty", action="store_true", help="allow a timing-only sample with no eligible causal trials")
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args(argv)
    if a.agents<1 or min(a.idle_cap_ms,a.stagger_ms)<0 or not 0<=a.window_min<=1440:
        p.error("invalid size or schedule")
    if a.action == "audit":
        from q1.trace_audit import scan
        if not a.source:
            p.error("supply --source")
        report = scan(a.source)
        write(a.out,report)
        print("groups",report["group_count"],"strict",len(report["strict_complete"]),"rank",report["ranked"][:2],
              "complete except root triggers",report["clean_except_trigger"][:2])
        return 0
    if a.action == "guest":
        from q1.trace_run import guest_trace
        if not a.trace or a.timeout < 1:
            p.error("supply --trace and a positive timeout")
        a.out.mkdir(parents=True,exist_ok=True)
        dest = Path(tempfile.mkdtemp(prefix="q1-trace-",dir=a.out))
        row = guest_trace(a.trace,dest,a.timeout,kernel=a.kernel)
        write(dest/"result.json",row)
        print(dest,row["status"],row["reason"])
        return int(row["status"]!="PASS")
    if a.action == "serve":
        from q1.proxy import Recorder, serving
        from q1.trace_model import TraceModel
        from q1.trace_run import model_score
        if not a.trace:
            p.error("supply --trace")
        trace = json.loads(a.trace.read_bytes())
        rec = Recorder(a.out,TraceModel(trace))
        with serving(rec):
            print(rec.guest_config(a.out).resolve(),flush=True)
            sys.stdin.buffer.read(1)
        summary = json.loads(a.guest_summary.read_bytes()) if a.guest_summary and a.guest_summary.exists() else None
        score = model_score(trace,rec.calls,summary) if summary else model_score(trace,rec.calls)
        write(a.out/"model-check.json",score)
        return int(any(score[k] for k in ("missing","duplicate","wrong")))
    if a.action == "check":
        if not a.trace or not a.observations:
            p.error("actual observation file and input trace required")
        with a.observations.open() as f:
            rows = (json.loads(line) for line in f if line.strip())
            if a.timing_out:
                from q1.wake_timing import wake_summary
                rows = list(rows)
                write(a.timing_out, wake_summary(rows))
            score = check_wakes(json.loads(a.trace.read_bytes()), rows)
        write(a.out, score)
        print({k:v for k,v in score.items() if isinstance(v,int)})
        return int((not score["expected"] and not a.allow_empty) or any(score[k] for k in ("missed","duplicate","wrong","unexpected")))
    if a.action == "convert":
        if not a.source:
            p.error("supply the D31 checkout with --source")
        groups = a.group
        if a.regression:
            if a.audit:
                audit = json.loads(a.audit.read_bytes())
            else:
                from q1.trace_audit import scan
                audit = scan(a.source)
            groups = ["G024","G045"]  # Q033/Q036 fix the regression population of this publication.
            if not all(g in audit["groups"] for g in groups):
                p.error("Q033/Q036 regression groups missing from the publication")
        data = convert(a.source,a.agents,a.seed,a.idle_cap_ms,a.stagger_ms,groups,
                       window_min=0 if a.regression else a.window_min)
        if a.regression:
            data["regression_groups"] = groups
            data["selection_rule"] = "D35/Q033/Q036 selected receiver-side regression groups"
    else:
        data = synthetic(a.agents,a.seed,a.rate,a.fanout,a.failure_ratio)
    write(a.out,data)
    print(a.out, "agents", data["actual_agents"], "templates", len(data["groups"]),
          "known causes", sum(1 for _ in wake_expectations(data)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
