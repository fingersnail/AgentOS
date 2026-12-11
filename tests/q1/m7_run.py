"""Collect each M7 experiment independently, keeping the command and artifacts of every attempt."""
import argparse
import hashlib
import json
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile

from benchmarks.core import ROOT, metadata
from q1.metrics import read
from q1.trace import check_wakes, convert, scale
from q1.trace_run import model_score
from q1_trace import write


TASK_SIZES = (1,16,128)
TRACE_SIZES = (100,1000,10000)
PYTHON = ["python3","-B"]
BENCH = [*PYTHON,"tests/bench.py","q1"]


def sizes(value, default):
    values = [int(x) for x in value.split(",")] if value else list(default)
    if not values or min(values)<1 or len(values)!=len(set(values)):
        raise ValueError("sizes must be distinct positive integers")
    return values


def flags(args,names):
    result = []
    for name in names.split():
        value = getattr(args,name,None)
        if value is None or value is False:
            continue
        for item in value if isinstance(value,list) else [value]:
            result.append("--"+name.replace("_","-"))
            if item is not True:
                result.append(str(item.resolve() if isinstance(item,Path) else item))
    return result


class Suite:
    def __init__(self, directory, manifest):
        self.directory,self.manifest = directory,manifest
        self.save()

    def save(self):
        write(self.directory/"manifest.json",self.manifest)

    def job(self, name, command, unavailable=None):
        folder = self.directory/"raw"/name
        folder.mkdir(parents=True,exist_ok=True)
        entry = dict(name=name, command=shlex.join(command), directory=str(folder.relative_to(self.directory)))
        self.manifest["jobs"][name] = entry
        if unavailable:
            entry.update(status=unavailable[0],reason=unavailable[1])
        else:
            entry.update(status="RUNNING",reason="collecting observations")
            self.save()
            print(name,flush=True)
            with (folder/"driver.log").open("w") as log:
                try:
                    rc = subprocess.run(command,cwd=ROOT,stdout=log,stderr=subprocess.STDOUT).returncode
                    entry.update(status="PASS" if rc==0 else "INCOMPLETE",exit_code=rc,
                                 reason="command completed" if rc==0 else f"driver exited {rc}; see raw/{name}/driver.log")
                except OSError as err:
                    entry.update(status="FAIL",reason=str(err))
        self.save()
        return folder


def verify_wakes(trace_file, folder):
    trace = read(trace_file)
    if set(trace["groups"])!={"G024","G045"} or len(trace["copies"])!=2:
        raise ValueError("wake regression requires one complete copy each of G024 and G045")
    summary = read(folder/"guest-summary.json",{})
    with (folder/"wakes.jsonl").open() as f:
        score = check_wakes(trace,(json.loads(line) for line in f if line.strip()))
    calls = read(folder/"model/calls.json")["calls"]
    model = model_score(trace,calls,summary)
    write(folder/"wake-check.json",score)
    write(folder/"model/model-check.json",model)
    if (summary.get("route_plan_sha256")!=trace["route_plan_sha256"] or
            summary.get("completed_turns")!=11 or summary.get("failed_turns")!=0 or
            (score["planned_turns"],score["expected"],score["verified"],score["observed"])!=(11,6,6,11) or
            any(score[k] for k in ("missed","duplicate","wrong","unexpected")) or
            any(model[k] for k in ("missing","wrong","duplicate"))):
        raise ValueError("wake, completion, route or wire oracle failed; see both check files")


def wake_regression(suite,a,wake):
    dest = suite.directory/"raw/wakes"
    command = ["env",f"Q1_WAKE_TRACE={wake}",f"Q1_WAKE_RESULTS={dest}","node","tests/run-scenarios.mjs",
               *flags(a,"kernel"),"--timeout",str(max(600,a.timeout or 0)),"q2-trace-wakes"]
    if not wake:
        suite.job("wakes",command,("PENDING","supply the published D35 --wake-trace or --source"))
        return
    if a.wake_results:
        suite.job("wakes",command,("PENDING","validating supplied native observations"))
    else:
        suite.job("wakes",command)
    job = suite.manifest["jobs"]["wakes"]
    try:
        if a.wake_results:
            for name in ("wakes.jsonl","guest-summary.json","model/calls.json","exceptions.jsonl"):
                source = a.wake_results/name
                if name=="exceptions.jsonl" and not source.exists():
                    continue
                (dest/name).parent.mkdir(parents=True,exist_ok=True)
                shutil.copyfile(source,dest/name)
            job["imported_from"] = str(a.wake_results.resolve())
        verify_wakes(wake,dest)
        if job.get("exit_code",0):
            raise ValueError("scenario exited unsuccessfully; inspect driver.log")
        job.update(status="PASS",reason="native completion and receiver/wire oracles verified")
    except (OSError,ValueError,KeyError,TypeError) as err:
        job.update(status="FAIL",reason=str(err))
    suite.save()


def run_load(suite,a,load,points,side,options,unavailable=None):
    key = f"{load}-{side}"
    folder = suite.directory/"raw"/key
    common = flags(a,"kernel seed timeout repeat warmup")
    if a.quick or a.smoke:
        common += ["--repeat","1","--warmup","0"]
    ablate = side=="guest" and (a.ablate or not (a.quick or a.smoke))
    command = [*BENCH,load,"--size",",".join(map(str,points)),"--side",side,*common,*options,
               *(["--ablate"] if ablate else []),"--out",str(folder)]
    return suite.job(key,command,unavailable)


def published_window(suite,source,seconds,kernel):
    """Keep actual progress from a long plan distinct from completed throughput trials."""
    dest = suite.directory
    plan = read(source)
    path = dest/"inputs"/("window-"+hashlib.sha256(source.read_bytes()).hexdigest()[:16]+".json")
    if not path.exists():
        shutil.copyfile(source,path)
    last = max(c["offset_ms"]+t["at_ms"] for c in plan["copies"] for t in plan["groups"][c["template"]]["turns"])
    folder = dest/"raw/published-window"
    previous = set(folder.glob("q1-trace-*/run.json"))
    command = [*BENCH,"trace","--side","guest","--trace",str(path),"--timeout",str(seconds),
               "--repeat","1","--warmup","0","--out",str(folder)]
    if kernel:
        command += ["--kernel",str(kernel.resolve())]
    suite.job("published-window",command)
    entry = suite.manifest["jobs"]["published-window"]
    entry.update(plan=str(path.relative_to(dest)),agents=plan["actual_agents"],last_arrival_ms=last,window_s=seconds)
    new = list(set(folder.glob("q1-trace-*/run.json"))-previous)
    if len(new)==1:
        raw = next(new[0].parent.glob("*-guest-full-0/result.json"))
        result = read(raw)
        entry.update(result=str(raw.relative_to(dest)),status=result["status"],reason=result.get("reason") or "completed")
        progress = read(raw.parent/"progress.json")
        if (entry["status"]=="FAIL" and last>seconds*1000 and progress and not progress.get("failed_turns") and
                "timeout" in entry["reason"].lower() and result.get("driver_wall_ns",0)>=seconds*10**9):
            entry.update(status="PARTIAL",reason="observation window ended before the last recorded arrival")
    suite.save()


def attach_window(argv):
    from q1.m7_report import export
    p = argparse.ArgumentParser(prog="tests/bench.py q1 window")
    p.add_argument("directory",type=Path)
    p.add_argument("--trace",required=True,type=Path)
    p.add_argument("--seconds",type=int,default=180)
    p.add_argument("--kernel",type=Path)
    a = p.parse_args(argv)
    if a.seconds<1:
        p.error("positive observation window required")
    root = a.directory.resolve()
    suite = Suite(root,read(root/"manifest.json"))
    published_window(suite,a.trace,a.seconds,a.kernel)
    return export(root)


def run_all(a,argv):
    from q1.m7_report import export
    a.out.mkdir(parents=True,exist_ok=True)
    dest = Path(tempfile.mkdtemp(prefix="m7-",dir=a.out)).resolve()
    print(dest,flush=True)
    fixed = not a.fixture
    task_sizes = sizes(a.task_sizes or a.size,(1,16) if a.smoke else TASK_SIZES)
    trace_sizes = sizes(a.trace_sizes or a.size,([read(a.trace)["actual_agents"]] if a.trace else
                        (100,) if a.smoke else TRACE_SIZES))
    if a.quick:
        task_sizes,trace_sizes = task_sizes[:1],trace_sizes[:1]
    manifest = dict(schema=1,host=metadata(),command=shlex.join(["python3","tests/bench.py","q1",*argv]),
        smoke=a.smoke, fixed_provider=fixed, task_sizes=task_sizes, trace_sizes=trace_sizes,
        seed=a.seed, model_delay=a.model_delay, jobs={}, ablate=a.ablate or not (a.smoke or a.quick), terminal_tasks=a.task,
        linux_target=a.linux_target, trace_systems=["guest"])
    suite = Suite(dest,manifest)
    inputs = dest/"inputs"
    inputs.mkdir()
    wake = None
    if a.wake_trace:
        wake = inputs/"wakes.json"
        shutil.copyfile(a.wake_trace,wake)
    elif a.source:
        wake = inputs/"wakes.json"
        groups = ["G024","G045"]
        write(wake,dict(convert(a.source,3,a.seed,100,17,groups,window_min=0),regression_groups=groups))
    wake_regression(suite,a,wake)
    trace = None
    if a.trace:
        trace = inputs/"trace.json"
        shutil.copyfile(a.trace,trace)
    elif a.source or a.trace_dir:
        base = None if a.trace_dir else convert(a.source,min(100,max(trace_sizes)),a.seed,100,17,window_min=a.window_min)
        for size in trace_sizes:
            path = inputs/f"input-{size}.json"
            if a.trace_dir:
                shutil.copyfile(a.trace_dir/path.name,path)
            else:
                write(path,scale(base,size))
            if read(path)["actual_agents"]!=size:
                raise ValueError(f"shared input does not contain {size} agents")
    if trace and trace_sizes!=[read(trace)["actual_agents"]]:
        raise ValueError("supplied trace size differs from requested point; use --source for multiple sizes")
    sample = read(trace if trace else inputs/f"input-{trace_sizes[0]}.json",{})
    manifest["trace_selection"] = sample.get("selection_rule","supplied converted plan") if sample else "published plan unavailable"
    manifest["inputs"] = {p.name:hashlib.sha256(p.read_bytes()).hexdigest() for p in inputs.iterdir()}
    suite.save()
    chosen = set(a.side or ["guest","codex","claude","linux-ext"])
    task_opts = flags(a,"task cache trace_steps")
    delay_opts = flags(a,"model_delay timing_file") if fixed else []
    if fixed:
        task_opts.extend(["--fixed-provider","--replay",*delay_opts])
    elif a.fixture:
        task_opts.append("--fixture")
    trace_opts = ["--trace",str(trace)] if trace else ["--trace-dir",str(inputs)] if sample else []
    if "guest" in chosen:
        missing = None if fixed or a.fixture or a.config else ("PENDING","guest needs a D34 model-forward config or --fixed-provider")
        run_load(suite,a,"tasks",task_sizes,"guest",task_opts,missing)
        run_load(suite,a,"trace",trace_sizes,"guest",trace_opts,None if trace_opts else ("PENDING","published workload unavailable"))
    linux_opts = flags(a,"linux_target")
    # The extended launcher includes the unextended Codex baseline in its four conditions.
    task_sides = [s for s in ("linux-ext","codex","claude","interpreter") if s in chosen and
                  not (s in ("codex","interpreter") and "linux-ext" in chosen and not a.linux_mode)]
    for side in task_sides:
        missing = (("SKIP","gateway-only fixture") if a.fixture else
                   ("PENDING","select a logged-in CLI with --side or supply the formal D34 configuration")
                   if not fixed and not a.side and not a.config else None)
        run_load(suite,a,"tasks",task_sizes,side,flags(a,"task cache trace_steps")+linux_opts+(["--fixed-provider",*delay_opts] if fixed else [])+
                 (flags(a,"linux_mode") if side=="linux-ext" else []),missing)
    probes = {}
    for cli in ("codex","claude"):
        name = "probe-"+cli
        folder = suite.job(name,[*PYTHON,"tests/baselines/q1_probe.py",cli,"--placeholder-usage","--out",str(dest/"raw"/name)],
                           None if shutil.which(cli) else ("PENDING",cli+" executable unavailable"))
        probes[cli] = next((p.parent for p in folder.glob("*/probe.json")),None)
    for section in ("coordination","steps","recovery"):
        name = "motivation-"+section
        opts = ["--repeat",str(1 if a.quick or a.smoke else a.repeat),"--seed",str(a.seed)]
        if section=="steps":
            opts.append("--controlled")
            for trial_index in sorted((dest/"raw").glob("tasks-*/q1-tasks-*/run.json")):
                opts += ["--task-run",str(trial_index)]
            if probes["codex"]:
                opts.extend(["--probe",str(probes["codex"])])
        if section=="coordination":
            if a.source:
                opts += ["--source",str(a.source.resolve())]
            elif sample:
                opts += ["--plan",str(trace or inputs/f"input-{trace_sizes[0]}.json")]
            opts += ["--cli-counts","1" if a.quick else "1,16" if a.smoke else "1,16,128,1024"]
        suite.job(name,[*PYTHON,"tests/q1_motivation.py",section,*opts,"--out",str(dest/"raw"/name)])
    if a.reference_trace:
        published_window(suite,a.reference_trace,a.observation_seconds,a.kernel)
    return export(dest)
