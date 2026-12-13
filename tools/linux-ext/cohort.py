"""Run concurrent checked CLI tasks on one eight-vCPU Linux guest."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import itertools
import json
import os
from pathlib import Path
import resource
import shutil
import socket
import subprocess
import sys
import threading

from bench import TASKS, instances, trial
from clients import DEFAULT_SESSION_TIMEOUT, select_deployment
from replay import ArrivalBarrier, ReadyClients
from warm_slot import WarmSlot, idle_services
import terminal_tasks

HERE = Path(__file__).resolve().parent


def marker(channel, op, name):
    channel.send(json.dumps([op, name]).encode())
    if channel.recv(128) != b"ok":
        raise RuntimeError("guest measurement supervisor disconnected")


def session(index, report, deployment, policy, mode):
    usage = report["usage"]
    wall = report["wall_ns"]
    model = report["model_wait_ns"]
    if not (
        len(report["steps"]) == (len(report["file_rounds"]) - 1 if "file_rounds" in report else 2)
        and usage["peak_processes"] > 0
        and usage["peak_threads"] > 0
        and 0 < model <= wall
    ):
        raise ValueError("missing checked steps, process measurements or model interval")
    if (
        not deployment["finished"]
        or deployment["status"] != 0
        or deployment["scheduler"] != policy
        or deployment["interpreter_steps"] != report.get("interpreter_steps", 2 if mode == "resident" else 0)
        or (
            policy == "on"
            and (not deployment["scheduler_end"]["observing"] or deployment["scheduler_decisions"] <= 0)
        )
    ):
        raise ValueError("deployment did not finish with the requested switches")
    return dict(
        session=index,
        **({"file_rounds": report["file_rounds"]} if "file_rounds" in report else {}),
        **({k:report[k] for k in ("shell_controls","shell_terminals") if k in report}),
        **({"shell_previews": report["shell_previews"]} if "shell_previews" in report else {}),
        completed=True,
        passed=report["passed"],
        fixed_tools=report.get("fixed_tools"),
        original_check=report["original_check"],
        started_ns=report["started_ns"],
        finished_ns=report["finished_ns"],
        cli_spawn_ns=usage["spawned_ns"],
        cli_exit_ns=usage["reaped_ns"],
        wall_ns=wall,
        model_wait_ns=model,
        other_ns=wall - model,
        cli_cpu_ns=usage["user_ns"] + usage["system_ns"],
        cli_peak_rss_bytes=usage["peak_rss_bytes"],
        peak_processes=usage["peak_processes"],
        peak_threads=usage["peak_threads"],
        rss_samples=usage["rss_samples"],
        worker_cpu_ns=report["worker"].get("worker_cpu_ns", 0),
        policy=report["scheduler"],
        checked_steps=len(report["steps"]),
        pending_tool_polls=report["pending_tool_polls"],
        model_requests=report["model_requests"],
        model_calls=report.get("model_calls"),
        rendezvous_ns=report["rendezvous_ns"],
        first_model_request_ns=report["first_model_request_ns"],
        cohort_release_ns=report["cohort_release_ns"],
    )


def batch(root, channel, size, cli, policy, mode, task_label, tasks, slots, timeout, model_proxy=None, host_port=None):
    name = f"{size}-{cli}-{policy}-{mode}-{task_label}"
    out = root / name
    out.mkdir()
    began = threading.Event()

    def start():
        marker(channel, "start", name)
        began.set()

    gate = ArrivalBarrier(size, timeout, start)
    ended = threading.Event()
    def stop():
        marker(channel, "end", name)
        ended.set()
    finished = threading.Barrier(size, action=stop) if host_port else None
    ready_clients = ReadyClients(size, timeout) if not host_port else None

    def run_trial(index):
        task = tasks[index]
        try:
            warm = slots[index] if mode == "resident" else None
            row = trial(
                cli,
                mode,
                task,
                2,
                out / str(index),
                timeout,
                Path("/m7/step-clock"),
                policy,
                0,
                warm,
                gate,
                ready_clients,
                model_proxy=model_proxy, lane=index, host_port=host_port, finished=finished,
            )
            if host_port:
                return dict(row, session=index, task=task.name)
            deployment = json.loads((out / str(index) / "deployment/run.json").read_text())
            return dict(session(index, row, deployment, policy, mode), task=task.name)
        except Exception as exc:
            if not began.is_set():
                gate.abort()
            elif finished and not ended.is_set() and not finished.broken:
                # A failed CLI still participates in the completion boundary.
                # Its peers can finish and retain their own measurements.
                finished.wait()
            if ready_clients and ready_clients.released is None:
                ready_clients.barrier.abort()
            result = dict(session=index, task=task.name, passed=False, error=f"{type(exc).__name__}: {str(exc)[:600]}")
            check_file = out / str(index) / "original-check.json"
            if check_file.is_file():
                result["original_check"] = json.loads(check_file.read_text())
            usage_file = out / str(index) / "usage.json"
            if usage_file.exists():
                usage = json.loads(usage_file.read_text())
                result.update(
                    cli_spawn_ns=usage["spawned_ns"],
                    cli_exit_ns=usage["reaped_ns"],
                    peak_processes=usage["peak_processes"],
                    peak_threads=usage["peak_threads"],
                    cli_peak_rss_bytes=usage["peak_rss_bytes"],
                )
            return result

    def run(index):
        result = run_trial(index)
        execution = out / str(index) / "dsh-execution.json"
        if execution.is_file():
            result["dsh_execution"] = json.loads(execution.read_bytes())
        receipt = out / str(index) / "task-environment.json"
        if receipt.is_file():
            result["task_environment"] = json.loads(receipt.read_bytes())
        return result

    with ThreadPoolExecutor(max_workers=size) as jobs:
        rows = list(jobs.map(run, range(size)))
    if began.is_set() and not ended.is_set():
        marker(channel, "end", name)
    # The supervisor saves batch.json before the worker removes its lane directories.
    # Keep the original receipt bytes in that same capture, after the measured window.
    for row, task in zip(rows, tasks):
        if (getattr(task, "file_plan", None) or {}).get("recorded_sessions"):
            directory = out / str(row["session"]) / "recorded-sessions"
            row["recorded_session_files"] = {
                path.name: path.read_bytes().decode("utf-8")
                for path in sorted(directory.glob("*.json"))
                if not directory.is_symlink() and not path.is_symlink() and path.is_file()
            }
    result = dict(
        name=name,
        requested=size,
        cli=cli,
        scheduler=policy,
        interpreter=mode,
        task=task_label,
        sessions=rows,
    )
    (out / "batch.json").write_text(json.dumps(result))
    marker(channel, "save", name)
    shutil.rmtree(out)
    if getattr(tasks[0], "file_plan", None) or tasks[0].name in terminal_tasks.NAMES:
        count = sum(bool(row.get("completed")) for row in rows)
        print(f"{name} {count}/{size} finished; host original checks pending", flush=True)
    else:
        count = sum(row["passed"] for row in rows)
        print(f"{name} {count}/{size} checked", flush=True)


def worker(args):
    hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (min(hard, 32768) if hard >= 0 else 32768, hard))
    catalog, _ = instances(17)
    if args.bundle_tasks or set(args.task).intersection(terminal_tasks.NAMES):
        catalog.update(terminal_tasks.guest_tasks(Path("/m7") / terminal_tasks.MANIFEST))
    configs = list(itertools.product(args.scheduler, args.interpreter))

    def mounts(name):
        task = catalog[name]
        roots = terminal_tasks.workspace_roots(task) if args.bundle_tasks else None
        return getattr(task, "tool_volume_sha256", None), roots

    with socket.socket(fileno=args.worker_fd) as channel:
        for size in args.sessions:
            with contextlib.ExitStack() as stack:
                batches = terminal_tasks.batches(args.task, size, args.mixed, args.seed)
                slots = []
                lifetimes = []
                if "resident" in args.interpreter:
                    for name in batches[0][1]:
                        lifetime = stack.enter_context(contextlib.ExitStack())
                        lifetimes.append(lifetime)
                        digest, roots = mounts(name)
                        slots.append(lifetime.enter_context(contextlib.closing(
                            WarmSlot(workspace_roots=roots, volume_digest=digest))))
                    idle = idle_services(slots)
                    (args.out / f"service-{size}.json").write_text(json.dumps(idle))
                    marker(channel, "service", str(size))
                for index, (cli, (label, order)) in enumerate(itertools.product(args.cli, batches)):
                    # A slot owns its mount namespace for the lifetime of its template.
                    for lane, slot in enumerate(slots):
                        digest, roots = mounts(order[lane])
                        if (slot.volume_digest, slot.workspace_roots) != (digest, roots):
                            lifetimes[lane].close()
                            slots[lane] = lifetimes[lane].enter_context(contextlib.closing(
                                WarmSlot(workspace_roots=roots, volume_digest=digest)))
                    first = index % len(configs)
                    for policy, mode in configs[first:] + configs[:first]:
                        batch(
                            args.out,
                            channel,
                            size,
                            cli,
                            policy,
                            mode,
                            label, [catalog[name] for name in order],
                            slots,
                            args.trial_timeout,
                            args.model_proxy, args.host_port,
                        )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--sessions", type=int, nargs="+", default=[1, 16, 128])
    p.add_argument("--cli", choices=("codex", "claude", "dsh"), nargs="+", default=["codex", "claude"])
    p.add_argument("--scheduler", choices=("off", "on"), nargs="+")
    p.add_argument(
        "--interpreter", choices=("default", "resident"), nargs="+"
    )
    p.add_argument("--task", nargs="+", default=list(TASKS))
    p.add_argument("--bundle-index", type=Path, help="registered, hash-verified task bundles on the host")
    p.add_argument("--bundle-tasks", action="store_true", help=argparse.SUPPRESS)
    p.add_argument("--task-vm", action="store_true", help="use Q553 in a fixed-provider bundle cell")
    p.add_argument("--memory-mib", type=int, default=32768)
    p.add_argument("--trial-timeout", type=int, help="hard wall-clock limit in seconds for each guest arm")
    p.add_argument("--model-proxy", help="HTTP address of the shared D42 loopback delay proxy")
    p.add_argument("--mixed", action="store_true", help="use the native Terminal-Bench task order within a cohort")
    p.add_argument("--file-interface-v2", action="store_true", help="execute and record the shared file delivery plan")
    p.add_argument("--seed", type=int, default=17, help="mixed task ordering seed")
    p.add_argument("--collect-only", action="store_true", help="save the guest recording for later host grading")
    p.add_argument("--timeout", "--idle-timeout", type=int, default=7200, help="maximum seconds without guest boundary or completed model turn")
    p.add_argument("--worker-fd", type=int, help=argparse.SUPPRESS)
    p.add_argument("--guest", action="store_true", help=argparse.SUPPRESS)
    p.add_argument("--host-port", type=int, help=argparse.SUPPRESS)
    p.add_argument("--timed-cell", action="store_true", help=argparse.SUPPRESS)
    p.add_argument("--diagnostics", action="store_true", help="collect guest scheduler and per-process diagnostics separately")
    p.add_argument("--delay", choices=("none", "uniform", "empirical", "recorded"), default="none")
    p.add_argument("--timing", type=Path)
    p.add_argument("--rotation", type=int, default=0)
    args = p.parse_args()
    select_deployment(p, args)
    args.arm_timeout = args.trial_timeout
    if args.trial_timeout is None:
        args.trial_timeout = DEFAULT_SESSION_TIMEOUT
    names = set(terminal_tasks.NAMES)
    if args.bundle_index:
        if args.guest or args.worker_fd is not None:
            p.error("host bundle index cannot be passed to a guest")
        from terminal_bundles import read_index
        names = set(read_index(args.bundle_index))
        args.bundle_tasks = True
    elif args.bundle_tasks:
        if not args.guest and args.worker_fd is None:
            p.error("bundle tasks require --bundle-index")
        names = set(json.loads((Path("/m7") / terminal_tasks.MANIFEST).read_bytes())["tasks"])
    if set(args.task) - (set(TASKS) | names):
        p.error("unknown task in requested matrix")
    if args.mixed and not set(args.task).issubset(names):
        p.error("--mixed requires Terminal-Bench tasks")
    if args.file_interface_v2 and not set(args.task).issubset(names):
        p.error("--file-interface-v2 requires Terminal-Bench tasks")
    if args.model_proxy:
        from model_route import proxy_port
        try:
            proxy_port(args.model_proxy)
        except ValueError as error:
            p.error(str(error))
    if any(not 1 <= n <= 128 for n in args.sessions) or args.trial_timeout < 1 or args.timeout < 1:
        p.error("sessions must be in 1..128 and timeout must be positive")
    for values in (args.sessions, args.cli, args.task, args.scheduler, args.interpreter):
        if len(values) != len(set(values)):
            p.error("duplicate matrix dimension")
    if args.worker_fd is not None:
        return worker(args)
    common = [
        "--sessions",
        *map(str, args.sessions),
        "--cli",
        *args.cli,
        "--task",
        *args.task,
        "--scheduler",
        *args.scheduler,
        "--interpreter",
        *args.interpreter,
        "--trial-timeout",
        str(args.trial_timeout),
    ]
    if args.bundle_tasks:
        common.append("--bundle-tasks")
    if args.task_vm:
        if not (args.bundle_tasks or args.bundle_index) or args.diagnostics or args.model_proxy:
            p.error("--task-vm requires a fixed-provider task bundle inside the Linux guest")
        common.append("--task-vm")
    if args.model_proxy:
        common += ["--model-proxy", args.model_proxy]
    if args.mixed:
        common += ["--mixed", "--seed", str(args.seed)]
    if args.file_interface_v2:
        common.append("--file-interface-v2")
    if args.host_port:
        common += ["--host-port", str(args.host_port)]
    if args.diagnostics:
        common += ["--diagnostics"]
    if args.guest:
        from cohort_measure import supervise

        return supervise(args.out, common)
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=False)
    if not os.environ.get("AGENT_OS_LINUX_CACHE"):
        subprocess.run(["sh", str(HERE / "build.sh")], check=True)
    if not args.diagnostics and not args.model_proxy:
        from timed_cells import collect
        return collect(args, common)
    guest = subprocess.run(
        [
            sys.executable,
            "-B",
            str(HERE / "guest.py"),
            *(["--bundle-index", str(args.bundle_index)] if args.bundle_index else []),
            "--out",
            str(args.out / "guest"),
            "--smp",
            "8",
            "--memory-mib",
            str(args.memory_mib),
            "--timeout",
            str(args.timeout),
            "--",
            "/bin/sh",
            "/m7/tools/linux-ext/check-guest.sh",
            "cohort",
            *common,
        ]
    )
    if (
        not (args.out / "guest/environment.json").is_file()
        or not (args.out / "guest/host-qemu.json").is_file()
    ):
        guest.check_returncode()
    if args.collect_only:
        return guest.returncode
    from cohort_export import export

    result = export(args.out / "guest", args.out)
    return guest.returncode or result


if __name__ == "__main__":
    sys.exit(main())
