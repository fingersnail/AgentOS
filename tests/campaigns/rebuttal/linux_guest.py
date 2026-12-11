"""Run one Linux peer in its own guest cgroup, measuring the whole workload tree."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import resource
import subprocess
import shutil
import sys
import time
from types import SimpleNamespace


def workload(spec, data=Path("/tmp/peer-data")):
    data.mkdir(exist_ok=True)
    if spec["experiment"] in ("E0", "E5"):
        driver = Path(__file__).resolve().parents[2] / "q1_motivation.py"
        command = [sys.executable, "-B", driver, spec["side"], "--out", data, "--repeat", str(spec["repeat"])]
        if spec["side"] == "recovery":
            return subprocess.call(command)
        command.extend(["--cli-counts", ",".join(map(str, spec["counts"])), "--cli-timeout", str(spec["timeout"])])
        if spec["experiment"] == "E0":
            fd = int(os.environ["WAITING_ROUND_FD"])
            return subprocess.call([*command, "--round-fd", str(fd)], pass_fds=(fd,))
        return subprocess.call(command)
    from bench_q1 import trace_trial
    from q1.metrics import csv_rows
    path = Path("/tmp/plan.json")
    row = trace_trial(SimpleNamespace(timeout=spec["timeout"]), path, json.loads(path.read_bytes()),
                      spec["side"], "full", data, None)
    if row.get("workload_sha256") != spec["plan_sha256"]:
        raise ValueError("Linux trace input differs from the registered plan")
    csv_rows(data / "trial.csv", [row])
    return int(row["status"] != "MEASURED")


def remaining_processes(group):
    events = dict(line.split() for line in (group / "cgroup.events").read_text().splitlines())
    populated = bool(int(events["populated"]))
    pids = set()
    if populated:
        for membership in group.rglob("cgroup.procs"):
            try:
                pids.update(membership.read_text().split())
            except FileNotFoundError:
                continue  # An empty child group can disappear during enumeration.
    return populated, sorted(pids, key=int)


def supervise():
    from q1.account import resident_bytes
    spec = json.loads(Path("/m7/input.json").read_bytes())
    mount = Path("/sys/fs/cgroup")
    if not (mount / "cgroup.controllers").is_file():
        subprocess.run(["/early/mount", "-t", "cgroup2", "none", str(mount)], check=True)
    for name in ("input.json", "plan.json", "codex", "claude"):
        src = Path("/m7") / name
        if src.is_file():
            shutil.copyfile(src, Path("/tmp") / name)
            (Path("/tmp") / name).chmod(0o755 if name in ("codex", "claude") else 0o644)
    os.environ["PATH"] = "/tmp:/usr/bin:/early"
    data = Path("/tmp/peer-data")
    data.mkdir()
    os.chown(data, 1000, 1000)
    os.chown("/tmp/home", 1000, 1000)
    group = mount / "paper-peer"
    group.mkdir()
    # Keep the outer accounting group supervisor-owned. The peer can create
    # child meters and move its workers within its own workload subtree.
    inner = group / "workload"
    inner.mkdir()
    os.chown(inner, 1000, 1000)
    os.chown(inner / "cgroup.procs", 1000, 1000)
    lane_nofile = resource.getrlimit(resource.RLIMIT_NOFILE)
    collector_nofile = None
    if "plan_sha256" in spec:
        # One trace dispatcher owns the descriptors for many independent lanes.
        # Preserve both inherited lane limits before the job drops privileges.
        ceiling = int(Path("/proc/sys/fs/nr_open").read_text())
        hard = lane_nofile[1]
        collector_nofile = hard if hard == resource.RLIM_INFINITY else max(ceiling, hard)

    def join():
        (inner / "cgroup.procs").write_text(str(os.getpid()))
        if collector_nofile is not None:
            resource.setrlimit(resource.RLIMIT_NOFILE, (collector_nofile, collector_nofile))
        os.setgroups([])
        os.setgid(1000)
        os.setuid(1000)
    started = time.monotonic_ns()
    peak_rss = peak_pss = None
    samples = 0
    record_rounds = spec["experiment"] == "E0" and spec["side"] == "waiting"
    with ExitStack() as stack:
        fds = ()
        env = os.environ.copy()
        if collector_nofile is not None:
            env["Q1_LANE_NOFILE"] = f"{lane_nofile[0]}:{lane_nofile[1]}"
        if record_rounds:
            stream = stack.enter_context(Path("/out/waiting-rounds.jsonl").open("xb"))
            fds = (stream.fileno(),)
            env["WAITING_ROUND_FD"] = str(stream.fileno())
        proc = stack.enter_context(subprocess.Popen(
            [sys.executable, "-B", "/tmp/offline/src/tests/campaigns/rebuttal/linux_guest.py", "workload"],
            preexec_fn=join, env=env, pass_fds=fds))
        while proc.poll() is None:
            processes = []
            rss = resident_bytes(proc.pid, processes)
            if processes:
                peak_rss = max(peak_rss or 0, rss)
            if processes and all(p["pss_bytes"] is not None for p in processes):
                peak_pss = max(peak_pss or 0, sum(p["pss_bytes"] for p in processes))
            samples += 1
            time.sleep(.05)
    counters = {line.split()[0]: int(line.split()[1]) for line in (group / "cpu.stat").read_text().splitlines()}
    populated, remaining = remaining_processes(group)
    receipt = dict(deployment="linux-kvm-gpusrv62", vcpus=len(os.sched_getaffinity(0)), elapsed_ns=time.monotonic_ns()-started,
                   exit_code=proc.returncode, memory_samples=samples, peak_tree_rss_bytes=peak_rss,
                   peak_tree_pss_bytes=peak_pss, cpu_stat=counters, tree_cpu_ns=counters["usage_usec"]*1000,
                   populated_after_exit=populated, pids_after_exit=remaining, **spec)
    if collector_nofile is not None:
        receipt.update(collector_nofile=[collector_nofile, collector_nofile], lane_nofile=lane_nofile)
    shutil.copytree(data, "/out/data")
    Path("/out/guest-tree.json").write_text(json.dumps(receipt))
    return proc.returncode or int(populated or peak_pss is None)


if __name__ == "__main__":
    if sys.argv[1:] == ["workload"]:
        sys.exit(workload(json.loads(Path("/tmp/input.json").read_bytes())))
    sys.exit(supervise())
