"""Record the task-specific Terminal-Bench provider and replay its observed SSE bytes."""
from contextlib import contextmanager
import hashlib
from http.client import HTTPException
from q1.tcp import HTTPConnection
import json
import os
from pathlib import Path
from select import select
import subprocess
import tempfile

from benchmarks.core import ROOT
from q1.delay_audit import FIXED_TASK_PLANS, gateway_plans, timed_calls
from q1.provider_trace import read_provider_trace
from q1.metrics import read
from q1.fixed_gateway import fixed_endpoint
from q1.proxy import Provider, Recorder, ROUTES, serving
from terminal_bench import run_guest
from q1_trace import write


# Planned calls per submitted task, excluding retries.
PLANNED_CALLS = {"log-summary": 17, "regex-log": 20, "cancel-async-tasks": 29, "processing-pipeline": 45}


def provider_conflicts(path):
    with path.open() as stream:
        return [i for i, line in enumerate(stream, 1) if "error" in json.loads(line)]


@contextmanager
def provider(directory, tmp):
    serve = ROOT/"tests/guest-probes/workloads/terminal/serve.mjs"
    with (directory/"provider.log").open("w") as log:
        proc = subprocess.Popen(["node",str(serve),"--config",str(tmp/"boot.conf"),
                                 "--trace",str(directory/"provider.jsonl")],
                                stdout=subprocess.PIPE,stderr=log,text=True)
        try:
            if not select([proc.stdout],[],[],10)[0]:
                raise RuntimeError("terminal-fixed did not become ready; see provider.log")
            line = proc.stdout.readline().strip()
            prefix = "terminal-fixed listening on 127.0.0.1:"
            if not line.startswith(prefix):
                raise RuntimeError("terminal-fixed failed to start; see provider.log")
            base = f"http://127.0.0.1:{int(line[len(prefix):])}/v1"
            yield Provider("terminal-fixed",{route:base for route in ROUTES})
        finally:
            proc.terminate()
            proc.wait()
            proc.stdout.close()


def replay_score(original, replay):
    calls = original.get("calls",[])
    rows = replay.get("calls",[])
    verified = set()
    for row in rows:
        i = row.get("recorded_ordinal")
        if (type(i) is int and 0<=i<len(calls) and row.get("status")=="complete" and
                calls[i].get("status")=="complete" and row.get("sha256") and row["sha256"]==calls[i].get("sha256")):
            verified.add(i)
    ok = bool(calls) and len(verified)==len(rows)==len(calls) and not replay.get("remaining")
    return dict(status="PASS" if ok else "FAIL", recorded=len(calls), replayed=len(rows), identical=len(verified),
                reason="all recorded response digests matched" if ok else "missing, extra or unequal replay response")


def replay_requests(directory,requests,timeout):
    tape = directory/"model/calls.json"
    original = read(tape)
    replay_dir = directory/"replay"
    received = []
    # The model's routing and tool responses contain IDs from the recorded boot.
    # Reissue its actual requests to the replay endpoint, retaining those identities.
    with serving(Recorder(replay_dir,replay=tape)) as server:
        for call in original["calls"]:
            i = call["ordinal"]
            conn = HTTPConnection("127.0.0.1",server.port,timeout=timeout)
            try:
                lane = "/"+call["lane"] if call["lane"]!="guest" else ""
                conn.request("POST",lane+"/v1/"+call["route"],json.dumps(requests[i]).encode(),
                             {"Content-Type":"application/json"})
                response = conn.getresponse()
                body = response.read()
                digest = hashlib.sha256(body).hexdigest()
                received.append(dict(ordinal=i,status=response.status,bytes=len(body),sha256=digest,
                                     matches=response.status==200 and digest==call.get("sha256")))
            finally:
                conn.close()
    write(replay_dir/"received.json",received)
    score = replay_score(original,read(replay_dir/"calls.json"))
    score["client_identical"] = sum(r["matches"] for r in received)
    if score["client_identical"]!=len(original["calls"]) or any(not r.get("identical_request") for r in server.calls):
        score.update(status="FAIL",reason="replayed request or client-received response differs from the tape")
    return score


def fixed_batch(tasks, directory, timeout, switches, kernel, replay, model_delay="none", timing=None, seed=17, file_interface_v2=False, collect_only=False):
    from q1.model_limit import fixed_model_policy
    switches, _ = fixed_model_policy(len(tasks), switches, timeout=timeout)
    lane = "task-"+tasks[0].name if len(tasks)==1 else None
    requests = {}
    structural = os.getenv("AGENT_OS_STRUCTURAL_GATEWAY") == "1"
    states = {}
    if structural:
        switches = dict(switches or {}, GATEWAY_TRACE="1", MODEL_OBSERVER="calls", GATEWAY_WAITER_SNAPSHOT="1")

    def observe(ordinal, body):
        if replay:
            requests[ordinal] = body
        if structural:
            from structural_gateway import tool_states
            states[ordinal] = list(tool_states(body))

    plan_path = None
    if file_interface_v2:
        from q1.file_plan import file_plans
        plans = file_plans(tasks)
        plan_path = directory/"logical-plans.json"
        write(plan_path,plans)
        switches = dict(switches or {}, GATEWAY_WORKERS=len(tasks))

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        with fixed_endpoint(directory, tmp, model_delay, seed, timing, timeout,
                            on_request=observe if structural or replay else None, file_plans=plan_path, width=len(tasks)) as (port, rec):
            rows = run_guest(tasks,directory,rec.guest_config(tmp,switches,lane,port),timeout,kernel=kernel,
                             public_outputs=directory/"gateway-outputs.json",fixed=True,file_delivery=file_interface_v2,collect_only=collect_only,
                             drain_url=f"http://127.0.0.1:{port}/drain")
        if structural:
            write(directory/"tool-states.json", states)
        score = None
        if replay:
            write(directory/"model/requests.json",requests)
            try:
                score = replay_requests(directory,requests,timeout)
            except (KeyError,OSError,HTTPException,RuntimeError,ValueError) as err:
                score = dict(status="FAIL",reason=str(err))
        if file_interface_v2:
            if collect_only:
                expected = sum(len(plans[t.name]["rounds"]) for t in tasks)
                return rows, timed_calls(directory, expected, recorded=len(rec.calls)), score
            from q1.file_plan import audit_guest
            try:
                receipts = audit_guest(directory, tasks, plans, rows)
                write(directory/"file-interface-v2.json", receipts)
                calls = timed_calls(directory, sum(len(plans[t.name]["rounds"]) for t in tasks), recorded=len(rec.calls))
            except ValueError:
                # A strict trial keeps the first scores and measured delivery boundaries for paired review.
                write(directory/"tasks.json", rows)
                raise
            return rows,calls,score
        try:
            plans = gateway_plans(read_provider_trace(directory/"provider.jsonl"), FIXED_TASK_PLANS)
            planned = sum(2 + plans[task.name]["worker_tool_calls"] + plans[task.name]["max_final_replies"]
                          for task in tasks)
            calls = timed_calls(directory, planned, recorded=len(rec.calls), task_plans=FIXED_TASK_PLANS,
                                expected_messages={name: sum(task.name == name for task in tasks)
                                                   for name in PLANNED_CALLS},
                                guest_outputs=rows)
        except ValueError:
            # Preserve the guest result that the count exception would otherwise discard.
            write(directory/"gateway-completion.json", dict(
                effective=rows[0].get("effective") if rows else None,
                errors=[r["gateway_error"] for r in rows if r.get("gateway_error")], replay=score))
            raise
        return rows,calls,score
