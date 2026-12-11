"""D39 publication counts, simultaneous waiting CLI process trees, and Linux wake measurements."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import json
import os
import resource
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
from threading import Condition, Event
import time

from baselines.q1_cli import execute
from benchmarks import cgroup_memory
from .fixture_provider import FixtureProvider
from .metrics import read
from .proxy import Recorder, serving
from .tasks import Task
from .trace import COMMIT, MANIFEST, records
from .workloads import fixture_service


def population(source, plan):
    if source:
        revision = subprocess.check_output(["git","-C",str(source),"rev-parse","HEAD"],text=True).strip()
        if revision != COMMIT or hashlib.sha256((source/"manifest.json").read_bytes()).hexdigest() != MANIFEST:
            raise ValueError("expected the D31 publication and manifest")
        registered = {a["agent_id"] for a in records(source,"agents")}
        active, spans = set(), []
        untimed = 0
        for t in records(source,"turns"):
            active.add(t["agent_id"])
            if t["start_t"] is None or t["end_t"] is None:
                untimed += 1
            else:
                spans.append((t["agent_id"],max(0,t["start_t"]),min(86400,t["end_t"])))
        wires = Counter(w["kind"] for w in records(source,"wires"))
        events = sum(1 for _ in records(source,"events"))
        seconds, scope = 86400, "24-hour publication " + revision
    elif plan:
        data = read(plan)
        registered, active, spans, wires = set(), set(), [], Counter()
        events = untimed = 0
        seconds = (data.get("window") or {}).get("duration_ms",0)/1000
        scope = "placed input " + hashlib.sha256(plan.read_bytes()).hexdigest()
        for c in data["copies"]:
            group = data["groups"][c["template"]]
            registered.update((c["instance"],a["agent_id"]) for a in group["agents"])
            wires.update(w["kind"] for w in group["wires"])
            events += len(group["events"])
            for t in group["turns"]:
                key = (c["instance"],t["agent_id"])
                active.add(key)
                if t.get("end_ms") is None or t.get("at_ms") is None:
                    untimed += 1
                else:
                    spans.append((key,(c["offset_ms"]+t["at_ms"])/1000,(c["offset_ms"]+t["end_ms"])/1000))
    else:
        return dict(status="PENDING",reason="supply the published --source or a converted --plan")
    if not active <= registered:
        raise ValueError("active agent absent from registration records")
    # Merge overlapping turns of the same agent before counting its active time.
    total, previous, end = 0, None, 0
    for agent, start, stop in sorted(spans):
        if agent != previous:
            end, previous = 0, agent
        total += max(0, stop-max(start,end))
        end = max(end,stop)
    mean = total/seconds if seconds else None
    return dict(source=scope,registered_agents=len(registered),active_agents=len(active),
                registered_per_active=len(registered)/len(active) if active else None,
                timed_mean_active_agents=mean,registered_per_timed_mean_active=len(registered)/mean if mean else None,
                turns_missing_endpoints=untimed,watch_subscriptions=wires["watch"],route_wires=wires["route"],
                target_wires=wires["target"],events=events,window_s=seconds or None,
                events_per_s=events/seconds if seconds else None)


@contextmanager
def collector_file_limits():
    # One collector multiplexes the pipes and relay sockets of every lane.
    # Each measured CLI still starts with the original per-process soft limit.
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft == hard:
        yield soft
        return
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    try:
        yield soft
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))


def waiting_cli(cli, count, dest, timeout):
    dest.mkdir()
    gate, release, lanes = Condition(), Event(), set()
    task = Task("waiting-cli","fixture",'回复 JSON 对象 {"fixture":true}。',{},"answer.json",{"fixture":True})
    proxy = Recorder(dest/"model",FixtureProvider())

    def hold(ordinal, body):
        with gate:
            lanes.add(proxy.calls[ordinal]["lane"])
            gate.notify_all()
        if not release.wait(timeout):
            raise TimeoutError("waiting CLI measurement deadline expired")

    def finished(_future):
        with gate:
            gate.notify_all()

    proxy.on_request = hold
    started = time.monotonic()
    folders = [dest/str(i) for i in range(count)]
    with (collector_file_limits() as cli_nofile, fixture_service({}) as port,
          serving(proxy), ThreadPoolExecutor(max_workers=count) as pool):
        futures = []
        try:
            for i, folder in enumerate(folders):
                future = pool.submit(execute,cli,task,i,port,proxy,folder,timeout=timeout,
                                     sample_wait=True,cli_nofile=cli_nofile)
                future.add_done_callback(finished)
                futures.append(future)
            expected = {f"task-{i}" for i in range(count)}
            with gate:
                while lanes != expected:
                    for f in futures:
                        if f.done():
                            f.result()
                            raise RuntimeError("CLI returned before the simultaneous model wait")
                    remaining = started + timeout - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError(f"{len(lanes)}/{count} CLI lanes reached the model")
                    gate.wait(remaining)
            for folder in folders:
                (folder/"sample-wait").touch()
            while not all((f/"waiting.json").exists() for f in folders):
                if time.monotonic()-started >= timeout:
                    raise TimeoutError("incomplete CLI process samples while all requests were waiting")
                time.sleep(.01)
            sampled_at = time.monotonic_ns()
        finally:
            release.set()
        if not all(f.result()["passed"] for f in futures):
            raise ValueError("CLI did not complete the fixed reply")
    samples = [read(f/"waiting.json") for f in folders]
    if any(not s["processes"] or s["at_ns"] > sampled_at for s in samples):
        raise ValueError("missing process tree in simultaneous waiting interval")
    procs = [r for s in samples for r in s["processes"]]
    threads = sum(r["threads"] for r in procs)
    rss = sum(r["rss_bytes"] for r in procs)
    measured_pss = [r["pss_bytes"] for r in procs if r.get("pss_bytes") is not None]
    pss = sum(measured_pss) if len(measured_pss)==len(procs) else None
    return dict(processes=len(procs),threads=threads,rss_bytes=rss,processes_per_cli=len(procs)/count,
                threads_per_cli=threads/count,rss_bytes_per_cli=rss/count,pss_bytes=pss,
                pss_bytes_per_cli=pss/count if pss is not None else None,
                pss_processes=len(measured_pss),pss_lower_bound_bytes=sum(measured_pss) if measured_pss else None,
                lanes=len(lanes))


def available_resources():
    memory = next(int(line.split()[1])*1024 for line in Path("/proc/meminfo").read_text().splitlines()
                  if line.startswith("MemAvailable:"))
    tids = None
    directories = cgroup_memory.cgroup_directories()
    memory = cgroup_memory.available(memory, cgroup_memory.sample(directories))
    for path in directories:
        maximum, current = (cgroup_memory.number(path / name) for name in ("pids.max", "pids.current"))
        if maximum is not None and current is not None:
            remaining = max(0, maximum - current)
            tids = remaining if tids is None else min(tids, remaining)
    return memory,tids


def waiting_grid(counts, dest, timeout):
    rows = []
    for cli in ("codex","claude"):
        previous = None
        for count in sorted(set((1,16,128,1024)) | set(counts)):
            row = dict(cli=cli,size=count,processes=None,threads=None,pss_bytes=None,rss_bytes=None)
            rows.append(row)
            if count not in counts:
                row.update(status="SKIP",reason="outside this run's selected CLI concurrency")
                continue
            try:
                memory,tids = available_resources()
                if previous and ((previous.get("pss_bytes_per_cli") or previous["rss_bytes_per_cli"])*count>memory or
                                 tids is not None and previous["threads_per_cli"]*count>tids):
                    row.update(status="PENDING",reason=f"preceding measured CLI footprint exceeds available resources at {count} "
                               f"(available memory {memory} bytes, remaining cgroup threads {tids})")
                    continue
                row.update(waiting_cli(cli,count,dest/f"{cli}-{count}",timeout),status="MEASURED")
                if row["pss_bytes"] is None:
                    row.update(status="PENDING", reason=f"PSS available for {row['pss_processes']}/{row['processes']} waiting processes")
                previous = row
            except (OSError, ValueError, RuntimeError) as error:
                row.update(status="PENDING",reason=str(error))
    return rows


def linux_micro(dest, supplied):
    root = Path(__file__).resolve().parents[2]
    folder = supplied or dest/"linux-micro"
    argv = [sys.executable,str(root/"tools/linux-ext/guest.py"),"--out",str(folder),
            "--","sh","/m7/tools/linux-ext/check-guest.sh","micro"]
    if not supplied:
        with (dest/"micro-driver.log").open("w") as log:
            subprocess.run(argv,stdout=log,stderr=subprocess.STDOUT)
    raw = read(folder/"linux.json",[])
    policy = os.SCHED_OTHER
    good = {r["workload"]:r for r in raw if r.get("policy")==policy and r.get("rounds")==len(r.get("samples_ns",[]))
            and r["rounds"]>0 and all(isinstance(r.get(k),(int,float)) for k in ("p50_ns","p99_ns","useless_wakes"))}
    rows = []
    for case in ("chain","fan","oversubscribed"):
        row = dict(mode=case,source="Linux SCHED_OTHER",reproduce=shlex.join(argv))
        if case in good:
            row.update({k:good[case][k] for k in ("rounds","p50_ns","p99_ns","useless_wakes")})
            row["raw_file"] = "linux-default.json"
        else:
            row.update(status="PENDING",reason="default-policy Linux samples unavailable in "+str(folder/"linux.json"),
                       rounds=None,p50_ns=None,p99_ns=None,useless_wakes=None)
        rows.append(row)
    if raw:
        shutil.copyfile(folder/"linux.json",dest/"linux-default.json")
    return rows
