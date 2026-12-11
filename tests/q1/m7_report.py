"""Render the five M7 acceptance tables from saved observations only."""
import csv
import re
import shlex
from pathlib import Path
import statistics

from q1.grading import summary as grading_summary

from q1.linux_modes import MODES, conditions
from q1.metrics import percentile, read, trace_clocks
from q1.m7_run import TASK_SIZES, TRACE_SIZES
from q1.terminal_fixed import replay_score
from q1.terminalbench import SUITE
from q1_trace import write


TABLES = ("1-performance","2-quality","3-ablation","4-motivation","5-linux-extensions")
FIELDS = ("load","size","system","condition","metric","statistic","value","unit","status","reason","source","reproduce","transport")
METRICS = dict(wall_ns="ns",model_wait_ns="ns",system_ns="ns",throughput_per_s="completed/s",
               adjusted_wall_ns="ns",adjusted_throughput_per_s="completed/s",
               latency_p99_ns="ns",cpu_ns="CPU ns",peak_rss_bytes="bytes",calls="requests",
               input_tokens="tokens",output_tokens="tokens")
TRACE_CLOCKS = {"wire_model_ns":"ns", "wire_placeholder_model_ns":"ns", "wire_placeholder_model_fraction":"fraction"}
for prefix in ("guest_", "observed_guest_"):
    for part in ("wall_ns", "model_ns", "tool_ns", "system_ns", "placeholder_model_ns", "placeholder_model_fraction"):
        TRACE_CLOCKS[prefix+part] = "fraction" if part.endswith("fraction") else "ns"
COUNTERS = dict(scheduler_decisions="decisions",peak_wait_edges="edges",interpreter_steps="steps",
                interpreter_duration_ns="ns",interpreter_workers="workers",interpreter_bytes="bytes")
from q1.dependencies import DEPENDENCY_METRICS

ABLATION = {"no-wait":dict(wake_p99_ns="ns",invalid_wakes="wakes",**DEPENDENCY_METRICS),
            "no-context":dict(copied_bytes="bytes",context_build_ns="ns",guest_peak_bytes="bytes",turn_system_p99_ns="ns"),
            "no-model":dict(model_wait_ns="ns",observed_guest_model_ns="ns",first_token_p50_ns="ns",connections="connections")}
MISSING = dict(adjusted_wall_ns="same-window vCPU run-queue wait counters unavailable",
               adjusted_throughput_per_s="same-window vCPU run-queue wait counters unavailable",
               model_wait_ns="model intervals or complete decomposition coverage unavailable",
               system_ns="complete model-time decomposition unavailable",input_tokens="input usage missing on the wire",
               output_tokens="output usage missing on the wire",latency_p99_ns="turn or task latency samples unavailable",
               cpu_ns="host process accounting unavailable",peak_rss_bytes="concurrent RSS samples unavailable")


for name in TRACE_CLOCKS:
    MISSING[name] = ("receiver interval or usage-source coverage unavailable" if name.startswith("wire_") else
                     "guest did not emit a complete wall partition" if name.startswith("guest_") else
                     "guest did not emit its observed wall partition")


def numeric(v):
    return type(v) in (int,float)


def workload(row):
    if row.get("workload_sha256"):
        return row["workload_sha256"]
    if row.get("upstream_commit") and row.get("task_order"):
        return row["upstream_commit"],tuple(row["task_order"])


def delay_group(row):
    if row.get("model_source") not in ("fixed-tool-calls","terminal-fixed"):
        return ""
    mode = row.get("model_delay","none")
    if mode=="empirical":
        return f"empirical/{row.get('timing_sha256')}/seed={row.get('seed')}"
    return mode


D44 = "TCP_NODELAY"
LEGACY_TRANSPORT = "提供方未关闭 Nagle"
D44_PENDING = LEGACY_TRANSPORT + "，首输出、等模型时间及连接复用比较待 D44 同口径重测"


def transport_sensitive(load, condition, metric):
    if condition.split(" ", 1)[0] == "no-model":
        return True
    if "first_token" in metric or "first_output" in metric or metric in ("connections", "request_connections"):
        return True
    return load in ("tasks", "linux-cohort") and (
        ("model" in metric and (metric.endswith("_ns") or "wait" in metric))
        or metric in ("system_ns", "non_model_ns", "mean_task_non_model_ns"))


def comparable(row,ref,extensions):
    if (not ref or row["status"]!="MEASURED" or ref["status"]!="MEASURED" or not workload(row) or
            workload(row)!=workload(ref) or row.get("trial")!=ref.get("trial") or row.get("seed")!=ref.get("seed") or
            row.get("model_source")!=ref.get("model_source") or row.get("batch")!=ref.get("batch") or
            delay_group(row)!=delay_group(ref) or row.get("transport")!=ref.get("transport")):
        return False
    if extensions:
        return bool(row.get("linux_effective") and ref.get("linux_effective") and
                    row.get("linux_target")==ref.get("linux_target"))
    return bool(row.get("switch_verified") and ref.get("switch_verified"))


class Report:
    def __init__(self,directory,output=None,imports=()):
        self.root = directory.resolve()
        self.output = (output or directory).resolve()
        self.imports = imports
        self.import_command = None
        self.plan = read(directory/"manifest.json")
        self.jobs = self.plan["jobs"]
        self.tables = [[] for _ in TABLES]
        self.trials = []
        self.trial_transport = {}
        self.import_transport = None
        for name,job in self.jobs.items():
            for run_path in sorted((directory/job["directory"]).glob("q1-*/run.json")):
                run = read(run_path)
                for record in run["trials"]:
                    if record["warmup"]:
                        continue
                    folder = run_path.parent/record.get("directory","{size}-{side}-{variant}-{trial}".format(**record))
                    row = read(folder/"result.json")
                    transport = D44 if run.get("host", {}).get("provider_tcp_nodelay") is True else LEGACY_TRANSPORT
                    self.trial_transport[folder/"result.json"] = transport
                    self.trials.append(dict(row,transport=transport,load=name.split("-",1)[0],batch=run_path.parent,folder=folder,
                                            source=folder/"result.json",command=run["command"],
                                            kernel_digest=run.get("kernel_sha256") or job.get("kernel_sha256")))

    def rows(self,load,size,side,variant="full"):
        return [r for r in self.trials if (r["load"],r["size"],r["side"],r["variant"])==(load,size,side,variant)]

    def put(self,table,dimensions,metric,value,unit,*,stat="observed",status="MEASURED",reason="observed",
            paths=(),cmd=None):
        paths = list(dict.fromkeys(paths)) or [self.root/"manifest.json"]
        markers = {self.trial_transport[p] for p in paths if p in self.trial_transport}
        if markers:
            transport = D44 if markers == {D44} else LEGACY_TRANSPORT
        elif self.import_transport is not None:
            transport = self.import_transport
        else:
            transport = D44 if self.plan.get("host", {}).get("provider_tcp_nodelay") is True else LEGACY_TRANSPORT
        if (value is not None and status in ("MEASURED", "PASS") and transport != D44
                and transport_sensitive(dimensions[0], dimensions[3], metric)):
            status, reason = "PENDING", reason + "；" + D44_PENDING
        if value is None:
            if status in ("MEASURED","PASS"):
                status = "PENDING"
            value = status
        sources = [str(p.resolve().relative_to(self.output)) if p.resolve().is_relative_to(self.output)
                   else str(p.resolve()) for p in paths]
        for p in paths:
            if not p.is_file():
                raise ValueError(f"missing raw source {p}")
        self.tables[table].append(dict(zip(FIELDS,(*dimensions,metric,stat,value,unit,status,reason,
                                          " | ".join(sources),cmd or self.import_command or self.plan["command"],transport),strict=True)))

    def gap(self,load,size,side):
        sizes = self.plan["task_sizes" if load=="tasks" else "trace_sizes"]
        if size not in sizes:
            return "SKIP","size outside this run's selected grid"
        base = "codex" if load=="tasks" else "portal"
        job = self.jobs.get(load+"-"+side)
        if not job and side in dict(conditions(["linux-ext"],None,load)):
            job = self.jobs.get(load+"-linux-ext")
        if job:
            if job["status"] in ("SKIP","PENDING","FAIL"):
                return job["status"],job["reason"]
            if job["status"]!="PASS":
                return "FAIL",job["reason"]
            return "SKIP","condition outside the requested side or Linux mode selection"
        if load=="trace" and side!="guest":
            return "SKIP","D39 runs multi-agent traces on the guest only"
        if load=="tasks" and side!= "guest" and self.plan.get("fixed_provider"):
            return "SKIP","logged-in Linux task model excluded from fixed-provider run"
        return "SKIP",f"{side} outside the selected systems ({base} is the unextended Linux baseline)"

    def detail(self,rows,load,size,side):
        if not rows:
            return self.gap(load,size,side)
        bad = [r for r in rows if r["status"]!="MEASURED"]
        if not bad:
            return "PENDING","required observation unavailable"
        status = "FAIL" if any(r["status"] not in ("PENDING","SKIP") for r in bad) else bad[0]["status"]
        return status," | ".join(dict.fromkeys(r.get("reason") or r["status"] for r in bad))

    def point(self,load,size,side):
        rows = self.rows(load,size,side)
        groups = {}
        for row in rows:
            digest = row.get("kernel_digest") if side=="guest" else None
            batch = row["batch"] if side=="guest" and not digest else None
            groups.setdefault((digest,batch,row.get("model_source"),delay_group(row),row.get("transport", LEGACY_TRANSPORT)),[]).append(row)
        if not groups:
            self.point_samples(load,size,side,[],None)
        for (digest,batch,_,delay,_transport), samples in groups.items():
            label = "kernel "+digest[:12] if digest else "run "+batch.name if batch else None
            self.point_samples(load,size,side,samples,label)

    def point_samples(self,load,size,side,rows,build):
        measured = [r for r in rows if r["status"]=="MEASURED"]
        paths = [r["source"] for r in rows]
        if load == "trace":
            for r in measured:
                summary = r["folder"]/"guest-summary.json"
                wire = r["folder"]/"model/calls.json"
                paths.extend(p for p in (summary,wire) if p.is_file())
                if "wire_model_ns" not in r and not r.get("observations",{}).get("model",{}).get("retries"):
                    raw = read(summary,{})
                    obs = r.get("observations",{})
                    r.update(trace_clocks(raw,read(wire,{}).get("calls"),raw.get("host_start_ns",obs.get("start_ns")),
                                          raw.get("host_end_ns",obs.get("end_ns"))))
        args = dict(paths=paths,cmd=" && ".join(dict.fromkeys(r["command"] for r in rows)) or None)
        gap,why = self.detail(rows,load,size,side)
        source = ", ".join(sorted({r.get("model_source","unspecified") for r in measured})) or "full"
        if load=="trace" and measured:
            source += " / "+self.plan.get("trace_selection","D31 input selection")
        if load=="tasks" and measured and delay_group(measured[0]):
            source += " / delay="+delay_group(measured[0])
        if build:
            source += " / "+build
        d = (load,size,side,source)
        if load=="tasks" and measured:
            names = {task for r in measured for task in r.get("task_order",[]) if task in SUITE}
            self.put(0,d,"original_tasks",len(names),"distinct tasks",reason=", ".join(sorted(names)) or "no task roster",**args)
        for r in rows:
            window = r.get("window")
            if window:
                self.trace_window(d,r,window)
        metrics = METRICS | (TRACE_CLOCKS | {"recorded_output_tokens_per_s":"verified output tokens/s","guest_peak_bytes":"bytes"} if load=="trace" else {})
        for key,unit in metrics.items():
            evidence = args
            if key.startswith("adjusted_") and load=="tasks" and side!="guest":
                self.put(0,d,key,None,unit,stat="all statistics",status="SKIP",
                         reason="native CLI workload has no guest vCPU",**args)
                continue
            if key.startswith("adjusted_"):
                counters = [r["folder"]/("vcpu-window.json" if load=="trace" else "process/vcpu-window.json") for r in rows]
                evidence = dict(args,paths=paths+[p for p in counters if p.is_file()])
            values = [r[key] for r in measured if numeric(r.get(key))]
            if not values:
                self.put(0,d,key,None,unit,stat="all statistics",status="PENDING" if measured else gap,
                         reason=MISSING.get(key,"metric unavailable") if measured else why,**evidence)
                continue
            mean = statistics.mean(values)
            dev = statistics.stdev(values) if len(values)>1 else None
            for stat,v,u in (("samples",len(values),"trials"),("median",statistics.median(values),unit),
                             ("p99",percentile(values,.99),unit),("sample SD",dev,unit),
                             ("CV",dev/abs(mean) if dev is not None and mean else None,"ratio")):
                self.put(0,d,key,v,u,stat=stat,reason="requires two measured trials" if len(values)<2 and v is None
                         else "mean is zero" if v is None else "non-warmup samples",**evidence)
        known = [r for r in rows if r["interference"] in ("clean","disturbed")]
        for key,vs in (("disturbed_fraction",known),("unclassified_fraction",rows)):
            label = "disturbed" if key=="disturbed_fraction" else "unknown"
            value = sum(r["interference"]==label for r in vs)/len(vs) if vs else None
            self.put(0,d,key,value,"fraction",status="MEASURED" if vs else "PENDING" if rows else gap,
                     reason=("classified host observations" if known and vs==known else "attempted trials") if vs else
                     ("no classified host observation" if rows else why),
                     paths=[r["folder"]/"host.json" for r in rows],cmd=args["cmd"])

    def trace_window(self,dimensions,row,window):
        d = (*dimensions[:3],f"D37 window / seed={row['seed']} trial={row['trial']}")
        if row.get("kernel_digest"):
            d = (*d[:3],d[3]+" / kernel "+row["kernel_digest"][:12])
        args = dict(paths=[row["source"]],cmd=row["command"])
        for key in ("start_ms","end_ms","duration_ms"):
            self.put(0,d,"window_"+key,window[key],"ms",reason="original publication timeline",**args)
        for scope in ("publication","templates"):
            for metric,numbers in window[scope].items():
                for stat,value in numbers.items():
                    self.put(0,d,scope+"_"+metric,value,"fraction" if stat=="fraction" else "records",
                             stat=stat,reason="unreplicated 24-hour publication or selected templates",**args)
        for metric,value in window["replay"].items():
            self.put(0,d,"replay_"+metric,value,"records",reason="placed window plan",**args)
        self.put(0,d,"ambiguous_untimed_model_segments",window["ambiguous_untimed_model_segments"],"segments",
                 reason="untimed segments of turns straddling a boundary",**args)
        elapsed = row.get("wall_ns") if row["status"]=="MEASURED" else None
        fits = elapsed<=(window["duration_ms"]+60000)*10**6 if elapsed is not None else None
        self.put(0,d,"completed_within_window_plus_60s",None if fits is None else int(fits),"boolean",
                 status="PENDING" if fits is None else "PASS" if fits else "FAIL",
                 reason="completion unavailable" if fits is None else "measured replay wall against window plus 60 seconds",**args)

    def ceiling(self,load,side):
        rows = [r for r in self.trials if r["load"]==load and r["side"]==side and r["variant"]=="full"]
        good = [r for r in rows if r["status"]=="MEASURED"]
        high = max((r["size"] for r in good),default=None)
        d = (load,"grid",side,"Linux capacity")
        sources = [r["source"] for r in rows]
        self.put(0,d,"largest_completed_size",high,"agents" if load=="trace" else "tasks",
                 reason="largest measured completion" if good else "no completed Linux trial",paths=sources)
        failures = []
        for r in rows:
            if r["status"]!="FAIL" or (high is not None and r["size"]<=high):
                continue
            details = [r.get("reason",""),*(t.get("reason","") for t in read(r["folder"]/"tasks.json",[]))]
            symptom = " | ".join(dict.fromkeys(s for s in details if s))
            if re.search(r"out of memory|\boom\b|resource temporarily unavailable|timed?\s*out|timeout|cannot allocate",
                         symptom,re.I):
                failures.append((r,symptom))
        first = min(failures,key=lambda pair:pair[0]["size"]) if failures else None
        self.put(0,d,"first_observed_capacity_failure",first[0]["size"] if first else None,
                 "agents" if load=="trace" else "tasks",reason=first[1] if first else "no larger trial with an observed resource or deadline failure",
                 paths=[first[0]["source"]] if first else sources,cmd=first[0]["command"] if first else None)

    def quality(self,load,size,side):
        trials = self.rows(load,size,side)
        d = (load,size,side,"full")
        gap,why = self.detail(trials,load,size,side)
        args = dict(paths=[r["source"] for r in trials],cmd=" && ".join(dict.fromkeys(r["command"] for r in trials)) or None)
        if load=="tasks":
            files = [(r,r["folder"]/"tasks.json") for r in trials if r.get("model_source")!="gateway-fixture"]
            outcomes = [(r,p,t) for r,p in files for t in read(p,[])]
            for task in SUITE:
                submitted = [(p,t) for _,p,t in outcomes if t.get("task")==task]
                checks = [(p,t) for p,t in submitted if t.get("completed")]
                statuses = [t["passed"] for _,t in checks if type(t.get("passed")) is bool]
                complete = bool(submitted) and len(submitted)==len(statuses)
                for key,v,u in (("upstream_pass_rate",sum(statuses)/len(submitted) if complete else None,"fraction"),
                                ("submitted",len(submitted) if submitted else None,"tasks"),
                                ("upstream_checked",len(statuses) if submitted else None,"outputs")):
                    self.put(1,(*d[:3],task),key,v,u,status="MEASURED" if v is not None else
                             "PENDING" if submitted else "SKIP" if outcomes else gap,
                             reason="original Terminal-Bench checks and submission identities" if v is not None else
                             "some submitted tasks lack checker outputs" if submitted else
                             "no completed output for this task at this size" if outcomes else why,
                             paths=[p for p,_ in submitted] or args["paths"],cmd=args["cmd"])
                outcomes_for_task = [t for _,t in submitted]
                grade = grading_summary(outcomes_for_task)
                fixed = any(r.get("model_source") in ("terminal-fixed","fixed-tool-calls") and t.get("task")==task for r,_,t in outcomes)
                fields = ["after_recheck_pass_rate","unstable_checks"]
                if fixed:
                    fields.extend(("reference_compared","reference_equal_count","checker_timing","fixed_answer_errors"))
                for key in fields:
                    value = grade[key]
                    state = "PENDING" if value is None else "FAIL" if key=="fixed_answer_errors" and value else "MEASURED"
                    self.put(1,(*d[:3],task),key,value,"fraction" if key.endswith("rate") else "tasks",status=state,
                             reason="D41 archived answer and host checker" if value is not None else
                                    "missing D41 checker record for this task and condition",
                             paths=[p for p,_ in submitted] or args["paths"],cmd=args["cmd"])
            for r in trials:
                score = r.get("replay")
                if score:
                    artifacts = ([r["folder"]/"replay-check.json"] if (r["folder"]/"replay-check.json").exists() else
                                 [r["folder"]/p for p in ("model/calls.json","replay/calls.json","replay/received.json")])
                    for key in ("recorded","replayed","identical","client_identical"):
                        self.put(1,(load,size,side,f"recorded replay trial {r['trial']}"),key,score.get(key),"responses",
                                 status=score["status"],reason=score["reason"],paths=[r["source"]]+[p for p in artifacts if p.is_file()],
                                 cmd=r["command"])
            if not any(r.get("replay") for r in trials):
                self.put(1,d,"recorded_response_equality",None,"responses",status="SKIP" if size!=1 else gap,
                         reason="recorded replay sampled at concurrency one" if size!=1 else why,**args)
        else:
            entries = [(r, r.get("observations",{}).get("model")) for r in trials]
            entries = [(r,s) for r,s in entries if s is not None and (r["folder"]/"model/calls.json").is_file()]
            for r,s in entries:
                check = r["folder"]/"model-check.json"
                paths = [r["source"],r["folder"]/"model/calls.json"] + ([check] if check.is_file() else [])
                condition = f"token comparison trial {r['trial']}"
                if r.get("kernel_digest"):
                    condition += " / kernel "+r["kernel_digest"][:12]
                for key in ("expected","recorded_usage_expected","verified_usage","missing_usage","missing_usage_fraction",
                            "wrong","missing","duplicate","wire_calls","guest_attempts","retries","unobserved_retries"):
                    v = s.get(key)
                    self.put(1,(load,size,side,condition),key,v,
                             "fraction" if key.endswith("_fraction") else "requests",
                             status="FAIL" if any(s.get(k) for k in ("wrong","missing","duplicate")) else "MEASURED",
                             reason="Q039 recorded usage compared to wire; placeholder calls counted separately" if v is not None else "counter unavailable",
                             paths=paths,cmd=r["command"])
            if not entries:
                self.put(1,d,"trace_token_correspondence",None,"requests",status=gap,reason=why,**args)

    def deltas(self,load,size,extensions):
        table = 4 if extensions else 2
        base = "codex" if load=="tasks" else "portal"
        labels = conditions(["linux-ext"],None,load) if extensions else [("guest",v) for v in ("no-wait","no-context","no-model")]
        refs = self.rows(load,size,base if extensions else "guest")
        for side,mode in labels:
            metrics = METRICS | (COUNTERS if extensions else {"wake_p99_ns":"ns",**ABLATION[mode]})
            current = self.rows(load,size,side,"full" if extensions else mode)
            d = (load,size,side,mode)
            pairs = [(r,b) for r in current for b in refs if comparable(r,b,extensions)]
            for key,unit in metrics.items():
                origin = {"first_token_p50_ns":"first_token_source","connections":"connections_source"}.get(key)
                values = [(r,b,r[key]-b[key]) for r,b in pairs if numeric(r.get(key)) and numeric(b.get(key))
                          and (not origin or r.get(origin,"wire")==b.get(origin,"wire"))]
                if values:
                    for r,b,v in values:
                        self.put(table,(*d[:3],f"{mode} seed={r['seed']} trial={r['trial']}" + (" delay="+delay_group(r) if delay_group(r) else "")),key,v,unit,
                                 stat="paired delta",reason="condition minus unextended Linux" if extensions else "variant minus full",
                                 paths=[r["source"],b["source"]],cmd=r["command"])
                else:
                    st,why = self.detail(current or refs,load,size,side)
                    if pairs:
                        st,why = "PENDING",f"pair lacks comparable {key} observations from the same source"
                    elif not extensions and key in ABLATION[mode] and refs and not any(numeric(r.get(key)) for r in refs):
                        st,why = "PENDING",f"full-system entry did not report {key}"
                    elif not extensions and not self.plan["ablate"]:
                        st,why = "SKIP","ablation excluded from the selected run"
                    elif any(r["status"]=="MEASURED" for r in current):
                        st,why = "PENDING","no measured matching workload, target, seed, trial and verified switches"
                    self.put(table,d,key,None,unit,stat="paired delta",status=st,reason=why,
                             paths=[r["source"] for r in current+refs],cmd=(current or refs or [{}])[0].get("command"))

    def wake_and_probes(self):
        job = self.jobs["wakes"]
        folder = self.root/job["directory"]
        command = job["command"].replace("Q1_WAKE_RESULTS="+str(folder),'Q1_WAKE_RESULTS="$(mktemp -d)"')
        for name,keys in (("wake-check.json",("verified","expected","observed","planned_turns","excluded_turns",
                                              "missed","duplicate","wrong","unexpected","unknown_senders")),
                          ("model/model-check.json",("verified_usage","expected","wire_calls","guest_attempts",
                                                    "retries","unobserved_retries","excluded"))):
            path = folder/name
            score = read(path,{})
            for key in keys:
                v = score.get(key)
                self.put(1,("trace","G024+G045","guest",name),key,len(v) if isinstance(v,list) else v,"records",
                         status=job["status"],reason=job["reason"],paths=[path] if path.is_file() else [],cmd=command)
        for cli in ("codex","claude"):
            job = self.jobs.get("probe-"+cli)
            if not job:
                continue
            folder = self.root/job["directory"]
            tape = next(folder.glob("*/record/calls.json"),None)
            replay = tape.parent.parent/"recorded/calls.json" if tape else None
            if not replay or not replay.exists():
                self.put(1,("probe","single",cli,"isolated CLI"),"recorded_response_equality",None,"responses",
                         status="PENDING" if job["status"]=="PENDING" else "FAIL",reason=job["reason"],
                         paths=[folder/"driver.log"] if (folder/"driver.log").is_file() else [],cmd=job["command"])
                continue
            score = replay_score(read(tape),read(replay))
            for key in ("recorded","replayed","identical"):
                self.put(1,("probe","single",cli,"isolated CLI"),key,score[key],"responses",status=score["status"],
                         reason=score["reason"],paths=[tape,replay],cmd=job["command"])
            probe = tape.parent.parent/"probe.json"
            checks = read(probe,[])
            if any("placeholder_usage" in row for row in checks):
                accepted = len(checks)==2 and all(row.get("passed") and row.get("placeholder_usage") is not None for row in checks)
                self.put(1,("probe","single",cli,"Q039"),"placeholder_accepted",int(accepted),"boolean",
                         status="PASS" if accepted else "FAIL",reason="CLI received the configured usage pair on record and replay",
                         paths=[probe,tape,replay],cmd=job["command"])

    def motivation(self):
        for section in ("coordination","steps","recovery"):
            job = self.jobs.get("motivation-"+section)
            if not job:
                self.put(3,(section,"sample","Linux","experiment"),"observations",None,"records",
                         status="PENDING",reason="collection did not reach this section")
                continue
            folder = self.root/job["directory"]
            path = next(folder.glob("*/result.json"),None)
            if not path:
                self.put(3,(section,"sample","Linux","experiment"),"observations",None,"records",
                         status="FAIL",reason=job["reason"],paths=[folder/"driver.log"],cmd=job["command"])
                continue
            data = read(path)
            for group,rows in data["tables"].items():
                for i,r in enumerate(rows):
                    label = " ".join(str(r[k]) for k in ("cli","task","failure","source","mode","turn_id","step","trial") if k in r)
                    fields = [k for k,v in r.items() if (numeric(v) or v is None) and
                              k not in ("instance","trial","step","interpreter_pid","pid","reason","size")]
                    for key in fields or ["observations"]:
                        v = r.get(key)
                        unit = "ns" if key.endswith("_ns") else "ms" if key.endswith("_ms") else "count"
                        if key.endswith("_bytes") or "bytes_per_" in key:
                            unit = "bytes/CLI" if key.endswith("_per_cli") else "bytes"
                        elif key.endswith("_per_s"):
                            unit = "events/s"
                        elif key.startswith("registered_per_") or key.endswith("_per_cli"):
                            unit = "ratio"
                        elif key=="window_s":
                            unit = "s"
                        paths = [path]
                        if r.get("raw_file"):
                            paths.append(path.parent/r["raw_file"])
                        elif group=="waiting-cli" and r.get("status")=="MEASURED":
                            paths.extend(sorted((path.parent/f"{r['cli']}-{r['size']}").glob("*/waiting.json")))
                        system = "publication" if group=="publication" else r.get("cli","Linux")
                        self.put(3,(section,r.get("size","sample"),system,group+" "+(label or str(i))),key,v,unit,
                                 status=r.get("status","MEASURED"),reason=r.get("reason") or
                                 ("published population" if group=="publication" and v is not None else
                                  "Linux observation" if v is not None else "phase or field unavailable"),
                                 paths=paths,cmd=job["command"])

    def window(self):
        job = self.jobs.get("published-window")
        if not job or "result" not in job:
            return
        path = self.root/job["result"]
        result = read(path)
        progress_file = path.parent/"progress.json"
        progress = read(progress_file,{})
        d = ("trace",job["agents"],"guest","published plan, bounded observation")
        for k,u in (("completed_turns","turns"),("wakes","wakes"),("model_attempts","requests"),("failed_turns","turns"),
                    ("elapsed_ns","ns"),("guest_peak_bytes","bytes")):
            self.put(0,d,k,progress.get(k),u,stat="last progress sample",reason=job["reason"],
                     paths=[progress_file] if progress else [path],cmd=job["command"])
        for k in ("last_arrival_ms","window_s"):
            self.put(0,d,k,job[k],"ms" if k.endswith("_ms") else "s",reason="published input / observation budget",
                     paths=[self.root/"manifest.json",self.root/job["plan"]],cmd=job["command"])
        for k,u in METRICS.items():
            complete = job["status"]=="MEASURED"
            self.put(0,d,k,result.get(k) if complete else None,u,stat="full trial",
                     status="PENDING" if job["status"]=="PARTIAL" else job["status"],
                     reason=job["reason"],paths=[path],cmd=job["command"])

    def render(self):
        from q1.m7_import import trace_pairs
        for batch in sorted({r["batch"] for r in self.trials if r["load"]=="trace"}):
            trace_pairs(self,batch)
        for load,standard in (("tasks",TASK_SIZES),("trace",TRACE_SIZES)):
            sides = ["guest"] if load=="trace" else [side for side,_ in conditions(["guest","linux-ext"],None,load)] + ["claude"]
            for size in sorted(set(standard) | set(self.plan["task_sizes" if load=="tasks" else "trace_sizes"])):
                for side in sides:
                    self.point(load,size,side)
                    self.quality(load,size,side)
                self.deltas(load,size,False)
                if load=="tasks":
                    self.deltas(load,size,True)
            for side in sides[1:]:
                self.ceiling(load,side)
        self.wake_and_probes()
        self.motivation()
        self.window()
        if self.imports:
            from q1.m7_import import ingest
            repo = Path(__file__).resolve().parents[2]
            target = self.output.relative_to(repo) if self.output.is_relative_to(repo) else self.output
            self.import_command = shlex.join(["python3","tests/bench.py","q1","report",str(target)])
            for directory in self.imports:
                marker = read(directory/"transport.json", {}).get("provider_tcp_nodelay")
                self.import_transport = D44 if marker is True else LEGACY_TRANSPORT
                ingest(self, directory)
        self.output.mkdir(parents=True,exist_ok=True)
        diagnostics = {}
        for name,rows in zip(TABLES,self.tables,strict=True):
            if not rows or any(v is None or str(v).strip()=="" for r in rows for v in r.values()):
                raise ValueError(f"empty result cell in {name}")
            with (self.output/(name+".csv")).open("w",newline="") as f:
                writer = csv.DictWriter(f,fieldnames=FIELDS,lineterminator="\n")
                writer.writeheader()
                writer.writerows(rows)
            with (self.output/(name+".md")).open("w") as f:
                print("| "+" | ".join(FIELDS)+" |",file=f)
                print("|"+"---|"*len(FIELDS),file=f)
                for r in rows:
                    links = " ".join(f"[{Path(p).name}](<{p}>)" for p in r["source"].split(" | "))
                    values = [links if k=="source" else str(r[k]).replace("|","\\|").replace("\n"," ") for k in FIELDS]
                    print("| "+" | ".join(values)+" |",file=f)
            diagnostics[name] = {s:sum(r["status"]==s for r in rows) for s in sorted({r["status"] for r in rows})}
        write(self.output/"table-status.json",diagnostics)
        if self.output != self.root:
            write(self.output/"manifest.json",dict(self.plan, native_source=str(self.root),
                  imported_sources=[str(p) for p in self.imports]))
        return int(any("FAIL" in counts for counts in diagnostics.values()))


def export(directory, *, output=None, imports=()):
    directory = directory.resolve()
    manifest = read(directory/"manifest.json")
    if manifest.get("native_source"):
        output = output or directory
        directory = Path(manifest["native_source"])
        imports = imports or [Path(p) for p in manifest["imported_sources"]]
    sources = list(dict.fromkeys(p.resolve() for p in imports))
    destination = (output or directory).resolve()
    if sources and (destination == directory or any(destination.is_relative_to(p) for p in sources)):
        raise ValueError("choose --out outside the read-only result inputs")
    status = Report(directory,destination,sources).render()
    print("M7",destination,"(five CSV/Markdown pairs)",flush=True)
    return status
