#!/usr/bin/env python3
"""Collect Linux coordination, waiting, process and recovery measurements."""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from q1.coordination import linux_micro, population, waiting_grid
from q1.metrics import csv_rows, interval_union, read
from q1_trace import write

ROOT = Path(__file__).resolve().parents[1]


def coordination(a,dest):
    return {"publication":[population(a.source,a.plan)],
            "waiting-cli":waiting_grid(a.cli_counts,dest,a.cli_timeout),
            "default-scheduler":linux_micro(dest,a.micro_results)}


def aggregate_syscalls(path):
    rows = {}
    if path.is_file():
        for line in path.read_text().splitlines():
            cols = line.split()
            if len(cols) in (5,6) and cols[-1] in ("read","openat","execve","clone","clone3"):
                rows[cols[-1]] = dict(count=int(cols[3]),errors=int(cols[4]) if len(cols)==6 else 0,
                                      ns=round(float(cols[1])*1e9))
    return rows


def logged_trials(a):
    if a.quality:
        quality = read(a.quality)
        if quality is None:
            raise ValueError("quality file unavailable")
        for r in quality["trials"]:
            if r["side"]!="codex":
                continue
            yield r,a.quality.parent/"codex"/r["task"]
    for index in a.task_run:
        for trial in read(index)["trials"]:
            if trial["side"]!="codex" or trial["variant"]!="full" or trial["warmup"]:
                continue
            folder = index.parent/"{size}-codex-full-{trial}".format(**trial)
            for i,r in enumerate(read(folder/"tasks.json",[])):
                if r.get("completed"):
                    yield r,folder/str(i)


def steps(a,dest):
    totals,phases,probes = [],[],[]
    for r,directory in logged_trials(a):
        syscalls = aggregate_syscalls(directory/"syscalls.txt")
        bounded = read(directory/"steps.json",{})
        calls = r.get("calls") or []
        first = r.get("start_ns") or min((c.get("start_ns") for c in calls if c.get("start_ns")),default=None)
        last = r.get("end_ns") or max((c.get("end_ns") for c in calls if c.get("end_ns")),default=None)
        wait = interval_union(calls,first,last)
        execve = syscalls.get("execve")
        item = dict(task=r["task"],source="logged-in Codex",passed=r["passed"],calls=len(calls) if calls else None,
                    model_inflight_ns=wait,wall_ns=r.get("elapsed_ns"),
                    successful_execve=execve["count"]-execve["errors"] if execve else bounded.get("totals",{}).get("execve_count"),
                    read_syscall_ns=syscalls.get("read",{}).get("ns",bounded.get("totals",{}).get("read_ns")),
                    status="MEASURED" if r.get("elapsed_ns") is not None or syscalls or bounded else "PENDING")
        totals.append(item)
        for row in bounded.get("steps",[]):
            phases.append(dict(task=r["task"],source=item["source"],**row))
    if a.controlled:
        runner = ROOT/"tools/linux-ext/bench.py"
        if runner.is_file():
            directory = dest/"controlled"
            result = subprocess.run([sys.executable,"-B",str(runner),"--cli","codex","--interpreter","default",
                        "--task","pipeline","--steps",str(a.steps),"--repeat",str(a.repeat),"--out",str(directory)],
                        cwd=ROOT,capture_output=True,text=True)
            for path in sorted(directory.glob("*/trial.json")):
                trial = read(path)
                for row in trial["steps"]:
                    phases.append(dict(source="controlled Codex with fixed tool responses",task=trial["task"],
                        step=row["step"],interpreter_pid=row["pid"],passed=trial["passed"],
                        startup_ns=row["startup_ns"],restore_previous_ns=row["restore_ns"] if row["step"]>1 else None,
                        issue_to_ready_ns=row["issue_to_ready_ns"],round_trip_ns=row["round_trip_ns"]))
            if result.returncode:
                phases.append(dict(status="FAIL",reason=f"tools/linux-ext/bench.py exited {result.returncode}"))
        else:
            phases.append(dict(status="PENDING",reason="tools/linux-ext/bench.py is absent"))
    if a.probe:
        for mode in ("record","recorded"):
            tape = read(a.probe/mode/"calls.json",{})
            calls = tape.get("calls",[])
            # This fixture's only action is to receive the final text. No work can start before the reply.
            if len(calls)==1 and calls[0].get("status")=="complete":
                c, = calls
                probes.append(dict(source="single-reply Codex fixture",mode=mode,model_blocked_ns=c["end_ns"]-c["start_ns"],
                                   input_tokens=c.get("input_tokens"),output_tokens=c.get("output_tokens"),status="MEASURED"))
    return {"cli-totals":totals or [dict(status="PENDING",reason="supply Terminal-Bench quality.json")],
            "cli-steps":phases or [dict(status="PENDING",reason="no bounded command steps available")],
            "single-reply":probes or [dict(status="PENDING",reason="supply a completed q1_probe.py run")]}


def recovery_failure(proc):
    # Do not publish the child's stderr. It may contain paths, exception
    # payloads or the worker's stdout. Unknown exits stay unattributed.
    error = (proc.stderr or "").strip()
    if error.startswith("bwrap:"):
        if error.startswith("bwrap: loopback:"):
            kind = "sandbox loopback"
        elif "namespace" in error.lower():
            kind = "sandbox namespace"
        elif "source path" in error.lower() or "bind mount" in error.lower():
            kind = "sandbox bind"
        else:
            kind = "sandbox"
    elif error.startswith("Traceback (most recent call last):"):
        kind = "probe traceback"
    elif proc.returncode < 0:
        kind = "signal"
    else:
        kind = "unknown"
    return f"isolated recovery exited {proc.returncode} ({kind})"


def recovery(a):
    tool = shutil.which("bwrap")
    rows = []
    if not tool:
        return {"recovery":[dict(status="PENDING",reason="bubblewrap is absent")]}
    baseline = ROOT/"tests/baselines/q4.py"
    command = [tool,"--die-with-parent","--unshare-all","--new-session","--clearenv","--ro-bind","/usr","/usr",
               "--symlink","usr/bin","/bin","--symlink","usr/lib","/lib","--symlink","usr/lib64","/lib64",
               "--proc","/proc","--dev","/dev","--tmpfs","/tmp","--dir","/probe","--ro-bind",str(baseline),"/probe/q4.py",
               "--setenv","PATH","/usr/bin:/bin","--chdir","/tmp","/usr/bin/python3","-I","-B","/probe/q4.py","motivation"]
    for trial in range(a.repeat):
        for failure in ("command","dependency","file"):
            spec = dict(seed=a.seed,params=dict(failure=failure,blocks=a.blocks,work=a.work))
            start = time.monotonic_ns()
            proc = subprocess.run(command,input=json.dumps(spec),capture_output=True,text=True)
            if proc.returncode:
                rows.append(dict(trial=trial,failure=failure,status="FAIL",reason=recovery_failure(proc)))
                continue
            data = json.loads(proc.stdout)
            r,outcome = data["rows"]
            kept = len(set(r["original"]) & set(r["used"]))
            expected = "ModuleNotFoundError" if failure=="dependency" else "FileNotFoundError"
            ok = (r["cause"]==expected and r["before"]==r["after"] and kept==0 and
                  len(r["before"])==a.blocks and sum(r["after"])+7==outcome["result"])
            rows.append(dict(trial=trial,failure=failure,status="MEASURED" if ok else "FAIL",cause=r["cause"],
                         environment_ready_ns=data["ready_ns"]-start,to_failure_ns=r["missing_ns"]-r["start_ns"],
                         error_exit_ns=r["failed_exit_ns"]-r["missing_ns"],modify_ns=r["patched_ns"]-r["failed_exit_ns"],
                         retry_ns=r["finished_ns"]-r["resumed_ns"],after_failure_ns=r["finished_ns"]-r["missing_ns"],
                         prepared=a.blocks,retained=kept,recomputed=a.blocks-kept,
                         recomputed_iterations=(a.blocks-kept)*a.work))
    return {"recovery":rows}


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("section",choices=["coordination","waiting","steps","recovery"])
    p.add_argument("--out",type=Path,default=ROOT/"tests/results")
    inputs = p.add_mutually_exclusive_group()
    inputs.add_argument("--source",type=Path,help="D31 publication directory for 24-hour population and event counts")
    inputs.add_argument("--plan",type=Path,help="use the placed plan as the population when the publication is unavailable")
    p.add_argument("--round-fd", type=int, help="write completed waiting rounds to this inherited descriptor")
    p.add_argument("--cli-counts",default="1,16,128,1024",help="simultaneous model-waiting CLIs per backend")
    p.add_argument("--cli-timeout",type=int,default=180,help="deadline for one CLI point in seconds")
    p.add_argument("--micro-results",type=Path,help="reuse an official check-guest.sh micro directory with linux.json")
    p.add_argument("--quality",type=Path)
    p.add_argument("--task-run",action="append",type=Path,default=[],help="native Q1 task run.json with per-process observations")
    p.add_argument("--probe",type=Path,help="completed synthetic single-reply Codex q1_probe.py output")
    p.add_argument("--controlled",action="store_true",help="run real isolated CLI with fixed tool responses")
    p.add_argument("--steps",type=int,default=3)
    p.add_argument("--blocks",type=int,default=32)
    p.add_argument("--work",type=int,default=4096)
    p.add_argument("--repeat",type=int,default=3)
    p.add_argument("--seed",type=int,default=17)
    a = p.parse_args(argv)
    try:
        a.cli_counts = [int(v) for v in a.cli_counts.split(",")]
    except ValueError:
        p.error("CLI counts must be comma-separated integers")
    if min(a.cli_timeout,a.blocks,a.work,a.repeat,a.steps,*a.cli_counts)<1:
        p.error("sample sizes must be positive")
    a.out.mkdir(parents=True,exist_ok=True)
    dest = Path(tempfile.mkdtemp(prefix=a.section+"-",dir=a.out)).resolve()
    if a.section=="steps":
        data = steps(a,dest)
    elif a.section=="waiting":
        attempts = []
        for trial in range(1,a.repeat+1):
            started = time.monotonic_ns()
            folder = dest/f"round-{trial}"
            folder.mkdir()
            for row in waiting_grid(a.cli_counts,folder,a.cli_timeout):
                attempts.append(dict(row,trial=trial))
            csv_rows(dest/"waiting-cli.csv",attempts)
            if a.round_fd is not None:
                event = dict(trial=trial, elapsed_ns=time.monotonic_ns()-started, observations=len(attempts))
                os.write(a.round_fd, (json.dumps(event)+"\n").encode())
        data = {"waiting-cli":attempts}
    elif a.section=="coordination":
        data = coordination(a,dest)
    else:
        data = recovery(a)
    for name,rows in data.items():
        csv_rows(dest/(name+".csv"),rows)
    write(dest/"result.json",dict(command=shlex.join([sys.executable,*sys.argv]),tables=data))
    print(dest, {k:len(v) for k,v in data.items()})
    return int(any(r.get("status") in ("PENDING","FAIL") for rows in data.values() for r in rows))


if __name__=="__main__":
    sys.exit(main())
