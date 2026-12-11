#!/usr/bin/env python3
"""Prepare a trace or replay it against a separately deployed experimental Portal VM."""
import argparse
from contextlib import nullcontext
import json
from pathlib import Path
import subprocess
import sys
import time

sys.dont_write_bytecode = True
from baselines.q1_portal import execute, plan_files, save
from benchmarks.core import Pending
from q1.linux_deployment import running
from q1.proxy import Recorder, serving
from q1.trace_model import TraceModel
from q1.trace_run import model_score


def portal_args(parser):
    parser.add_argument("--profile",type=Path,help="allowlisted site settings from q1/site_profile.py")
    parser.add_argument("--vm-address",help="forwarded loopback address of the dedicated experimental VM")
    parser.add_argument("--vm-credential",type=Path,help="experimental instance administrator credential file")
    parser.add_argument("--vm-project",help="experimental project ID")
    parser.add_argument("--vm-account",help="VM-only mock provider account ID")
    parser.add_argument("--vm-share",type=Path,help="per-run directory mounted read-only as /opt/q1 in the VM")
    parser.add_argument("--vm-revision",help="deployed Portal commit")
    parser.add_argument("--model-port",type=int,default=0,help="host loopback port of the VM mock provider")


def portal_trial(trace,directory,args,prepare=False,interpreter=False,linux_mode=None):
    directory.mkdir(parents=True,exist_ok=True)
    profile = json.loads(args.profile.read_bytes()) if args.profile else {}
    plan = plan_files(trace,profile)
    save(directory/"plan.json",plan)
    row = dict(status="PREPARED",actual_agents=trace["actual_agents"],route_plan_sha256=trace["route_plan_sha256"],
               portal_revision=args.vm_revision,model_port=args.model_port)
    missing = [k for k in ("profile","vm_address","vm_credential","vm_project","vm_account","vm_share","vm_revision","model_port")
               if not getattr(args,k)]
    if linux_mode and not args.vm_deployment:
        missing.append("vm_deployment")
    if prepare or missing:
        if not prepare:
            row.update(status="PENDING",reason="dedicated Portal VM inputs missing: "+", ".join(missing))
        return row
    model = TraceModel(trace,interpreter)
    start = time.monotonic_ns()
    with serving(Recorder(directory/"model",model),port=args.model_port) as recorder:
        try:
            deployment = running(args.vm_deployment,linux_mode,directory,args.timeout) if linux_mode else nullcontext({})
            with deployment as evidence:
                row.update(execute(trace,plan,directory,args.vm_address,args.vm_credential,args.vm_project,
                                   args.vm_account,args.vm_share,args.timeout,model,wait_ready=bool(linux_mode)))
            row["linux_launcher"] = evidence
        except Pending as error:
            row.update(status="PENDING",reason=str(error))
        except (KeyError,ValueError,OSError,RuntimeError,subprocess.SubprocessError) as error:
            row.update(status="FAIL",reason=str(error))
    row.update(elapsed_ns=time.monotonic_ns()-start,model=model_score(trace,recorder.calls))
    if interpreter:
        row["interpreter_steps_requested"] = sum(r["action"] in ("work","continue") for r in model.observed)
    if row["status"]=="PASS" and any(row["model"][k] for k in ("wrong","duplicate","missing")):
        row.update(status="FAIL",reason="observed model calls differ from the input trace")
    save(directory/"model-observations.json",model.observed)
    return row


if __name__=="__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action",choices=["plan","run"])
    parser.add_argument("--trace",required=True,type=Path)
    parser.add_argument("--out",required=True,type=Path)
    parser.add_argument("--timeout",type=int,default=180)
    portal_args(parser)
    args = parser.parse_args()
    row = portal_trial(json.loads(args.trace.read_bytes()),args.out,args,args.action=="plan")
    save(args.out/"result.json",row)
    print(args.out,row["status"],row.get("reason",""))
    sys.exit(int(row["status"] not in ("PASS","PREPARED")))
