"""Privileged tracepoint collection and resource sampling stay outside all CLI process trees."""

import contextlib
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from cohort_trace import Trace, difference
from scheduler import Maps, identity


def used_memory():
    data = dict(line.split(":", 1) for line in Path("/proc/meminfo").read_text().splitlines())
    return (int(data["MemTotal"].split()[0]) - int(data["MemAvailable"].split()[0])) * 1024


def cpu_ticks():
    fields = list(map(int, Path("/proc/stat").read_text().splitlines()[0].split()[1:]))
    return sum(fields[i] for i in (0, 1, 2, 5, 6))


class SchedulerCost:
    """Read cumulative counters once per boundary, including the idle cost in control windows."""

    def __init__(self):
        self.maps = Maps()
        pid, _ = identity()
        self.observer = Path(f"/proc/{pid}/schedstat")

    def sample(self):
        programs = json.loads(subprocess.check_output(["bpftool", "-j", "prog", "show"]))
        callbacks = {p["name"]: p.get("run_time_ns", 0) for p in programs
                     if p["type"] == "struct_ops" and p["name"].startswith("wait_")}
        if not callbacks or not any(callbacks.values()):
            raise RuntimeError("missing kernel runtime statistics for the attached scheduler")
        return dict(observer_cpu_ns=int(self.observer.read_text().split()[0]),
                    scheduler_bpf_ns=sum(callbacks.values()),
                    **{"bpf_" + key + "_ns": value for key, value in callbacks.items()},
                    **{"scx_" + key: value for key, value in self.maps.counters().items()})


def process_list():
    result = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            argv = path.read_bytes().split(b"\0")
            if argv[0]:
                result.append(dict(pid=int(path.parent.name), program=os.fsdecode(argv[0]),
                                   script=next((os.fsdecode(x) for x in argv[1:] if x.endswith(b".py")), None)))
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            pass
    return sorted(result, key=lambda r:r["pid"])


def supervise(out, common):
    timed = "--host-port" in common
    uid, gid = int(os.environ["M7_FIXTURE_UID"]), int(os.environ["M7_FIXTURE_GID"])
    if (
        os.geteuid() != 0
        or uid == 0
        or len(os.sched_getaffinity(0)) != 8
        or (not timed and not Path("/m7/cohort-trace.o").is_file())
    ):
        raise ValueError("expected an eight-vCPU benchmark guest with a separate CLI user")
    raw = out / "raw"
    raw.mkdir()
    (out / "environment.json").write_text(
        json.dumps(
            dict(
                boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                vcpus=len(os.sched_getaffinity(0)),
                mem_total_kib=int(Path("/proc/meminfo").read_text().splitlines()[0].split()[1]),
                bpf_stats_enabled=int(Path("/proc/sys/kernel/bpf_stats_enabled").read_text()),
                diagnostic_hooks=not timed, measurement="host-window" if timed else "diagnostic-only", task_seed=17,
                arguments=common,
            )
        )
    )
    def boundary(op, name):
        with (out / "host-events.jsonl").open("a") as stream:
            print(json.dumps(dict(trial=name, phase=op, ack=timed)), file=stream)
        if timed:
            ack = out / ".boundary"
            deadline = time.monotonic() + 10
            while not ack.exists() or ack.read_text() != op:
                if time.monotonic() >= deadline:
                    raise TimeoutError("host did not acknowledge QEMU " + op + " sample")
                time.sleep(.001)
    with tempfile.TemporaryDirectory(prefix="m7-cohorts-") as tmp, contextlib.ExitStack() as stack:
        # Only this disposable guest is profiled. Account the same hooks for both policies.
        if not timed:
            stats = Path("/proc/sys/kernel/bpf_stats_enabled")
            previous = stats.read_text()
            stats.write_text("1\n")
            stack.callback(stats.write_text, previous)
            scheduler = SchedulerCost()
        root = Path(tmp)
        os.chown(root, uid, gid)
        child_env = os.environ.copy()
        if "--task-vm" in common:
            from task_environment import task_systems
            if not timed or "--bundle-tasks" not in common:
                raise ValueError("Q553 requires a fixed-provider bundle cell")
            views = root / "task-systems"
            size = int(common[common.index("--sessions") + 1])
            port = int(common[common.index("--host-port") + 1])
            stack.enter_context(task_systems(views, size, uid, gid, port))
            child_env["M7_TASK_VIEWS"] = str(views)
            environment = out / "environment.json"
            facts = json.loads(environment.read_bytes())
            facts["task_network"] = json.loads((views / "network.json").read_bytes())
            environment.write_text(json.dumps(facts))
        trace = None if timed else stack.enter_context(contextlib.closing(Trace("/m7/cohort-trace.o")))
        monitor, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        stack.enter_context(monitor)
        with peer:
            proc = subprocess.Popen(
                [
                    sys.executable,
                    "-B",
                    str(Path(__file__).with_name("cohort.py")),
                    "--out",
                    str(root),
                    "--worker-fd",
                    str(peer.fileno()),
                    *common,
                ],
                pass_fds=(peer.fileno(),),
                user=uid,
                env=child_env,
                group=gid,
                extra_groups=[],
            )
        active = None
        peak = 0
        metrics = {}
        try:
            while True:
                if active and not timed:
                    peak = max(peak, used_memory())
                if not select.select([monitor], [], [], 0.05 if active and not timed else None)[0]:
                    continue
                msg = monitor.recv(1024)
                if not msg:
                    break
                op, name = json.loads(msg)
                if not re.fullmatch(r"[a-z0-9-]+", name):
                    raise ValueError("invalid cohort name")
                if op == "start" and active is None:
                    if timed:
                        inventory = process_list()
                        from scheduler import snapshot
                        policy_start = snapshot() if "on" in common[common.index("--scheduler")+1:common.index("--interpreter")] else {}
                        active, start = name, time.monotonic_ns()
                    else:
                        cost = scheduler.sample()
                        before, ticks, initial = trace.sample(), cpu_ticks(), used_memory()
                        active, peak, start = name, initial, time.monotonic_ns()
                elif op == "end" and active == name:
                    elapsed = time.monotonic_ns() - start
                    if timed:
                        boundary(op, name)
                        last = snapshot() if policy_start else {}
                        decisions = (last.get("counters", {}).get("decisions", 0)
                                     - policy_start.get("counters", {}).get("decisions", 0))
                        metrics[name] = dict(scheduler_observing=last.get("observing", False), scheduler_decisions=decisions, window_ns=elapsed, measurement="host-window",
                                             processes_at_start=inventory)
                    else:
                        metrics[name] = dict(
                            **difference(before, trace.sample()),
                            guest_cpu_ns=(cpu_ticks() - ticks) * 1_000_000_000 // os.sysconf("SC_CLK_TCK"),
                            guest_initial_bytes=initial, guest_peak_bytes=max(peak, used_memory()), window_ns=elapsed)
                        metrics[name].update({k: value - cost[k] for k, value in scheduler.sample().items()})
                    active = None
                elif op == "service":
                    shutil.copyfile(root / f"service-{name}.json", out / f"service-{name}.json")
                elif op == "save":
                    data = json.loads((root / name / "batch.json").read_text())
                    data["guest"] = metrics.pop(name, None)
                    (raw / f"{name}.json").write_text(json.dumps(data) + "\n")
                else:
                    raise ValueError("misordered guest measurement marker")
                if op in ("start", "end"):
                    if op == "start" or not timed:
                        boundary(op, name)
                monitor.send(b"ok")
            return proc.wait()
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait()
