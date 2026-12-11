"""Collect D49 observations directly from individual guest boots and their original receipts."""
import json
import os
from pathlib import Path
import signal
import statistics
import subprocess
import sys
import time

from benchmarks.core import ROOT, load_module as module, nearest_rank, require
from q1_trace import write

PY = sys.executable
SESSION = ROOT/"tests/guest-probes/workloads/session"
DIRECT = ROOT/"tests/guest-probes/workloads/terminal-batch/run.py"


def load(path):
    return json.loads(path.read_bytes())


def only(paths):
    paths = list(paths)
    require(len(paths) == 1, f"期望 1 份原件，实际 {len(paths)} 份")
    return paths[0]


def quantile(values, q=.99):
    require(bool(values), "没有完整样本")
    return nearest_rank(sorted(values), q)


def direct_p99_ns(raw):
    """Read the direct 128-job endpoint and its original first grades."""
    grades = load(raw/"d41.json")
    jobs = load(raw/"jobs.json")
    for rows in (grades, jobs):
        require(len(rows) == 128 and {row["index"] for row in rows} == set(range(128)), "128 个直接任务的证据不全")
    require(all(row["first_passed"] is True for row in grades), "直接路径原版首检失败")
    require({(r["index"], r["task"]) for r in jobs} == {(r["index"], r["task"]) for r in grades},
            "直接任务与原版评分的身份不匹配")
    require(all(isinstance(r["latency_ns"], int) and r["latency_ns"] > 0 for r in jobs), "直接路径缺实测时延")
    return quantile([r["latency_ns"] for r in jobs])


def run(folder, sample, args, *, extra=None, timeout=3600):
    argv = list(map(str,args))
    log = folder/f"command-{len(sample['commands'])+1}.log"
    rec = dict(argv=argv, log=log.name, started=time.time())
    sample["commands"].append(rec)
    with log.open("w") as stream, subprocess.Popen(argv, cwd=ROOT, env={**os.environ, **(extra or {})},
            stdout=stream, stderr=subprocess.STDOUT, start_new_session=True) as child:
        try:
            rc = child.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as exc:
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=4)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            if isinstance(exc, KeyboardInterrupt):
                raise
            rc = 124
    rec.update(returncode=rc, ended=time.time())
    return rc


def wake_delays(records, baseline):
    raw, mechanism, queued = [], [], []
    stages = {name: [] for name in ("publish_to_inbox", "inbox_to_ready", "ready_to_claim", "claim_to_step")}
    for row in records:
        latency = row["elapsed_ns"]
        require(isinstance(latency, int) and latency >= 0, "invalid wake duration")
        raw.append(latency)
        if baseline:
            # The reference workload admits overlapping roots.
            mechanism.append(latency)
            continue
        published, free, step = (row[k] for k in ("published_ns", "previous_end_ns", "step_ns"))
        require(0 <= published <= step and step - published == latency, "invalid wake timestamps")
        if free is not None:
            require(published < free <= step, "invalid prior root termination")
            queued.append(free - published)
        available = published if free is None else free
        mechanism.append(step - available)
        if any(k in row for k in ("inbox_ns", "ready_ns", "claimed_ns")):
            endpoints = [published, row["inbox_ns"], row["ready_ns"], row["claimed_ns"], step]
            require(endpoints == sorted(endpoints), "out-of-order wake stage timestamps")
            for durations, begin, end in zip(stages.values(), endpoints, endpoints[1:]):
                # Subtract only the part of this stage overlapping owner occupancy.
                durations.append(max(end, available) - max(begin, available))
    result = dict(samples=len(raw), raw_p99_ns=quantile(raw), mechanism_p99_ns=quantile(mechanism),
                queued_samples=len(queued), queue_p50_ns=quantile(queued, .5) if queued else None,
                queue_p99_ns=quantile(queued) if queued else None, queue_max_ns=max(queued, default=None))
    if any(stages.values()):
        require(all(len(values) == len(raw) for values in stages.values()), "missing wake stage timestamps")
        result["stages"] = {name: dict(samples=len(values), p50_ns=quantile(values, .5),
                                       p99_ns=quantile(values)) for name, values in stages.items()}
    return result


def wake(group, path, kernel, a, sample):
    count = 2 if a.smoke else int(group[4:])
    if a.smoke:
        plan = path/"input.json"
        cmd = [PY,"-B","tests/q1_trace.py","synthetic","--agents",count,"--seed",17,"--rate",100,"--fanout",1,"--out",plan]
        require(run(path,sample,cmd)==0, "生成冒烟时序失败")
        source = ["--trace",plan]
    else:
        require(a.source and a.source.is_dir(), "D37 回放需要 --source 发布仓")
        source = ["--source",a.source,"--window-min",15]
    run(path,sample,[PY,"-B","tests/bench.py","q1","trace",*source,"--side","guest","--kernel",kernel,
                     "--size",count,"--warmup",0,"--repeat",1,"--seed",17,"--out",path,
                     "--checkpoint-dir",path/"trials"], timeout=160 if a.smoke else 3600)
    trial, = load(path/"trials/run.json")["trials"]
    plan = load(plan if a.smoke else path/"trials"/f"input-{count}.json")
    turns = sum(len(plan["groups"][c["template"]]["turns"]) for c in plan["copies"])
    require(trial.get("status")=="MEASURED" and trial.get("wake_p99_ns") is not None and
            trial["size"] == count and trial.get("completed")==trial.get("latency_samples")==turns and turns>0,
            "未完成全部唤醒，见 trials/run.json")
    witness = only((path/"trials").glob("*-guest-full-*/wakes.jsonl"))
    with witness.open() as stream:
        delays = wake_delays((json.loads(line) for line in stream), sample["side"] == "baseline")
    require(delays["samples"] == turns and delays["raw_p99_ns"] == trial["wake_p99_ns"],
            "wake witness differs from guest aggregate")
    sample["wake_delays"] = delays
    sample["values"][f"wake_{group[4:]}"] = delays["mechanism_p99_ns"]/1e6


def context(path, kernel, smoke, sample):
    n = 16 if smoke else 10000
    require(run(path,sample,[PY,"-B","tests/guest-probes/runtime-scenarios/host/bench_context.py","--elf",kernel,
                "--agents",n,"--share",1,"--max-rounds",20,"--out",path])==0, "上下文取回驱动失败")
    result = load(path/f"n{n}-share1.json")
    rows = [r for r in result["results"] if r.get("depth")==20 and "owner" in r]
    require(len(rows)==n and {r["owner"] for r in rows} == set(range(n)) and
            all(0 <= r["in_ns"] <= r["readback_ns"] for r in rows), "20 轮后取回样本不完整")
    sample["values"]["restore"] = quantile([r["in_ns"] for r in rows])/1e6


def direct(group, path, kernel, smoke, sample):
    n = 1 if smoke else 128
    args = [PY,"-B",DIRECT,"--counts",n,"--first",0,"--repeats",1,"--kernel",kernel,"--out",path]
    profiled = group=="profile"
    extra = {"AGENT_OS_BASE_MEM_TRACE":"1", "AGENT_OS_WAKE_CAPTURE":str(path/"wake")} if profiled else {}
    rc = run(path,sample,args+(["--cpu-profile"] if profiled else []),extra=extra,timeout=180 if smoke else 3600)
    trial = path/f"r1-n{n}-f0"
    jobs = load(trial/"jobs.json")
    require(len(jobs)==n and {r["index"] for r in jobs}==set(range(n)), "缺实际任务完成记录")
    if not profiled:
        sample["values"]["direct"] = quantile([r["latency_ns"] for r in jobs])/1e9
        if rc or not all(r["first_passed"] for r in load(trial/"d41.json")):
            sample["invalid"].append("direct")
            sample["errors"]["direct"] = "有任务未通过原版首检，详见 d41.json"
        return
    try:
        memory = module("mem_profile",ROOT/"tools/measurements/t0170/memory.py")
        sample["values"]["memset"] = sum(r[-1] for r in memory.read_calls(trial/"serial.log",kernel))
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        sample["errors"]["memset"] = f"缺完整的 8 核 memset 计数（{exc}）"
    capture = only((path/"wake").glob("*/guest.bin"))
    trace = module("wake_profile",ROOT/"tools/measurements/t0170/wake.py")
    events,stop = trace.read(capture)
    spans, _ = trace.timeline((e for e in events if e[2] in ("start","hlt","irq","resume")),stop)
    cpu = load(trial/"cpu-window.json")
    begin,end = cpu["window"]
    other_idle = [trace.Coverage(interval for k in spans if k!=i for interval in spans[k]) for i in range(8)]
    waits = []
    for activity in cpu["activities"]:
        idle = other_idle[activity["cpu"]]
        for lo,hi in activity["ready"]:
            lo,hi = max(lo,begin),min(hi,end)
            if hi>lo and idle.before(hi)>idle.before(lo):
                waits.append(hi-lo)
    sample["values"]["idle"] = quantile(waits)/1e6
    sample["idle_wait_samples"] = len(waits)


def session(group, path, kernel, sample):
    n = 1 if group=="session1" else 16
    rc = run(path,sample,["node",SESSION/"run.mjs","--path","direct","--count",n,"--label","sample",
                         "--out",path,"--kernel",kernel],timeout=180)
    require(rc==0, "20 步直接路径未完成")
    report = module("d49_session",SESSION/"report.py")
    rows,_ = report.agent_trial(path/f"direct-{n}-sample","direct",n,"sample")
    steps = [r["round_trip_ns"]/1e6 for r in rows if 2<=r["step"]<=20]
    require(len(steps)==19*n, "第 2–20 步的逐会话收据不全")
    sample["step_samples_ms"] = steps
    sample["values"][f"step_{n}"] = statistics.median(steps)


def scenario(group, path, kernel, sample, smoke=False):
    if group == "dispatch":
        from structural_linux import dispatch
        return dispatch(path, kernel, sample, smoke)
    if group=="unmap":
        from structural_unmap import measure
        sample["values"]["unmap"] = measure(path, kernel, sample)
        return
    name = "quiet-uart"
    rc = run(path,sample,["node","tests/run-scenarios.mjs","--kernel",kernel,"--seeds",17,
                         "--report",path/"scenario.json",name],timeout=180)
    case = load(path/"scenario.json")["cases"][name]
    require(case["status"] != "SKIP",case.get("detail") or "场景前提未满足")
    trial, = case["trials"]
    events = [k.partition(" | checked | ")[2] for k in trial["events"] if " | checked | " in k]
    rows = [json.loads(e.removeprefix("D48 UART ")) for e in events if e.startswith("D48 UART ")]
    one,many = [only(r for r in rows if r["tasks"]==n) for n in (1,16)]
    require(many["ready"] and many["stopped"], "UART 起止标记不完整")
    sample["values"]["uart"] = many["runtime"]/16
    if rc or one["startup"]!=many["startup"] or one["shutdown"]!=many["shutdown"] or any(r["forbidden"] for r in rows):
        sample["invalid"].append("uart")
        sample["errors"]["uart"] = "串口有热路径输出、边界不相等或功能场景失败，见 scenario.json"


def observe(group, path, kernel, args, sample):
    if group.startswith("wake"):
        return wake(group,path,kernel,args,sample)
    if group=="context":
        return context(path,kernel,args.smoke,sample)
    if group in ("direct","profile"):
        return direct(group,path,kernel,args.smoke,sample)
    if group.startswith("session"):
        return session(group,path,kernel,sample)
    if group.startswith("gateway"):
        from structural_gateway import gateway
        return gateway(int(group[7:]),path,kernel,args.smoke,sample)
    return scenario(group,path,kernel,sample,args.smoke)
