#!/usr/bin/env python3
"""Run deterministic, checked CLI tool sequences using fresh identities and a loopback fixture."""

import argparse
import base64
import contextlib
import hashlib
import itertools
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile
import time

from summary import distribution

HERE = Path(__file__).resolve().parent
TESTS = HERE.parents[1] / "tests"
sys.path.insert(0, str(TESTS))
from baselines.q1_cli import command, final_text
from q1.tasks import instances, read_output, check
from replay import Replay
from cohort_relay import waiting_time
from warm_slot import WarmSlot, idle_services
from model_route import connection
import terminal_tasks

TASKS = {
    "group-sums": (
        "import csv, collections\nrows=csv.DictReader(open('samples.csv'))\nvalues=collections.Counter()\n"
        "for row in rows: values[row['label']]+=int(row['value'])",
        "json.dumps(values)",
    ),
    "range-counts": (
        "values=list(map(int,Path('numbers.txt').read_text().split()))",
        "json.dumps(dict(min=min(values),max=max(values),count=len(values)))",
    ),
    "word-counts": (
        "import collections\nvalues=collections.Counter(x.strip().lower() for p in Path('notes').glob('*.txt') "
        "for x in p.read_text().splitlines() if x.strip())",
        "json.dumps(values)",
    ),
}


def checked_previews(plan):
    # Series archived before the directory rule used the earlier clock-only key.
    return plan.get("checked_previews", plan.get("clock_previews", {})) if plan else {}


def sequence(persistent, task, steps):
    codes = []
    plan = getattr(task, "file_plan", None)
    terminal = plan["linux"] if plan else terminal_tasks.steps(task) if task and task.name in terminal_tasks.NAMES else None
    for i in range(steps):
        head = (
            "import os,time,json\nfrom pathlib import Path\nentered=time.monotonic_ns()\n"
            if not persistent or i == 0
            else "entered=time.monotonic_ns()\n"
        )
        if terminal:
            setup, action = "", terminal[i]
        elif task:
            load, answer = TASKS[task.name]
            setup = (
                load
                if i == 0
                else ("" if persistent else "values=json.loads(Path('state.json').read_text())")
            )
            action = (
                f"Path({task.output!r}).write_text({answer})"
                if i + 1 == steps
                else "pass"
                if persistent
                else "Path('state.json').write_text(json.dumps(values))"
            )
        else:
            setup = (
                "values=json.loads(Path('initial.json').read_text())"
                if i == 0
                else ""
                if persistent
                else "values=json.loads(Path('state.json').read_text())"
            )
            action = f"values=[(v+{i + 1})%65521 for v in values]\n"
            if not persistent and i + 1 < steps:
                action += "Path('state.json').write_text(json.dumps(values))\n"
            action += "Path('answer').write_text(str(sum(values)))"
        code = (
            head
            + setup
            + "\nready=time.monotonic_ns()\n"
            + action
            + "\nended=time.monotonic_ns()\n"
            + "with open('steps.jsonl','a') as log: print(json.dumps(dict("
            + ("shell_previews=round_previews," if isinstance(checked_previews(plan).get(str(i)), list) else "")
            + ("shell_preview=shell_preview," if str(i) in checked_previews(plan) else "")
            + f"step={i + 1},pid=os.getpid(),policy=os.sched_getscheduler(0),started=int(os.getenv('M7_TOOL_START_NS',0)),"
            "entered=entered,ready=ready,ended=ended)),file=log)"
        )
        codes.append(code)
    return codes


def guest_progress(trial, phase):
    if path := os.environ.get("M7_GUEST_PROGRESS"):
        with open(path, "a") as log:
            print(json.dumps(dict(trial=os.environ.get("M7_GUEST_SERIES", "") + trial, phase=phase)), file=log)


def trial(cli, mode, task, steps, out, timeout, clock, scheduler, repeat, slot=None, gate=None, ready_clients=None,
          model_proxy=None, lane=0, host_port=None, finished=None):
    persistent = mode == "resident"
    out.mkdir(parents=True)
    stats = out / "deployment/interpreter.jsonl"
    usage = out / "usage.json"
    with tempfile.TemporaryDirectory(prefix="m7-ext-") as tmp, contextlib.ExitStack() as stack:
        tmp = Path(tmp)
        sockets, work = tmp / "relay", tmp / "work"
        sockets.mkdir()
        if slot:
            slot.clear()
            work = slot.work
        else:
            work.mkdir()
        bundle = getattr(task, "bundle_layout", None)
        if bundle:
            data = slot.data if slot else tmp / "data"
            roots = terminal_tasks.materialize_bundle(task, work, data)
        elif task:
            task.materialize(work)
        else:
            values = list(range(48000))
            (work / "initial.json").write_text(json.dumps(values))
        template = (task.output, task.template[0]) if task and getattr(task, "template", None) else None
        plan = getattr(task, "file_plan", None)
        if plan:
            steps = len(plan["linux"])
            if slot and plan.get("recorded_sessions"):
                stack.callback(slot.save_recorded_sessions, out)
            elif persistent and plan.get("recorded_sessions"):
                (out / "recorded-sessions").mkdir()
        if host_port:
            fixture = None
            model = contextlib.nullcontext((host_port, f"http://10.0.2.2:{host_port}/task-{lane}/v1"))
            if persistent:
                stats.parent.mkdir()
                stats.touch(mode=0o600)
        else:
            fixture = Replay(sequence(persistent, task, steps), persistent, work, ready_clients, template, plan, lane=lane)
            model = connection(fixture, sockets, model_proxy, lane)
        with model as (port, endpoint):
            if cli == "dsh":
                from campaigns.t0387.adapter import command as dsh_command
                mounts, client, env = dsh_command(endpoint)
                env["DSH_HOME"] = "/home/bench/.dsh"
                if plan.get("recorded_sessions"):
                    receipts = out.resolve() / "recorded-sessions"
                    receipts.mkdir()
                    env["Q593_OBSERVATIONS"] = "/tmp/agent-os-recorded-sessions"
                    mounts += ["--bind", str(receipts), env["Q593_OBSERVATIONS"]]
                limits = [*plan.get("job_lifetime_ms", {}).values(), *plan.get("terminal_job_lifetime_ms", {}).values()]
                if limits:
                    env["Q1_DSH_BASH_MAX_MS"] = str(max(limits))
            else:
                mounts, client, env = command(cli, "m7-fixture", endpoint)
            # The mounted CLI package is shared read-only. Both configurations and the
            # only reachable network endpoint belong to this one trial.
            args = [
                "bwrap",
                "--die-with-parent",
                "--unshare-all",
                *(["--share-net"] if host_port else []),
                "--new-session",
                "--clearenv",
                "--ro-bind",
                "/usr",
                "/usr",
                "--symlink",
                "usr/bin",
                "/bin",
                "--symlink",
                "usr/lib",
                "/lib",
                "--symlink",
                "usr/lib64",
                "/lib64",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--dir",
                "/home/bench/codex",
                "--dir",
                "/home/bench/claude",
                "--setenv",
                "HOME",
                "/home/bench",
                "--setenv",
                "CODEX_HOME",
                "/home/bench/codex",
                "--setenv",
                "CLAUDE_CONFIG_DIR",
                "/home/bench/claude",
                "--setenv",
                "PATH",
                "/cli:/usr/bin:/bin",
                "--setenv",
                "LANG",
                "C.UTF-8",
                "--setenv",
                "USER",
                "bench",
                *(["--ro-bind", "/m7/mirror", "/opt/tbmirror"] if Path("/m7/mirror").is_dir() else []),
                *terminal_tasks.volume_mounts(getattr(task, "tool_volume_sha256", None)),
                *(terminal_tasks.workspace_mounts(roots) if bundle else []),
                "--bind",
                str(work),
                "/work",
                "--chdir",
                "/work",
                "--ro-bind",
                str(sockets),
                "/relay",
                "--bind",
                str(out.resolve()),
                "/measure",
                "--ro-bind",
                str(HERE),
                "/ext",
                "--ro-bind",
                str(clock),
                "/step-clock",
                "--ro-bind",
                str(TESTS / "baselines/q1_relay.py"),
                "/runner/relay.py",
                "--ro-bind",
                str(TESTS / "q1/account.py"),
                "/runner/account.py",
                *mounts,
            ]
            if cli == "claude" and persistent:
                # The first model request needs the registered interpreter even
                # when a loaded guest takes over 30 seconds to start its MCP server.
                env["MCP_TIMEOUT"] = str(timeout * 1000)
            if cli == "claude" and plan:
                lifetimes = [*plan.get("job_lifetime_ms", {}).values(), *plan.get("terminal_job_lifetime_ms", {}).values()]
                if lifetimes:
                    env["BASH_MAX_TIMEOUT_MS"] = str(max(lifetimes))
            for k, v in env.items():
                args.extend(["--setenv", k, v])
            environment = None
            isolated_shells = False
            if os.environ.get("M7_TASK_VIEWS"):
                from task_environment import apply_profile
                if not bundle or not host_port:
                    raise ValueError("original task permissions require a fixed-provider guest bundle")
                # Preloaded slots provide their own unprivileged shell launcher.
                isolated_shells = bool(plan and plan.get("isolated_terminal_exec") and not slot)
                environment = apply_profile(args, client, cli, Path(os.environ["M7_TASK_VIEWS"]), lane,
                                            isolated_shells=isolated_shells)
            if cli == "codex":
                if plan and plan.get("codex_sync_shell") and not persistent:
                    client[-1:-1] = ["-c", "features.unified_exec=false"]
                if bundle:
                    for root in roots:
                        if root != "/app":
                            client[-1:-1] = ["--add-dir", root]
                client[-1:-1] = ["-c", "features.incremental_tools=false", "-c", "features.tool_search=false"]
            if environment is not None:
                environment["argv"] = list(client)
                if "MCP_TIMEOUT" in env:
                    environment["mcp_startup_timeout_ms"] = int(env["MCP_TIMEOUT"])
            if persistent:
                n = 2 if client[0].endswith("/node") else 1
                actual = tmp / "actual-cli"
                actual.write_text("#!/bin/sh\nexec " + shlex.join(client[:n]) + ' "$@"\n')
                actual.chmod(0o755)
                args += [
                    "--ro-bind",
                    str(actual),
                    "/actual-cli",
                    "--setenv",
                    "M7_EXEC_" + cli.upper(),
                    "/actual-cli",
                    "--setenv",
                    "M7_INTERPRETER_STATS",
                    "/measure/deployment/interpreter.jsonl",
                ]
                # The CLI namespace clears its inherited PATH. Use the deployment's
                # fixed executable entry, as for a service configured with an absolute CLI.
                client = ["/ext/bin/" + cli, *client[n:]]
            if slot:
                endpoint = tmp / "mcp.sock"
                listener = stack.enter_context(socket.socket(socket.AF_UNIX))
                listener.bind(str(endpoint))
                listener.listen(1)
                args += ["--ro-bind", str(endpoint), "/session.sock", "--setenv", "M7_SESSION_SOCKET", "/session.sock"]
            if isolated_shells:
                client = ["/usr/bin/python3", "-IB", "/ext/recorded_lane.py", "lane", *client]
            if environment is not None:
                environment["launch_argv"] = list(client)
                (out / "task-environment.json").write_text(json.dumps(environment))
            if host_port:
                args += client
            else:
                args += [
                    "python3",
                    "-B",
                    "/ext/cohort_relay.py" if gate else "/runner/relay.py",
                    str(port),
                    "python3",
                    "-B",
                    "/ext/cohort_account.py" if gate else "/runner/account.py",
                    "/measure/usage.json",
                    *client,
                ]
                args = [
                    sys.executable,
                    str(HERE / "launch.py"),
                    "run",
                    "--out",
                    str(out / "deployment"),
                    "--scheduler",
                    scheduler,
                    "--interpreter",
                    "on" if persistent else "off",
                    *(["--worker-log", str(slot.stats)] if slot else []),
                    "--",
                    *args,
                ]
            if gate:
                gate.wait()
            else:
                guest_progress(out.name, "start")
            start = time.monotonic_ns()
            try:
                with slot.lease(listener, scheduler) if slot else contextlib.nullcontext({}) as worker_usage:
                    prompt = task.prompt("", "files") if task else f"Run the {steps}-step data pipeline."
                    if host_port:
                        # sched_setscheduler(0) affects this worker thread. Only its
                        # bwrap child inherits the requested policy.
                        previous = os.sched_getscheduler(0)
                        try:
                            os.sched_setscheduler(0, 7 if scheduler == "on" else 0, os.sched_param(0))
                            if cli == "dsh":
                                args.append(prompt)
                            child = subprocess.Popen(args, stdin=subprocess.DEVNULL if cli == "dsh" else subprocess.PIPE,
                                                     stdout=subprocess.PIPE,
                                                     stderr=subprocess.PIPE, text=True)
                        finally:
                            os.sched_setscheduler(0, previous, os.sched_param(0))
                        # The host watches completed model turns and guest boundaries across the batch.
                        stdout, stderr = child.communicate(None if cli == "dsh" else prompt)
                        stopped = time.monotonic_ns()
                        proc = subprocess.CompletedProcess(args, child.returncode, stdout, stderr)
                        finished.wait()
                    else:
                        proc = subprocess.run(args, input=prompt, text=True, capture_output=True, timeout=timeout)
            except subprocess.TimeoutExpired as exc:
                raise TimeoutError(f"{cli} exceeded {timeout}s") from exc
            finally:
                if not gate:
                    guest_progress(out.name, "end")
            elapsed = (stopped if host_port else time.monotonic_ns()) - start
        if cli == "dsh" and host_port:
            from dsh_receipts import guest_evidence
            evidence = guest_evidence(proc.stdout, work / "steps.jsonl", steps, proc.returncode)
            (out / "dsh-execution.json").write_text(json.dumps(evidence) + "\n")
        if proc.returncode or (fixture and fixture.errors) or final_text(cli, proc.stdout).strip() != "complete":
            raise RuntimeError(
                f"{cli} {mode} rc={proc.returncode} {fixture.errors[:2] if fixture else []} "
                f"{proc.stderr[-600:]} {proc.stdout[-500:]}"
            )
        step_file = work / "steps.jsonl"
        observations = [json.loads(s) for s in step_file.read_bytes().splitlines()] if step_file.exists() else []
        observed = [r["step"] for r in observations]
        if task:
            if plan:
                try:
                    marker = (work / ".declared-output").read_text()
                except FileNotFoundError as exc:
                    raise ValueError(f"missing .declared-output after CLI completion, "
                                     f"recorded tool steps {observed} of {steps}") from exc
                if bundle and task.file_set:
                    declared = json.loads(marker)
                    if declared != task.delivery_paths:
                        raise ValueError("the declared deliveries differ from the registered file set")
                elif marker != task.output:
                    raise ValueError("the declared delivery does not match the requested task file")
            upstream = bool(bundle) or task.name in terminal_tasks.NAMES
            if bundle and task.workspace_metadata:
                from q1.workspace_archive import capture
                payload = capture(roots, set(task.delivery_paths))
                answer = payload
            elif bundle and task.file_set:
                members = []
                for path in sorted(task.delivery_paths):
                    area, relative = path.lstrip("/").split("/", 1)
                    submitted = roots["/" + area] / relative
                    members.append(dict(base64=base64.b64encode(submitted.read_bytes()).decode(), path=path))
                payload = json.dumps(members, ensure_ascii=False, separators=(",", ":")).encode()
                answer = payload
            else:
                answer = read_output(task, work, binary=bool(bundle))
                payload = (work / task.output).read_bytes() if answer is not None else None
            ok, detail = (None, "host original check pending") if upstream else check(task, answer)
            original = dict(first_passed=ok, first_detail=detail, file=task.output,
                            sha256=hashlib.sha256(payload).hexdigest() if payload is not None else None,
                            base64=base64.b64encode(payload).decode() if payload is not None else None)
            (out / "original-check.json").write_text(json.dumps(original))
        else:
            expect = sum((v + steps * (steps + 1) // 2) % 65521 for v in values)
            ok, detail = int((work / "answer").read_text()) == expect, "sum of all transformed rows"
        if observed != list(range(1, steps + 1)):
            raise ValueError(f"tool step records differ from the registered sequence: expected 1..{steps}, observed {observed}")
        previews = {}
        if checked_previews(plan):
            previews["shell_previews"] = [
                dict(round=i, **receipt) for i in map(int, checked_previews(plan))
                for receipt in observations[i].get("shell_previews", [observations[i]["shell_preview"]])
            ]
        if host_port and template and (not (work / task.output).is_file() or (work / task.output).read_bytes() != template[1].encode()):
            raise ValueError("template tool produced a different submission")
        if fixture and len(fixture.sent) != steps + 1:
            raise ValueError(f"observed {len(fixture.sent)} logical replies, expected {steps + 1}")
        if ok is None and original["base64"] is None and not gate:
            raise ValueError("no deliverable for the host original checker")
        if ok is False and not gate:
            raise ValueError(f"workload check failed: {detail}")
        if host_port:
            expected_policy = 7 if scheduler == "on" else 0
            if any(row["policy"] != expected_policy for row in observations):
                raise ValueError("a measured tool ran under the wrong scheduler policy")
            entries = slot.stats.read_text().splitlines() if slot else []
            if persistent and len(entries) != steps + bool(template):
                raise ValueError("wrong number of persistent interpreter steps")
            return dict(passed=ok, original_check=original, started_ns=start, finished_ns=stopped,
                        **previews,
                        cli_spawn_ns=start, cli_exit_ns=stopped, wall_ns=elapsed, policy=expected_policy,
                        checked_steps=len(observations), tool_pids=[r["pid"] for r in observations],
                        interpreter_steps=len(entries), completed=True)
        dispatched = [json.loads(line)["started_ns"] for line in stats.read_text().splitlines()]
        if persistent and template:
            dispatched = dispatched[1:]
        for i, row in enumerate(observations):
            start_ns = dispatched[i] if persistent else row["started"]
            row.update(
                started=start_ns, startup_ns=row["entered"] - start_ns, prepare_ns=row["ready"] - start_ns
            )
            row.update(
                issue_to_ready_ns=row["ready"] - fixture.sent[i],
                restore_ns=row["ready"] - row["entered"],
                round_trip_ns=fixture.sent[i + 1] - fixture.sent[i],
            )
        if any(row["policy"] != (7 if scheduler == "on" else 0) for row in observations):
            raise ValueError("tool ran under the wrong scheduler policy")
        report = dict(
            cli=cli,
            interpreter=mode,
            task=task.name if task else "pipeline",
            passed=ok,
            scheduler=observations[0]["policy"],
            interpreter_steps=(steps + bool(template)) if persistent else 0,
            fixed_tools=fixture.tools,
            repeat=repeat,
            boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
            vcpus=len(os.sched_getaffinity(0)),
            wall_ns=elapsed,
            started_ns=start,
            finished_ns=start+elapsed,
            worker=worker_usage,
            pending_tool_polls=fixture.polls,
            usage=json.loads(usage.read_text()),
            calls=fixture.tools,
            steps=observations,
            prepare_ns=distribution([x["prepare_ns"] for x in observations]),
            issue_to_ready_ns=distribution([x["issue_to_ready_ns"] for x in observations]),
            round_trip_ns=distribution([x["round_trip_ns"] for x in observations]),
        )
        if task:
            report["original_check"] = original
        if plan:
            if (fixture.turns != len(plan["rounds"]) + len(fixture.shell_controls)
                    or len(fixture.replies) != len(plan["rounds"]) or fixture.pending_shell is not None):
                raise ValueError("Linux CLI received a different number of logical replies")
            report["file_rounds"] = fixture.replies
            report["shell_controls"] = fixture.shell_controls
            report["shell_terminals"] = fixture.shell_terminals
            report.update(previews)
        if gate:
            spans = [json.loads(line) for line in (out/"model-waits.jsonl").read_text().splitlines()]
            if len(spans) < fixture.turns or not fixture.rendezvous:
                raise ValueError("missing CLI-side model intervals or cohort rendezvous")
            arrived, released = fixture.rendezvous
            report.update(model_calls=fixture.turns, model_wait_ns=waiting_time(spans, start, start+elapsed, fixture.rendezvous),
                          rendezvous_ns=released-arrived, model_requests=len(spans),
                          first_model_request_ns=arrived, cohort_release_ns=released)
        (out / "trial.json").write_text(json.dumps(report, indent=2) + "\n")
        print(cli, mode, report["task"], f"{elapsed / 1e9:.3f}s", flush=True)
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--cli", nargs="+", choices=["codex", "claude"], default=["codex", "claude"])
    parser.add_argument(
        "--interpreter", nargs="+", choices=["default", "resident"], default=["default", "resident"]
    )
    parser.add_argument("--task", nargs="+", choices=["pipeline", *TASKS], default=["pipeline"])
    parser.add_argument("--steps", type=int, default=20)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--timeout", type=int, default=100)
    parser.add_argument("--scheduler", choices=["on", "off", "both"], default="off")
    parser.add_argument("--interpreter-start", choices=("warm", "lazy"), default="warm")
    parser.add_argument("--clock", type=Path, help="prebuilt step-clock for a minimal Linux guest")
    args = parser.parse_args()
    if args.repeat < 1:
        parser.error("repeat must be positive")
    if not args.clock:
        args.out.mkdir(parents=True, exist_ok=True)
        args.clock = args.out.resolve() / "step-clock"
        subprocess.run(
            ["cc", "-O2", "-Wall", "-Werror", str(HERE / "step-clock.c"), "-o", args.clock], check=True
        )
    catalog, _ = instances(17)
    paired = args.scheduler == "both"
    policies = ("off", "on") if paired else (args.scheduler,)
    configs = list(itertools.product(policies, args.interpreter))
    out = args.out.resolve()
    if paired:
        out.mkdir(parents=True, exist_ok=True)
        with (out / "pairs.json").open("x") as manifest:
            json.dump(dict(repeats=args.repeat, task_steps={n: args.steps if n=="pipeline" else 2 for n in args.task},
                           interpreter_start=args.interpreter_start, vcpus=len(os.sched_getaffinity(0)), seed=17,
                           boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip()), manifest)
    # Rotate a balanced four-treatment order for every CLI, task and repeat.
    offsets = (0, 1, 3, 2) if paired and len(configs) == 4 else range(len(configs))
    with contextlib.ExitStack() as stack:
        slot = None
        if "resident" in args.interpreter and args.interpreter_start == "warm":
            slot = stack.enter_context(contextlib.closing(WarmSlot()))
            out.mkdir(parents=True, exist_ok=True)
            (out/"service.json").write_text(json.dumps(idle_services([slot]))+"\n")
        for repeat in range(args.repeat):
            for group, (cli, name) in enumerate(itertools.product(args.cli, args.task)):
                first = (repeat + group) % len(configs) if paired else 0
                for offset in offsets:
                    policy, mode = configs[(first + offset) % len(configs)]
                    label = f"{cli}-{policy}-{mode}" if paired else f"{cli}-{mode}"
                    trial(cli, mode, catalog.get(name), args.steps if name == "pipeline" else 2,
                          out / f"{label}-{name}-{repeat}", args.timeout, args.clock.resolve(), policy, repeat,
                          slot if mode=="resident" else None)


if __name__ == "__main__":
    main()
