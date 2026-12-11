"""Compare wait4 with an independent delegated cgroup around the real asyncio worker."""
import argparse
import importlib.util
import json
import multiprocessing
import os
from pathlib import Path
import runpy
import socket
import struct
import subprocess
import sys
import tempfile
from threading import Thread
import time


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def inside(mode, args):
    out = Path("/measure")
    if mode in ("--worker", "--resident-worker"):
        import asyncio
        from matched import pool_factory, worker_file_limits
        from worker import replay
        plan = json.loads(Path("/driver/plan.json").read_bytes())
        write(out / "worker-limits.json", worker_file_limits(plan))
        options = {}
        if mode == "--resident-worker":
            from resident import Sandbox
            options["sandbox_type"] = Sandbox
        result = asyncio.run(replay(plan, out, int(args[0]), pool_type=pool_factory(plan), **options))
        write(out / "linux-summary.json", result)
        return 0
    if mode == "--relay":
        start = time.process_time_ns()
        try:
            sys.argv = ["/driver/relay.py", *args]
            runpy.run_path(sys.argv[0], run_name="__main__")
        finally:
            write(out / "inside-relay.json", {"cpu_ns": time.process_time_ns() - start})
    else:
        spec = importlib.util.spec_from_file_location("account", "/driver/account.py")
        account = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(account)
        with socket.socket(socket.AF_UNIX) as channel:
            channel.connect("/relay/coverage.sock")
            channel.sendall(b"S")
            assert channel.recv(1) == b"A"
            code = account.run(args, str(out / "usage.json"))
            channel.sendall(b"F")
            assert channel.recv(1) == b"A"
            return code


def cpu(group):
    rows = (group / "cpu.stat").read_text().splitlines()
    return {key: int(value) for key, value in (row.split() for row in rows)}


def observe(listener, group, target, *, resident=False):
    try:
        channel, _ = listener.accept()
        with channel:
            pid, uid, _ = struct.unpack("3i", channel.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if uid != os.getuid() or channel.recv(1) != b"S":
                raise RuntimeError("unexpected coverage peer")
            (group / "cgroup.procs").write_text(str(pid))
            if resident:
                write(target.with_name("accountant.json"), {"pid": pid})
            sched = Path(f"/proc/{pid}/schedstat")
            def snapshot():
                return dict(cpu=cpu(group), observer_sched_ns=int(sched.read_text().split()[0]),
                            pids=list(map(int, (group / "cgroup.procs").read_text().split())))
            first = snapshot()
            channel.sendall(b"A")
            if channel.recv(1) != b"F":
                if resident:
                    write(target.with_name("account-interrupted.json"), {"observer_pid": pid, "reason": "worker accounting channel closed before finish"})
                    return
                raise RuntimeError("worker ended before the coverage handshake")
            last = snapshot()
            write(target, dict(observer_pid=pid, before=first, after=last,
                               cgroup_worker_ns=(last["cpu"]["usage_usec"]-first["cpu"]["usage_usec"])*1000
                               - (last["observer_sched_ns"]-first["observer_sched_ns"])))
            channel.sendall(b"A")
    finally:
        listener.close()


def outer(folder, port, pipe, target):
    from baselines.q1_relay import outside
    start = time.process_time_ns()
    with outside(folder, [port], backlog=256):
        pipe.send(True)
        pipe.recv()
    write(target, dict(cpu_ns=time.process_time_ns() - start))


def run(trace, output, *, matched=True, port=0, resident=False):
    tests = Path(__file__).resolve().parents[2]
    sys.path.insert(0, str(tests))
    from baselines.q1_cli import namespace
    from q1.proxy import Recorder, serving
    from q1.trace import check_wakes
    from q1.trace_model import TraceModel
    from q1.trace_run import model_score
    from campaigns.t0382.runtime import config
    from campaigns.t0385.matched import recipes, validate_recipes
    from campaigns.t0385.pair import save_wire
    output.mkdir(parents=True)
    trace = json.loads(trace.read_bytes())
    model = TraceModel(trace, cli_sessions=not matched)
    group_path = Path("/proc/self/cgroup").read_text().split("::", 1)[1].strip()
    group = Path("/sys/fs/cgroup") / group_path.lstrip("/") / ("worker-" + str(os.getpid()))
    group.mkdir()
    try:
        with tempfile.TemporaryDirectory() as temporary, serving(Recorder(output / "model", model, count_http=True), port=port) as rec:
            base = Path(temporary)
            sockets, work = base / "sockets", base / "work"
            sockets.mkdir()
            work.mkdir()
            plan = config(trace, TraceModel(trace, cli_sessions=True) if matched else model)
            if matched:
                plan["native_recipes"] = recipes(trace)
                validate_recipes(plan)
            write(base / "plan.json", plan)
            listener = socket.socket(socket.AF_UNIX)
            listener.bind(str(sockets / "coverage.sock"))
            listener.listen(1)
            listener.settimeout(120)
            observer = Thread(target=observe, args=(listener, group, output / "cgroup.json"),
                              kwargs={"resident": resident}, daemon=True)
            observer.start()
            cmd = namespace(work, sockets, output, [])
            if resident:
                if not matched:
                    raise ValueError("resident sandbox requires matched transport")
                cmd += ["--ro-bind", str(tests / "campaigns/t0386/resident.py"), "/driver/resident.py"]
            worker_mode = "--resident-worker" if resident else "--worker"
            worker = tests / "campaigns/t0382/worker.py"
            if matched and not resident:
                from campaigns.t0385.linux_image import digest, registered_worker
                worker = registered_worker(base / "worker.py")
                write(output / "asyncio-worker.json", {"sha256": digest(worker)})
            cmd += ["--ro-bind", str(base / "plan.json"), "/driver/plan.json",
                    "--ro-bind", str(worker), "/driver/worker.py",
                    "--ro-bind", str(tests / "baselines/trace_cli_effect.py"), "/opt/q1/q1_effect.py",
                    "--ro-bind", str(tests / "campaigns/t0385/matched.py"), "/driver/matched.py",
                    "--ro-bind", str(Path(__file__).resolve()), "/driver/coverage.py",
                    "python3", "-B", "/driver/coverage.py", "--relay", "--backlog", "256", str(rec.port),
                    "python3", "-B", "/driver/coverage.py", "--account",
                    "python3", "-B", *(["/driver/coverage.py", worker_mode] if matched else ["/driver/worker.py"]), str(rec.port)]
            parent, child = multiprocessing.Pipe()
            relay = multiprocessing.Process(target=outer, args=(sockets, rec.port, child, output / "outside-relay.json"))
            relay.start()
            child.close()
            try:
                if not parent.poll(60) or not parent.recv():
                    raise RuntimeError("outside relay failed to start")
                with (output / "worker.log").open("w") as log:
                    if resident:
                        from campaigns.t0386.supervise import run_namespace
                        run_namespace(cmd, log, group, output, timeout=2400)
                    else:
                        subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=2400)
            finally:
                if resident:
                    from campaigns.t0386.supervise import finish
                    finish(parent, relay, observer, listener, group, output)
                else:
                    parent.send(True)
                    relay.join(30)
            observer.join(10)
            if relay.exitcode != 0:
                raise RuntimeError("outside relay failed")
        census = json.loads((output / "cgroup.json").read_bytes())
        usage = json.loads((output / "usage.json").read_bytes())
        if census["after"]["pids"] != [census["observer_pid"]]:
            raise RuntimeError("descendants remain after the worker was reaped")
        wait = usage["user_ns"] + usage["system_ns"]
        score = model_score(trace, rec.calls)
        wire = save_wire(rec, output)
        write(output / "wire-summary.json", dict(wire, attempts=len(rec.calls), model_port=rec.port))
        wake = check_wakes(trace, [json.loads(line) for line in (output/"wakes.jsonl").read_text().splitlines()])
        write(output / "model-check.json", score)
        write(output / "wake-check.json", wake)
        if any(wake[n] for n in ("missed","duplicate","wrong","unexpected","invalid_wakes")):
            raise ValueError("host wake observations differ from the plan")
        if any(score[n] for n in ("missing", "duplicate", "wrong")):
            raise ValueError("coverage run did not execute the registered model workload")
        write(output / "comparison.json", dict(wait4_ns=wait, cgroup_worker_ns=census["cgroup_worker_ns"],
             difference_ns=census["cgroup_worker_ns"] - wait, remaining_descendants=0,
             inner_relay_cpu_ns=json.loads((output / "inside-relay.json").read_bytes())["cpu_ns"],
             outer_relay_cpu_ns=json.loads((output / "outside-relay.json").read_bytes())["cpu_ns"],
             method="delegated cgroup cpu.stat less the wait4/RSS observer's own schedstat"))
    finally:
        group.rmdir()


if __name__ == "__main__":
    if sys.argv[1] in ("--relay", "--account", "--worker", "--resident-worker"):
        sys.exit(inside(sys.argv[1], sys.argv[2:]))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--original-transport", action="store_true")
    args = parser.parse_args()
    run(args.trace.resolve(), args.output.resolve(), matched=not args.original_transport, port=args.port)
