"""Select Linux benchmark conditions and reduce the published interpreter observations."""
import json
from pathlib import Path
import subprocess
import sys
from uuid import UUID

from benchmarks.core import Pending, ROOT


MODES = ("none", "interpreter", "scheduler", "both")
EXT = ROOT / "tools/linux-ext"


def switches(mode):
    return dict(scheduler="on" if mode in ("scheduler","both") else "off",
                interpreter="on" if mode in ("interpreter","both") else "off")


def launcher(ext, out, mode, command, python="python3"):
    flags = switches(mode)
    return [python,str(ext/"launch.py"),"run","--out",str(out),"--scheduler",flags["scheduler"],
            "--interpreter",flags["interpreter"],"--",*command]


def launch_evidence(record, mode):
    expected = switches(mode)
    if any(record.get(k)!=v for k,v in expected.items()) or not record.get("finished"):
        raise ValueError("Linux launcher did not finish with the requested switches")
    if expected["scheduler"]=="on" and not all(record.get(k,{}).get("observing")
                                              for k in ("scheduler_start","scheduler_end")):
        raise ValueError("Linux wait observer unavailable at a measurement boundary")
    fields = ("scheduler_decisions","peak_wait_edges","interpreter_steps")
    if any(type(record.get(k)) is not int or record[k]<0 for k in fields):
        raise ValueError("Linux launcher counters unavailable")
    return dict(linux_effective=expected, **{k:record[k] for k in fields})


def run_batch(tasks,cache,out,timeout,trace_steps,mode,cli="codex",provider_args=()):
    if not (EXT/"launch.py").is_file():
        raise Pending("tools/linux-ext/launch.py is missing on the selected Linux target")
    if switches(mode)["scheduler"]=="on":
        probe = subprocess.run([sys.executable,str(EXT/"scheduler.py"),"status"],capture_output=True)
        if probe.returncode or not json.loads(probe.stdout).get("observing"):
            raise Pending("selected Linux target has no active m7_wait observer")
    output = out/"linux-launch"
    worker = [sys.executable,"-B",str(ROOT/"tests/q1_linux_tasks.py"),"--cache",str(cache.resolve()),
              "--out",str(out),"--timeout",str(timeout),"--cli",cli]
    if trace_steps:
        worker.append("--trace-steps")
    worker.extend(provider_args)
    worker.extend(t.name for t in tasks)
    result = subprocess.run(launcher(EXT,output,mode,worker,sys.executable),stdout=subprocess.DEVNULL)
    state = output/"run.json"
    if not state.is_file() or result.returncode:
        raise RuntimeError(f"Linux task batch launcher exited {result.returncode}; inspect linux-launch/run.json")
    record = json.loads(state.read_bytes())
    evidence = launch_evidence(record,mode)
    if evidence["linux_effective"]["interpreter"]=="on":
        steps = interpreter_evidence([(None,output/"interpreter.jsonl",0)],out/"interpreter-steps.json")
        if evidence["interpreter_steps"]!=steps["interpreter_steps"]:
            raise ValueError("interpreter log differs from launcher count")
        evidence.update(steps)
    return json.loads((out/"tasks.json").read_bytes()),evidence


def conditions(sides, modes, workload):
    baseline = "codex" if workload == "tasks" else "portal"
    labels = {"none": baseline, "interpreter": "interpreter" if workload == "tasks" else "portal-interpreter",
              "scheduler": baseline + "-scheduler", "both": baseline + "-both"}
    points = {}
    for side in sides:
        if side == "linux-ext":
            points.update((labels[m], m) for m in modes or MODES)
        else:
            points[side] = None if side == "guest" else "interpreter" if side == "interpreter" else "none"
    return list(points.items())


def target(value):
    if value in ("local", "vm"):
        return value
    if value.startswith("boot:"):
        return "boot:" + str(UUID(value[5:]))
    raise ValueError("use local, vm, or boot:<Linux boot ID>")


def check_target(selected, workload):
    if workload == "trace":
        if selected != "vm":
            raise Pending("Portal trace requires the separately deployed VM selected by --linux-target vm and --vm-address")
    elif selected == "vm":
        raise Pending("run the task driver inside the selected VM with --linux-target boot:<its boot ID>")
    elif selected != "local":
        current = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
        if selected != "boot:" + current:
            raise Pending("this Linux boot ID differs from the requested target")


def interpreter_evidence(paths, output):
    steps = []
    for task, path, offset in paths:
        with path.open("rb") as stream:
            if stream.seek(0, 2) < offset:
                raise ValueError("interpreter statistics file rotated during trial")
            stream.seek(offset)
            for line in stream:
                row = json.loads(line)
                if row.get("language") not in ("python", "shell") or any(
                        type(row.get(k)) is not int or row[k] < 0 for k in ("worker", "duration_ns", "bytes")):
                    raise ValueError("invalid M7_INTERPRETER_STATS row")
                steps.append(dict(task=task, **{k: row[k] for k in ("language", "worker", "duration_ns", "bytes")}))
    output.write_text(json.dumps(steps) + "\n")
    return dict(interpreter_steps=len(steps), interpreter_duration_ns=sum(r["duration_ns"] for r in steps),
                interpreter_bytes=sum(r["bytes"] for r in steps),
                interpreter_workers=len({(r["task"], r["language"], r["worker"]) for r in steps}))
