"""Run one original Terminal-Bench check per side/task before spending on repetitions."""
import argparse
from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

from baselines.q1_logged import run_logged
from benchmarks.core import ROOT
from q1.grading import saved_or_missing, summary
from q1.metrics import csv_rows, forward_calls, metrics, read
from q1.terminalbench import CACHE, COMMIT, QUALITY_SUITE, TASK_SETS, catalog, fetch, first_by_family, select_tasks
from q1_trace import write
from terminal_bench import run_guest
from benchmarks.artifacts import digest_file
from benchmarks.host_state import lock_dir

SIDES = ("guest", "codex", "claude")
SOURCES = dict(guest="D34 calls.jsonl", codex="Codex thread token_count", claude="Claude Code stream-json")
VALUES = ("wall_ns", "model_wait_ns", "system_ns", "calls", "input_tokens", "output_tokens")


def prerequisites(side, config, forward_log, kernel):
    if side == "guest":
        if not config or not forward_log or not all(p.is_file() and os.access(p, os.R_OK) for p in (config, forward_log)):
            return "guest needs readable --config and dedicated --forward-log"
        if config.samefile(forward_log):
            return "guest config and forward log must be separate files"
        if kernel and not kernel.is_file():
            return "selected guest kernel unavailable"
        if not shutil.which("qemu-system-x86_64"):
            return "qemu-system-x86_64 unavailable"
        return ""
    if not shutil.which(side):
        return side + " CLI unavailable"
    cmd = ["codex", "login", "status"] if side == "codex" else ["claude", "auth", "status", "--json"]
    try:
        result = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=12)
        if result.returncode:
            return side + " login unavailable"
        if side == "claude" and json.loads(result.stdout).get("loggedIn") is not True:
            return "claude is not logged in"
    except (OSError, subprocess.TimeoutExpired, ValueError, AttributeError):
        return side + " login could not be verified"
    return ""


def measure(side, task, index, config, forward_log, kernel, timeout, guest_env, answer_dir=None, fixed=False,
            codex_forward_log=None):
    source = SOURCES[side]
    extra = {}
    meter = {"guest": forward_log, "codex": codex_forward_log}.get(side)
    if meter is not None:
        before = meter.stat()
        skew = time.time_ns() - time.monotonic_ns()
    with tempfile.TemporaryDirectory(prefix="quality-trial-") as tmp:
        scratch = Path(tmp)
        if side == "guest":
            env = {**guest_env, "Q1_TOOL_AUDIT": "1"}
            if answer_dir is not None:
                answer_dir.mkdir(parents=True, exist_ok=True)
                env["Q1_TOOL_AUDIT_FILE"] = str((answer_dir / "tool-events.jsonl").resolve())
            row, = run_guest([task], scratch, config.resolve(), timeout, env=env, kernel=kernel,
                             answer_dir=answer_dir, fixed=fixed)
            if row.get("mechanisms") is not None:
                extra["mechanisms"] = row["mechanisms"]
            calls = None
            row["completed"] = bool(row.get("message") and row.get("elapsed_ns") is not None and not row.get("gateway_error"))
        else:
            row = run_logged(side, task, index, 0, scratch, timeout, answer_dir=answer_dir)
            if meter is None and not row["completed"] and any(code in row["reason"].lower()
                    for code in ("authentication", "not logged in", "unauthorized")):
                return dict(status="PENDING", reason=side + " login unavailable during trial")
            calls = row["calls"]
    first, last = row.get("start_ns"), row.get("end_ns")
    if meter is not None:
        after = meter.stat()
        if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino):
            raise ValueError("dedicated forward log rotated")
        calls = forward_calls(meter, before.st_size, skew)
        final = meter.stat()
        if (final.st_dev, final.st_ino, final.st_size) != (after.st_dev, after.st_ino, after.st_size):
            raise ValueError("dedicated forward log changed during collection")
        extra.update(log_start=before.st_size, log_end=after.st_size, log_calls=len(calls))
        if first is not None and last is not None:
            extra.update(start_ns=first, end_ns=last, utc_offset_ns=skew)
            calls = [c for c in calls if first <= c["start_ns"] < last]
            extra["outside_calls"] = extra["log_calls"] - len(calls)
        source = "D34 calls.jsonl"
    if calls:
        counts = Counter()
        for call in calls:
            status = call.get("status")
            counts[str(status) if type(status) is int and 100 <= status <= 599 else "unknown"] += 1
        extra["http_status_counts"] = dict(counts)
    else:
        extra["http_status_counts"] = None
    observed = metrics([row], calls or None, first, last, coverage=bool(calls), quality=True, requested=1)
    timing = "D34 request intervals" if meter is not None else "native request intervals"
    if side == "claude":
        duration = row.get("api_duration_ms")
        if duration is not None and observed["wall_ns"] and 0 <= duration*1e6 <= observed["wall_ns"]:
            observed["model_wait_ns"] = round(duration*1e6)
            observed["system_ns"] = observed["wall_ns"] - observed["model_wait_ns"]
            timing = "Claude result.duration_api_ms"
        elif observed["model_wait_ns"] is not None:
            timing = "Claude message_start to message_stop"
    absent = []
    for key in ("input_tokens", "output_tokens"):
        if observed[key] is None and type(row.get("aggregate_usage", {}).get(key)) is int:
            observed[key] = row["aggregate_usage"][key]
            extra[key + "_source"] = side + " turn usage"
    if observed["model_wait_ns"] is None:
        absent.append("native request starts unavailable" if side == "codex" and calls else "call timing unavailable")
    if any(observed[k] is None for k in ("calls", "input_tokens", "output_tokens")):
        absent.append("incomplete provider call count or usage")
    passed = row["completed"] and row["passed"] is True
    reason = "" if passed else ("upstream task checker rejected the deliverable" if row["completed"] else "no complete final reply")
    for key in ("after_recheck","unstable_check","unstable_check_count","reference_equal","attribution","answer_sha256","check_record"):
        if key in row:
            extra[key] = row[key]
    status = "PASS" if passed else "FAIL"
    if fixed and row.get("reference_equal") is False:
        status,reason = "FAIL","fixed-provider output differs from the checked reference"
    return dict(status=status, first_passed=row["passed"] is True, reason=reason, source=source, timing_source=timing,
                missing="; ".join(absent), **{k:observed[k] for k in VALUES}, **extra)


def cells(sides, tasks, count, trials, unavailable, stopped):
    table = []
    for side in sides:
        for task in tasks:
            attempts = [r for r in trials if r["side"] == side and r["task"] == task and r["status"] != "PENDING"]
            failed = next((r for r in attempts if r["status"] == "FAIL"), None)
            passed = sum(r.get("first_passed",r["status"]=="PASS") for r in attempts)
            status = "FAIL" if failed else "PASS" if passed == count else "PENDING"
            reason = failed["reason"] if failed else "" if status == "PASS" else unavailable.get(side) or stopped or "awaiting scheduled trial"
            row = dict(side=side, task=task, status=status, reason=reason, requested=count, attempted=len(attempts),
                       passed=passed, pass_rate=passed/len(attempts) if attempts else None,
                       source=SOURCES[side], **summary(attempts))
            for key in VALUES:
                row[key] = sum(r[key] for r in attempts) if attempts and all(r.get(key) is not None for r in attempts) else None
            for key in ("log_calls", "outside_calls"):
                row[key] = (sum(r[key] for r in attempts) if attempts
                            and all(key in r for r in attempts) else None)
            status_counts = Counter()
            if attempts and all(isinstance(r.get("http_status_counts"), dict) for r in attempts):
                for attempt in attempts:
                    status_counts.update(attempt["http_status_counts"])
            row["http_status_counts"] = dict(status_counts) if status_counts else None
            if attempts:
                row["source"] = " / ".join(dict.fromkeys(r.get("source", SOURCES[side]) for r in attempts))
            row["missing"] = " / ".join(dict.fromkeys(r["missing"] for r in attempts if r.get("missing")))
            table.append(row)
    return table


def run_rounds(sides, tasks, count, unavailable, submit, save, first_tasks=None, previous=(), before=None):
    trials = list(previous)
    done = {(r["side"],r["task"],r["ordinal"]) for r in trials}
    stopped = next((r["reason"] for r in trials if r["status"]=="FAIL"),"")
    unavailable.update({r["side"]:r["reason"] for r in trials if r["status"]=="PENDING"})
    def persist():
        table = cells(sides, tasks, count, trials, unavailable, stopped)
        save(trials, table)
        return table
    table = persist()
    if stopped:
        return table
    first = tasks if first_tasks is None else first_tasks
    stages = [(1,first),(1,[t for t in tasks if t not in first])]
    stages.extend((ordinal,tasks) for ordinal in range(2,count+1))
    for ordinal, batch in stages:
        for side in sides:
            for task in batch:
                if side in unavailable:
                    break
                if (side,task,ordinal) in done:
                    continue
                if before:
                    before(trials,table,dict(side=side,task=task,ordinal=ordinal))
                start = time.monotonic()
                try:
                    result = submit(side, task, ordinal)
                except (OSError, subprocess.SubprocessError, RuntimeError, ValueError, KeyError, TypeError) as exc:
                    # Guest and provider exceptions may include a response. Persist only the exception class.
                    result = dict(status="FAIL", reason=f"{side} trial failed ({type(exc).__name__})")
                trials.append(dict(side=side, task=task, ordinal=ordinal, driver_seconds=time.monotonic()-start, **result))
                if result["status"] == "PENDING":
                    unavailable[side] = result["reason"]
                if result["status"] == "FAIL":
                    stopped = f"stopped after {side}/{task} failed in round {ordinal}"
                table = persist()
                if stopped:
                    return table
    return table


def positive(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def first_trials(path, identity):
    source = read(path,{})
    first = identity["first_tasks"]
    same = ("kernel_sha256","upstream_commit","task_set","first_tasks","mode")
    trials = [r for r in source.get("trials",[]) if r["side"] in identity["sides"]]
    keys = {(r["side"],r["task"],r["ordinal"]) for r in trials}
    expected = {(side,t,1) for side in identity["sides"] for t in first}
    if (not identity["kernel_sha256"] or source.get("schema")!=3 or not source.get("finished")
            or source.get("tasks")!=first or not source.get("first_round") or source.get("requested")!=1
            or any(source.get(k)!=identity[k] for k in same) or identity["mode"]!="native-accounts"
            or not set(identity["sides"]).issubset(source.get("sides",[]))
            or any(r["status"]=="FAIL" for r in source.get("trials",[]))
            or keys!=expected or len(trials)!=len(keys) or any(r["status"]!="PASS" or not r["first_passed"] for r in trials)):
        raise ValueError("追加需要同一内核、题集和参测侧全部通过的正式首轮收据")
    return trials


def main(argv):
    p = argparse.ArgumentParser(prog="python3 tests/bench.py q1 quality", description=__doc__)
    p.add_argument("--config", type=Path)
    p.add_argument("--forward-log", type=Path)
    p.add_argument("--codex-forward-log", type=Path,
                   help="dedicated D34 calls.jsonl of the provider serving the Codex CLI")
    p.add_argument("--kernel", type=Path, default=os.environ.get("AGENT_OS_KERNEL"))
    p.add_argument("--cache", type=Path, default=CACHE)
    p.add_argument("--out", type=Path, default=ROOT/"tests/results")
    p.add_argument("--timeout", type=positive)
    p.add_argument("--side", choices=SIDES, action="append")
    p.add_argument("--task-set",choices=TASK_SETS,default="quality")
    p.add_argument("--task",choices=QUALITY_SUITE,action="append")
    p.add_argument("--repeat", type=positive, help="total attempts per eligible cell including the first")
    p.add_argument("--continue-from", type=Path, metavar="FIRST_QUALITY_JSON", help="reuse a passed first round for explicit additional trials")
    p.add_argument("--checkpoint-dir", type=Path, help="resume the same first round without repeating a submitted task")
    p.add_argument("--first-round", "--first-round-only", action="store_true", help="stop after the initial round")
    p.add_argument("--smoke", action="store_true", help="one guest task with a local fake Responses upstream")
    a = p.parse_args(argv)
    if a.continue_from and (a.first_round or a.smoke or a.repeat is None):
        p.error("--continue-from requires an explicit --repeat for native quality")
    a.first_round = a.first_round or a.repeat is None
    if a.checkpoint_dir and (not a.first_round or a.smoke):
        p.error("--checkpoint-dir is for the native first round")
    if a.smoke and (a.config or a.forward_log or a.codex_forward_log or a.side and a.side != ["guest"] or a.task and len(a.task) != 1):
        p.error("--smoke uses its own guest configuration, log and a single task")
    sides = list(dict.fromkeys(a.side or (["guest"] if a.smoke else SIDES)))
    if a.codex_forward_log and ("codex" not in sides or not a.codex_forward_log.is_file()):
        p.error("--codex-forward-log needs a dedicated log file and the codex side")
    try:
        tasks = select_tasks(a.task_set,a.task or (["log-summary"] if a.smoke else None))
    except ValueError as exc:
        p.error(str(exc))
    first = first_by_family(tasks)
    if a.first_round:
        tasks = first
    count = 1 if a.smoke or a.first_round else a.repeat
    a.out.mkdir(parents=True, exist_ok=True)
    directory = a.checkpoint_dir.resolve() if a.checkpoint_dir else Path(tempfile.mkdtemp(dir=a.out.resolve(), prefix="quality-"))
    directory.mkdir(parents=True,exist_ok=True)
    command = shlex.join(["python3", "tests/bench.py", "q1", "quality", *argv])
    mode = "local-responses-smoke" if a.smoke else "native-accounts"
    kernel = a.kernel or ROOT/"target/x86_64-unknown-none/release/agent-kernel"
    identity = dict(schema=3,mode=mode,upstream_commit=COMMIT,kernel_sha256=digest_file(kernel) if kernel.is_file() else None,
                    requested=count,sides=sides,tasks=tasks,task_set=a.task_set,first_tasks=first,first_round=a.first_round)
    receipt = directory/"quality.json"
    def save(trials, table, active=None):
        write(receipt,dict(identity,command=command,trials=trials,cells=table,in_flight=active,finished=False,
                           first_receipt=str(a.continue_from.resolve()) if a.continue_from else None))
        csv_rows(directory/"quality.csv.tmp", [{k:("PENDING" if v is None else json.dumps(v, sort_keys=True)
                                                    if isinstance(v, dict) else v) for k,v in r.items()} for r in table])
        (directory/"quality.csv.tmp").replace(directory/"quality.csv")
    with ExitStack() as stack:
        if a.checkpoint_dir:
            stack.enter_context(lock_dir(directory))
        saved = read(receipt,{})
        if saved and any(saved.get(k)!=v for k,v in identity.items()):
            p.error("续跑的内核、题集或模式与首轮收据不一致")
        previous = list(saved.get("trials",[]))
        if active := saved.get("in_flight"):
            previous.append(dict(active,status="PENDING",reason="上次运行在此题提交期间中断，调用数待核对"))
        if a.continue_from:
            try:
                previous = first_trials(a.continue_from, identity)
            except (ValueError,OSError,KeyError) as exc:
                p.error(str(exc))
        config, log = a.config, a.forward_log
        if a.smoke:
            from q1.quality_smoke import forward_fixture, audit
            config, log = stack.enter_context(forward_fixture(directory/"forward"))
        unavailable = {s:reason for s in sides if (reason := prerequisites(s, config, log, a.kernel))}
        guest_env = {}
        if "guest" in sides and "guest" not in unavailable and not os.environ.get("AGENT_OS_LINUX_TOOLS"):
            sys.path.insert(0, str(ROOT/"tests/host/linux"))
            from with_toolbox import tool_environment
            try:
                scratch = Path(stack.enter_context(tempfile.TemporaryDirectory()))
                env = stack.enter_context(tool_environment(scratch))
                guest_env = {k:v for k,v in env.items() if v != os.environ.get(k)}
            except (OSError, ValueError, subprocess.SubprocessError, RuntimeError):
                unavailable["guest"] = "Linux toolbox unavailable"
        task_map = {}
        if a.smoke:
            guest_env["Q1_SMOKE_DRAIN_MS"] = "500"
        if any(s not in unavailable for s in sides):
            try:
                if not (a.cache/"index.json").is_file():
                    fetch(a.cache)
                task_map = catalog(a.cache,"scale" if set(tasks)<=TASK_SETS["scale"].keys() else "quality")
            except (OSError, ValueError, subprocess.SubprocessError, KeyError):
                unavailable.update({s:"pinned Terminal-Bench inputs or verifier unavailable" for s in sides if s not in unavailable})
        def submit(side, name, ordinal):
            task = task_map[name]
            archive = directory/"answers"/side/name/str(ordinal)
            try:
                return measure(side, task, ordinal, config, log, a.kernel, a.timeout or task.timeout_s,
                               guest_env, archive, a.smoke, a.codex_forward_log)
            except (OSError, subprocess.SubprocessError, RuntimeError, ValueError, KeyError, TypeError) as exc:
                # Measurement may fail after grading. Retain any original checker result.
                grade = saved_or_missing(task,archive/f"{0 if side=='guest' else ordinal:04d}-{name}")
                grade["first_passed"] = grade.pop("passed")
                grade.pop("reason")
                message = f"{side} trial failed ({type(exc).__name__})"
                if grade["answer_sha256"] is None:
                    message += "; no archived answer, cause undetermined"
                return dict(status="FAIL",reason=message, **grade)
        if saved.get("finished"):
            result = saved["cells"]
        else:
            result = run_rounds(sides,tasks,count,unavailable,submit,save,first,previous,save if a.checkpoint_dir else None)
            if a.smoke and all(row["status"]=="PASS" for row in result):
                write(directory/"fixture-audit.json", audit(directory))
            final = read(receipt)
            write(receipt,dict(final,finished=True))
    all_passed = all(row["status"] == "PASS" for row in result)
    print(directory)
    for row in result:
        print(f"{row['side']} {row['task']} {row['status']} {row['passed']}/{row['attempted']} {row['reason']}")
    return 1 if any(row["status"] == "FAIL" for row in result) else 0 if all_passed else 77
