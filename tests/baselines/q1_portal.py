"""Provision and drive a dedicated experimental Portal using its public instruction endpoint."""
from collections import defaultdict, deque
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from q1.tcp import HTTPConnection, HTTPSConnection
import json
from pathlib import Path
import re
import shutil
import time
from urllib.parse import urlsplit
from uuid import uuid4

from q1.trace_model import index_trace
from q1.trace import check_wakes


class Experiment:
    def __init__(self, address, credential, run):
        url = urlsplit(address)
        if (url.hostname not in ("127.0.0.1","localhost","::1") or not url.port or
            url.scheme not in ("http","https") or url.path not in ("","/") or url.username or url.query):
            raise ValueError("use the dedicated VM's forwarded loopback address")
        self.connect = HTTPSConnection if url.scheme=="https" else HTTPConnection
        self.host,self.port,self.credential,self.run = url.hostname,url.port,credential,run
        self.checked = set()

    def request(self,instruction,args,key=None):
        if instruction not in self.checked and instruction!="GetInstructionSchema":
            self.request("GetInstructionSchema",{"instruction":instruction})
            self.checked.add(instruction)
        conn = self.connect(self.host,self.port,timeout=45)
        body = dict(schema="tfi.hatg-instruction.v2",instruction=instruction,arguments=args)
        if key:
            body["idempotency_key"] = f"m7:{self.run}:{key}"
        try:
            conn.request("POST","/api/instructions/execute",json.dumps(body),{
                "Content-Type":"application/json","Authorization":"Bearer "+self.credential.read_text().strip()})
            response = conn.getresponse()
            if response.status!=200:
                raise RuntimeError(f"experimental Portal {instruction}: HTTP {response.status}")
            value = json.loads(response.read())
            if value.get("status")!="committed":
                raise RuntimeError(f"experimental Portal {instruction}: {value.get('status')}")
            return value["result"]
        finally:
            conn.close()


def plan_files(trace,profile):
    _,effects = index_trace(trace)
    plan = {"copies":trace["copies"],"route_plan_sha256":trace.get("route_plan_sha256"),
            "groups":{},"effects":{f"{s}/{t}":b for (s,t),b in effects.items()},
            "profile":profile,"source_commit":trace.get("commit")}
    for group,data in trace["groups"].items():
        plan["groups"][group] = {k:data[k] for k in ("agents","components","wires","messages","events","steps")}
        plan["groups"][group]["route_plan"] = data.get("route_plan",{})
    jobs,unresolved = arrivals(trace)
    plan["arrivals"] = dict(scheduled=len(jobs),events=sum(j[3]=="event" for j in jobs),
                            causal_events=sum(j[3]=="event" and bool(j[5]["event"].get("cause_turn_id")) for j in jobs),
                            unresolved=unresolved)
    return plan


def save(path,data):
    staged = path.with_suffix(".tmp")
    staged.write_text(json.dumps(data,separators=(",",":")))
    staged.replace(path)


def route_gate(wire):
    name = wire.lower()
    if not re.fullmatch(r"w[a-z0-9_]+", name):
        raise ValueError("invalid anonymous wire ID")
    return dict(operator_implementation="rules", selection=dict(mode="all", order_by="input", limit=None,
                conditions=[dict(operator="equals",value=True, **{"from":"packet.events.0.payload.data.q1_edges."+name})]))


def provision(api,plan,project,account,directory):
    state_path = directory/"objects.json"
    state = json.loads(state_path.read_bytes()) if state_path.exists() else dict(lineages={},nodes={},wires={})
    state.setdefault("gate_inputs",{})
    def ensure(table,key,instruction,args,field):
        if key not in state[table]:
            state[table][key] = api.request(instruction,args,key=table+"/"+key)[field]
            save(state_path,state)
        return state[table][key]
    for copy in plan["copies"]:
        ns,g = copy["instance"],copy["template"]
        prefix,group_key = ns+"/",f"{ns}/{g}"
        group = plan["groups"][g]
        lineage = ensure("lineages",group_key,"CreateLineage",
                         dict(project_id=project,title=f"M7 {api.run} {group_key}"),"lineage_id")
        pending = {a["agent_id"]:a for a in group["agents"]}
        while pending:
            before = len(pending)
            for ident,a in list(pending.items()):
                parent = a["parent_agent_id"]
                if parent in pending:
                    continue
                runtime = plan["profile"]["settings"]
                settings = {k:runtime[k] for k in ("model","reasoning_effort","collaboration_mode") if runtime.get(k)}
                args = dict(lineage_id=lineage,title=f"M7 {prefix}{ident}",provider=runtime.get("backend","codex"),
                            account_id=account)
                old = state["nodes"].get(prefix+str(parent))
                if old and a["fork_context"]:
                    args.update(source_resident_id=old,fork_mode="full")
                    resident = ensure("nodes",prefix+ident,"ForkResident",args,"resident_id")
                else:
                    resident = ensure("nodes",prefix+ident,"CreateResident",args,"resident_id")
                injection = plan["profile"]["injection"]
                settings["prompt_injection"] = ({"preset":injection["preset"]} if injection["preset"]!="custom" else
                                                 {p["id"]:p["choice"] for p in injection["parts"]})
                api.request("UpdateResidentSettings",dict(resident_id=resident,changes=settings),key="settings/"+prefix+ident)
                del pending[ident]
            if before==len(pending):
                raise ValueError("cyclic fork ancestry in experimental group")
        for c in group["components"]:
            ident,kind = c["component_id"],c["kind"]
            config = {}
            if kind=="event_source":
                # Every published event is injected by its recorded source and time, including timers.
                config = {"event_type":"manual.triggered"}
            elif kind=="effect":
                targets = [w for w in group["wires"] if w["source"]==ident and w["kind"]=="target"]
                if targets:
                    config = {"script":'DeliverMessage resident_id="\u0024{endpoint.target}" '
                              +'message="\u0024{event.payload.data.'+ident+'}"'}
            ensure("nodes",prefix+ident,"CreateComponent",dict(lineage_id=lineage,kind=kind,
                   title=f"M7 {prefix}{ident}",config=config),"component_id")
        for w in group["wires"]:
            source,target = (state["nodes"].get(prefix+w[k]) for k in ("source","target"))
            if not source or not target:
                raise ValueError("experimental wire endpoint outside selected topology")
            params = dict(lineage_id=lineage,source=source,target=target,kind=w["kind"])
            params.update({k:w[k] for k in ("source_port","target_port") if w[k]})
            if w["kind"]=="route":
                key = prefix+w["wire_id"]
                gate = ensure("nodes",key+"/gate","CreateComponent",dict(lineage_id=lineage,kind="filter",
                              title="M7 "+key,config=route_gate(w["wire_id"])),"component_id")
                incoming = dict(lineage_id=lineage,kind="route",source=source,target=gate)
                if w["source_port"]:
                    incoming["source_port"] = w["source_port"]
                ensure("gate_inputs",key,"CreateWire",incoming,"wire_id")
                params.pop("source_port",None)
                params["source"] = gate
            ensure("wires",prefix+w["wire_id"],"CreateWire",params,"wire_id")
        diagnostics = api.request("GetLineageDiagnostics",{"lineage_id":lineage})
        if diagnostics.get("runnable") is False or any(d.get("severity")=="error" for d in diagnostics["diagnostics"]):
            raise ValueError("experimental Lineage rejected its published topology: "+group_key)
    return state


def arrivals(trace):
    jobs,unresolved = [],[]
    owners = {(c["instance"],t["turn_id"]):t["agent_id"] for c in trace["copies"]
              for t in trace["groups"][c["template"]]["turns"]}
    for c in trace["copies"]:
        ns,g,offset = c["instance"],c["template"],c["offset_ms"]
        group = trace["groups"][g]
        def add(at,kind,ident,data,issue=None):
            if at is None or issue:
                unresolved.append(dict(instance=ns,id=ident,kind=kind,reason=issue or "arrival time unavailable"))
            else:
                jobs.append((offset+at,ns,g,kind,ident,data))
        event_steps = defaultdict(dict)
        by_step = {}
        for step in group["steps"]:
            event_steps[step["event_id"]][step["step_id"]] = by_step[step["step_id"]] = step
        by_message = {t["trigger_message_id"]:t for t in group["turns"] if t.get("trigger_message_id")}
        by_event = defaultdict(list)
        for t in group["turns"]:
            step = by_step.get(t.get("trigger_step_id"))
            if step:
                by_event[step["event_id"]].append(t)
            if not t.get("trigger_step_id") and not t.get("trigger_message_id"):
                add(t["at_ms"],"external",t["turn_id"],t)
        for m in group["messages"]:
            t = by_message.get(m["message_id"])
            if not m.get("sender_turn_id") and t and not t.get("trigger_step_id"):
                add(m["at_ms"],"message",m["message_id"],t)
            elif not t and not m.get("receiver_turn_id"):
                add(m["at_ms"],"message",m["message_id"],None,"no linked receiver turn in the selected groups")
        sources = {c["component_id"] for c in group["components"] if c["kind"]=="event_source"}
        for e in group["events"]:
            ident = e["event_id"]
            steps = event_steps[ident]
            roots = {s["node"] for s in steps.values() if s["kind"]=="event" and s["node"] in sources}
            source = e.get("source_component_id") or (next(iter(roots)) if len(roots)==1 else None)
            parent = e.get("cause_turn_id")
            owner = owners.get((ns,parent))
            issue = None
            if source not in sources:
                issue = "event source unavailable"
            elif parent and not owner:
                issue = "causal turn outside the selected groups"
            elif parent and e["type"] not in EVENT_STATES:
                issue = "unsupported causal event type"
            elif not parent and e.get("cause")=="execution":
                issue = "execution event lacks a causal turn"
            data = dict(event=e,turns=by_event[ident],edges=group["route_plan"].get(ident,[]),
                        source=source,steps=steps,parent_agent=owner)
            add(e["at_ms"],"event",ident,data,issue)
    return sorted(jobs,key=lambda j:j[:5]),unresolved


def timestamp(value):
    if isinstance(value,str) and value:
        try:
            return datetime.fromisoformat(value.replace("Z","+00:00")).timestamp()
        except ValueError:
            return None


FINISHED = frozenset(("completed","failed","cancelled","done","succeeded","rejected"))
EVENT_STATES = {"agent.work_finished":FINISHED, "agent.work_failed":{"failed"}, "agent.work_cancelled":{"cancelled"}}


def paths_finished(api,lineage,path,remaining):
    while True:
        remaining()
        args = dict(lineage_id=lineage,trigger_path_id=path,limit=200)
        result = api.request("GetTriggerPath",args)
        if result["path"]["status"] in ("completed","failed","cancelled"):
            break
        time.sleep(.1)
    fields = {f:[] for f in ("steps","edges","executions","execution_links")}
    while True:
        offsets = set()
        for field,rows in fields.items():
            page = result[field]
            rows.extend(page["items"])
            if page["next_offset"] is not None:
                offsets.add(page["next_offset"])
        if not offsets:
            return fields
        remaining()
        args["offset"] = min(offsets)
        result = api.request("GetTriggerPath",args)


def observed_inputs(api,trace,state,path_inputs,direct,remaining,agents=None,seen=None):
    # Query only Residents created for this experiment. Never persist a conversation or its text.
    observations = []
    for c in trace["copies"]:
        ns,g = c["instance"],trace["groups"][c["template"]]
        senders = {m["message_id"]:m.get("sender_agent_id") for m in g["messages"] if m.get("sender_turn_id")}
        for a in g["agents"]:
            agent = a["agent_id"]
            if agents is not None and (ns,agent) not in agents:
                continue
            rid = state["nodes"][ns+"/"+agent]
            remaining()
            page = api.request("GetConversation",dict(resident_id=rid,history_limit=200))
            while True:
                for message in page["messages"]:
                    if message.get("role")!="user":
                        continue
                    mid = message["message_id"]
                    text = " ".join(p.get("text","") for p in message.get("content_parts",[]) if p.get("type")=="text")
                    m = re.search(r"\bQ1_TURN ([A-Za-z0-9-]+) (T[A-Za-z0-9-]+)(?: Q1_CAUSE ([A-Za-z0-9-]+))?",text)
                    turn = m[2] if m and m[1]==ns else "unplanned"
                    cause,step = direct.get(mid),path_inputs.get(mid)
                    if cause is None and m and m[3] and m[3] in senders:
                        expected_sender = state["nodes"].get(ns+"/"+str(senders[m[3]]))
                        if message.get("author_id")==expected_sender:
                            cause = m[3]
                    remaining()
                    info = api.request("GetInputState",dict(resident_id=rid,message_id=mid,include_execution_diagnostics=True))["input_state"]
                    diag = info.get("execution_diagnostics") or {}
                    submission = diag.get("submission") or {}
                    began = timestamp(submission.get("started_at")) or timestamp(info.get("started_at"))
                    finished = timestamp(submission.get("finished_at")) or timestamp(info.get("finished_at"))
                    arrived = timestamp(message.get("created_at"))
                    execution = next((v for v in (diag.get("execution_id"),(info.get("work") or {}).get("execution_id"),
                                                  info.get("execution_id")) if v and v!="unknown"),None)
                    row = dict(instance=ns,agent_id=agent,turn_id=turn,trigger_message_id=cause,
                        trigger_step_id=step,state=info.get("state"),execution_id=execution,
                        wake_latency_ms=None if began is None or arrived is None else (began-arrived)*1000,
                        elapsed_ns=None if finished is None or arrived is None else round((finished-arrived)*1e9))
                    observations.append(row)
                    if seen is not None:
                        seen[ns,agent,mid] = row
                if not page.get("next_cursor"):
                    break
                remaining()
                page = api.request("ListMessages",dict(resident_id=rid,cursor=page["next_cursor"],limit=200))
    return observations


def drive_arrivals(jobs, observe, dispatch, remaining, start, causal):
    scheduled = deque(jobs)
    waiting = []
    finished = {}
    future = None
    poll_after = start
    with ThreadPoolExecutor(max_workers=1) as reader:
        while scheduled or waiting:
            remaining()
            now = time.monotonic()
            while scheduled and start+scheduled[0][0]/1000<=now:
                job = scheduled.popleft()
                if job[3]=="event" and job[5]["event"].get("cause_turn_id"):
                    waiting.append(job)
                else:
                    dispatch(job)
                remaining()
            if future is not None and future.done():
                for row in future.result():
                    if row["execution_id"] and row["state"] in FINISHED:
                        finished[row["instance"],row["agent_id"],row["turn_id"]] = row
                future = None
                poll_after = time.monotonic()+.1
            pending = []
            for job in waiting:
                _,ns,_,_,ident,obj = job
                event = obj["event"]
                row = finished.get((ns,obj["parent_agent"],event["cause_turn_id"]))
                if row is None:
                    pending.append(job)
                    continue
                allowed = row["state"] in EVENT_STATES[event["type"]]
                causal.append(dict(instance=ns,event=ident,parent=event["cause_turn_id"],state=row["state"],
                                   execution_id=row["execution_id"],matched=allowed))
                if allowed:
                    dispatch(job)
            waiting = pending
            now = time.monotonic()
            if waiting and future is None and now>=poll_after:
                agents = {(j[1],j[5]["parent_agent"]) for j in waiting}
                future = reader.submit(observe,agents)
            if waiting or scheduled:
                delay = max(0,start+scheduled[0][0]/1000-now) if scheduled else .1
                time.sleep(min(delay,.05 if waiting else .1))


def replay(api,trace,state,directory,timeout):
    direct,paths,wakes,gaps,causal = {},[],[],[],[]
    path_inputs = {}
    seen = {}
    jobs,unresolved = arrivals(trace)
    expected_turns = sum(len(trace["groups"][c["template"]]["turns"]) for c in trace["copies"])
    expected_events = sum(len(trace["groups"][c["template"]]["events"]) for c in trace["copies"])
    expected_causal = sum(j[3]=="event" and bool(j[5]["event"].get("cause_turn_id")) for j in jobs)
    start = time.monotonic()
    def remaining():
        if time.monotonic()-start >= timeout:
            raise TimeoutError("experimental Portal replay deadline")
    def mark(scope,t):
        return f"Q1_TURN {scope} {t['turn_id']}"

    def dispatch(job):
        remaining()
        _,ns,g,kind,ident,obj = job
        key = f"{ns}/{ident}"
        if kind!="event":
            recipient = state["nodes"][f"{ns}/{obj['agent_id']}"]
            msg = {"content_parts":[{"type":"text","text":mark(ns,obj)}]}
            r = api.request("DeliverMessage",dict(resident_id=recipient,message=msg),key=key)
            direct[r["message_id"]] = ident if kind=="message" else None
            return
        payload = dict(recorded_event=ident,route_plan_sha256=trace["route_plan_sha256"],
                       q1_edges={edge["wire_id"].lower():True for edge in obj["edges"] if edge["wire_id"]},
                       turns=[mark(ns,t) for t in obj["turns"]])
        triggered = {t["trigger_step_id"]:t for t in obj["turns"]}
        for edge in obj["edges"]:
            src = obj["steps"].get(edge["from_step_id"],{})
            t = triggered.get(edge["to_step_id"])
            if t and src.get("kind")=="effect":
                field = src["node"]
                if field in payload and payload[field]!=mark(ns,t):
                    raise ValueError("ambiguous effect recipient markers for "+key)
                payload[field] = mark(ns,t)
        lineage = state["lineages"][f"{ns}/{g}"]
        args = dict(lineage_id=lineage,event_source_id=state["nodes"][ns+"/"+obj["source"]],payload=payload)
        path = api.request("TriggerEvent",args,key=key)["trigger_path_id"]
        paths.append((lineage,path,ns,key,obj))

    def observe(agents=None):
        return observed_inputs(api,trace,state,path_inputs.copy(),direct.copy(),remaining,agents,seen)

    deadline = None
    checked = 0
    aux = set(state["gate_inputs"].values())
    try:
        drive_arrivals(jobs,observe,dispatch,remaining,start,causal)
        for lineage,path,ns,key,obj in paths:
            observed = paths_finished(api,lineage,path,remaining)
            actual = [e["wire_id"] for e in observed["edges"] if e["wire_id"] and e["wire_id"] not in aux]
            expected = [state["wires"][ns+"/"+e["wire_id"]] for e in obj["edges"] if e.get("wire_id")]
            checked += 1
            if sorted(expected)!=sorted(actual):
                gaps.append(key)
                continue
            for step in observed["steps"]:
                if step["kind"]!="resident" or not step.get("input_message_id"):
                    continue
                candidates = [k for k,s in obj["steps"].items() if s["kind"]=="resident" and
                              state["nodes"].get(ns+"/"+str(s["node"]))==step["node_id"]]
                if len(candidates)==1:
                    path_inputs[step["input_message_id"]] = candidates[0]
        while True:
            wakes = observe()
            if len(wakes)>=expected_turns and all(w["state"] in FINISHED for w in wakes):
                break
            if (unresolved or any(not c["matched"] for c in causal)) and all(w["state"] in FINISHED for w in wakes):
                break
            time.sleep(.2)
    except TimeoutError as exc:
        deadline = str(exc)
        wakes = list(seen.values())
    actual_wakes = [w for w in wakes if w["execution_id"]]
    score = check_wakes(trace,actual_wakes)
    executions = defaultdict(set)
    for w in actual_wakes:
        executions[w["execution_id"]].add((w["instance"],w["turn_id"]))
    score["shared_executions"] = sum(len(turns)>1 for turns in executions.values())
    score["status"] = ("PENDING" if deadline or not score["expected"] or len(actual_wakes)<expected_turns else
                       "FAIL" if any(score[k] for k in ("duplicate","wrong","unexpected","shared_executions","missed")) else "PASS")
    if (gaps or any(not c["matched"] for c in causal) or (score["wrong"] and not deadline) or
            any(score[k] for k in ("duplicate","unexpected","shared_executions"))):
        status,reason = "FAIL","actual route, causal execution state or wake identity differs from trace"
    elif deadline or unresolved or checked!=expected_events or len(actual_wakes)!=len(wakes):
        status,reason = "PENDING",deadline or "incomplete arrival, path or execution evidence; see portal-observations.json"
    elif score["missed"] or len(actual_wakes)<expected_turns:
        status,reason = "FAIL","submitted triggers left planned turns unobserved"
    else:
        status,reason = "PASS",""
    save(directory/"portal-observations.json",dict(inputs=wakes,causal=causal,unresolved=unresolved,
                                                   route_mismatches=gaps,elapsed_s=time.monotonic()-start))
    return dict(status=status,reason=reason,delivered=len(direct),paths=len(paths),paths_checked=checked,
                expected_events=expected_events,causal_events_requested=expected_causal,
                causal_events_matched=sum(c["matched"] for c in causal),unresolved=len(unresolved),
                route_mismatches=gaps,wake_check=score)


def execute(trace,plan,directory,address,credential,project,account,share,timeout,model,wait_ready=False):
    directory.mkdir(parents=True,exist_ok=True)
    run_file = directory/"run-id"
    if not run_file.is_file():
        run_file.write_text(uuid4().hex)
    api = Experiment(address,credential,run_file.read_text().strip())
    if wait_ready:
        until = time.monotonic()+min(timeout,60)
        while True:
            try:
                api.request("GetInstructionSchema",{"instruction":"GetLineageDiagnostics"})
                break
            except ConnectionError:
                if time.monotonic()>=until:
                    raise TimeoutError("experimental Portal VM did not become ready")
                time.sleep(.25)
    state = provision(api,plan,project,account,directory)
    model.nodes,model.run = state["nodes"],api.run
    # Mounted read-only at /opt/q1 in the experimental VM. Its own Resident authenticates each effect.
    shutil.copyfile(Path(__file__).with_name("q1_effect.py"),share/"q1_effect.py")
    save(share/"run.json",dict(run=api.run,nodes=state["nodes"],effects=plan["effects"],
                               agents={f"{c['instance']}/{t['turn_id']}":t["agent_id"] for c in trace["copies"]
                                       for t in trace["groups"][c["template"]]["turns"]}))
    start = time.monotonic_ns()
    result = replay(api,trace,state,directory,timeout)
    return dict(result,start_ns=start,end_ns=time.monotonic_ns())
