"""Run Q1 task batches or multi-agent trace replays on the same host."""
import argparse
from contextlib import nullcontext
from copy import copy
import hashlib
import itertools
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time

from benchmarks.ablation import MATRIX, switches_match
from benchmarks.core import Pending, ROOT, metadata
from benchmarks.guest import build_probe
from benchmarks.host_state import LIMITS, assess, snapshot
from q1.grading import summary as grading_summary
from q1.linux_modes import MODES, check_target, conditions as linux_conditions, run_batch, target
from q1.trace_timing import guest_timing
from q1.metrics import adjusted_window, trace_clocks, forward_calls, interval_union, metrics, percentile, read, resources, qemu_resources, trace_paths, trial_tables
from q1.terminalbench import CACHE, COMMIT, SUITE, catalog, fetch, scale_batch
from q1.terminal_fixed import fixed_batch
from q1.trace import convert, scale
from q1.dependencies import cap_tool_durations, compress_arrivals, observe
from q1.wake_timing import wake_summary
from q1.trace_run import guest_trace, publication_call
from q1.trace_timeout import trace_timeout
from q1.vm_account import sample
from q1_portal import portal_args, portal_trial
from q1_trace import write
from terminal_bench import run_guest
from q1.model_limit import account_limit, fixed_model_policy, trace_limit
from q1.proxy import guest_switches


def arguments(argv):
    p = argparse.ArgumentParser(description=__doc__,prog="tests/bench.py q1")
    p.add_argument("load",choices=["tasks","trace","all"])
    p.add_argument("--size",help="comma-separated concurrent tasks or agent counts")
    p.add_argument("--side",action="append",choices=["guest","codex","claude","dsh","asyncio","portal","interpreter","linux-ext"])
    p.add_argument("--linux-mode",choices=MODES,action="append",help="select conditions for --side linux-ext (default: all four)")
    p.add_argument("--linux-target",type=target,help="local, boot:<target Linux boot ID>, or vm for a forwarded Portal")
    p.add_argument("--vm-interpreter-account",help="VM mock account using tools/linux-ext/client.py")
    p.add_argument("--vm-deployment",type=Path,help="historical standalone Portal driver only (excluded from q1 all by D39)")
    p.add_argument("--task-set",choices=("scale",),help="fixed workload of the original four tasks")
    p.add_argument("--task",choices=list(SUITE),action="append")
    p.add_argument("--cache",type=Path,default=CACHE)
    p.add_argument("--config",type=Path,help="guest configuration from the real model forwarder")
    p.add_argument("--forward-log",type=Path,help="calls.jsonl of a dedicated forwarder for this run")
    p.add_argument("--fixture",action="store_true",help="exercise the gateway with a fixed answer")
    p.add_argument("--fixed-provider",action="store_true",help="use terminal-fixed tool calls and original task checks")
    p.add_argument("--collect-only", action="store_true", help="archive fixed gateway files and postpone original grading")
    p.add_argument("--file-interface-v2",action="store_true",help="use the shared named-worker file delivery script (Q354)")
    p.add_argument("--model-delay",choices=("none","uniform","empirical","both"),
                   help="fixed tool calls: immediate, D32, sampled timing, or both comparison groups")
    p.add_argument("--timing-file",type=Path,help="dedicated timing counts for empirical or both")
    p.add_argument("--replay",action="store_true",help="also replay the recorded replies at concurrency one")
    p.add_argument("--replay-size",help="D32 concurrent session counts, for example 16,128")
    p.add_argument("--replay-from",type=Path,help="bank of single-task, protocol-specific D32 tapes (tapes.json)")
    p.add_argument("--task-sizes",help="task concurrency points for q1 all")
    p.add_argument("--trace-sizes",help="agent count points for q1 all")
    p.add_argument("--wake-trace",type=Path,help="D35 G024/G045 input for q1 all")
    p.add_argument("--wake-results",type=Path,help="import completed scenario observations for the same --wake-trace")
    p.add_argument("--reference-trace",type=Path,help="also observe the full published plan for a bounded window")
    p.add_argument("--observation-seconds",type=int,default=180)
    p.add_argument("--smoke",action="store_true",help="fixed-provider task sizes 1,16 and 100 copies' worth of published agents")
    p.add_argument("--portal-pids",type=Path,help="experimental Portal VM worker map for the coordination measurement")
    p.add_argument("--trace-steps",action="store_true")
    p.add_argument("--trace",type=Path,help="preconverted trace")
    p.add_argument("--trace-dir",type=Path,help="shared input-SIZE.json plans built once for every side")
    p.add_argument("--window-min",type=float,default=15,help="busiest published minutes before replication, 0 for the full day")
    p.add_argument("--source",type=Path,help="published D31 checkout")
    p.add_argument("--kernel",type=Path,help="trace replay kernel ELF")
    p.add_argument("--vm-pid",type=int,help="host PID of the experimental QEMU")
    p.add_argument("--ablate",action="store_true")
    p.add_argument("--trace-full-detail",action="store_true",
                   help="collect the full guest trace with the same turn detail and switch checks as a paired trial")
    p.add_argument("--cpu-profile", action="store_true", help="record kernel service calls and time during guest trace replay")
    p.add_argument("--model-io-pair",action="store_true",help="pair full and no-model in a trace run (D46)")
    p.add_argument("--context-pair",action="store_true",help="pair full and no-context on the same production trace")
    p.add_argument("--warmup-full-only",action="store_true",help="warm up only the full system before paired trials")
    p.add_argument("--checkpoint-dir",type=Path,help="resume this exact command from recorded terminal trials")
    p.add_argument("--tool-cap-ms", type=int, help="maximum duration of each known trace tool phase in ms (default: recorded duration)")
    p.add_argument("--arrival-scale",type=float,default=1,help="synthetic trace arrival compression factor (at least 1)")
    p.add_argument("--plan",action="store_true",help="print a trace replay budget without executing it")
    p.add_argument("--variant-config",action="append",default=[],metavar="VARIANT=PATH")
    p.add_argument("--repeat",type=int,default=3)
    p.add_argument("--warmup",type=int,default=1)
    p.add_argument("--quick",action="store_true",help="first requested size, one trial, no warmup")
    p.add_argument("--seed",type=int,default=17)
    p.add_argument("--timeout",type=int,help="seconds per batch; trace default covers the recorded schedule")
    p.add_argument("--out",type=Path,default=ROOT/"tests/results")
    portal_args(p)
    a = p.parse_args(argv)
    if a.cpu_profile and (a.load != "trace" or a.side and "guest" not in a.side):
        p.error("--cpu-profile requires a guest trace")
    if a.tool_cap_ms is not None and (a.load != "trace" or a.tool_cap_ms < 0):
        p.error("--tool-cap-ms requires trace and a nonnegative duration")
    if a.trace_full_detail and (a.load != "trace" or (a.side or ["guest"]) != ["guest"] or a.ablate or a.model_io_pair or a.context_pair):
        p.error("--trace-full-detail requires a standalone full guest trace")
    if not 1 <= a.arrival_scale < float("inf") or (a.load != "trace" and (a.plan or a.arrival_scale != 1)):
        p.error("--arrival-scale (finite, at least 1) and --plan apply to standalone trace runs")
    if not 0<=a.window_min<=1440 or (a.trace and a.trace_dir):
        p.error("choose one trace input and a window between 0 and 1440 minutes")
    if a.repeat<1 or a.observation_seconds<1 or (a.timeout is not None and a.timeout<1) or a.warmup<0:
        p.error("repeat and timeout must be positive, warmup nonnegative")
    if sum(map(bool,(a.fixture,a.fixed_provider,a.config)))>1 or (a.smoke and (a.fixture or a.config)):
        p.error("choose one guest model source")
    if a.replay_size or a.replay_from:
        if (a.load!="tasks" or not a.replay_size or not a.replay_from or a.size or
                any((a.fixed_provider,a.config,a.fixture,a.replay))):
            p.error("use q1 tasks --replay-size SIZES --replay-from tapes.json as the provider")
        if not a.replay_from.is_file():
            p.error("single-task tape bank unavailable")
        a.replay_from = a.replay_from.resolve()
        a.size = a.replay_size
    if a.load=="tasks" and a.config and (a.size or "1,16,128")!="1":
        p.error("D42 live models run one task at a time; select --size 1 or use q1 quality")
    if a.load=="tasks" and not (a.config or a.fixture or a.replay_from):
        a.fixed_provider = True
    if a.collect_only and not (a.file_interface_v2 and a.fixed_provider and a.side == ["guest"]):
        p.error("--collect-only requires one fixed guest file-interface-v2 workload")
    if a.file_interface_v2 and (not a.fixed_provider or a.load != "tasks" or a.replay_from):
        p.error("--file-interface-v2 requires fixed task calls")
    if a.file_interface_v2:
        if a.side and a.side != ["guest"]:
            p.error("use tools/linux-ext/terminal-series.py --file-interface-v2 for the Linux VM baseline")
        if a.replay or a.model_delay == "empirical" or a.timing_file:
            p.error("file-interface-v2 supports the fixed none and uniform logical schedules")
        a.side = ["guest"]
    if a.model_delay or a.timing_file:
        if a.load=="trace" or any((a.config,a.fixture,a.replay_from)):
            p.error("--model-delay and --timing-file require fixed task calls")
        if bool(a.timing_file)!=(a.model_delay=="empirical" or a.model_delay=="both" and bool(a.timing_file)):
            p.error("supply --timing-file with --model-delay empirical or both")
        if a.timing_file:
            from q1.model_delay import samples
            a.timing_file = a.timing_file.resolve()
            try:
                samples(a.timing_file)
            except (OSError,ValueError) as err:
                p.error(str(err))
    a.model_delay = a.model_delay or ("both" if a.load=="all" and not a.fixture else "none")
    if a.load=="all":
        if a.smoke and a.timeout is None:
            a.timeout = 1200
        return a
    if a.load=="tasks" and a.timeout is None:
        a.timeout = 180
    a.sides = list(dict.fromkeys(a.side or (["guest","codex"] if a.load=="tasks" else ["guest"])))
    valid = {"guest","codex","claude","interpreter","linux-ext"} if a.load=="tasks" else {"guest","codex","claude","dsh","asyncio","portal","linux-ext"}
    if set(a.sides)-valid:
        p.error("side is not available for this workload")
    if a.linux_mode and "linux-ext" not in a.sides:
        p.error("--linux-mode requires --side linux-ext")
    a.target_selected = a.linux_target is not None
    a.linux_target = a.linux_target or ("local" if a.load=="tasks" or set(a.sides) <= {"guest","codex","claude","dsh","asyncio"} else "vm")
    a.configs = {"full":a.config}
    for spec in a.variant_config:
        name,sep,path = spec.partition("=")
        if not sep or name not in ("no-wait","no-context","no-model") or not Path(path).is_file():
            p.error("invalid mechanism variant configuration")
        a.configs[name] = Path(path)
    if a.config and not a.config.is_file():
        p.error("missing model-forward config")
    if (a.model_io_pair or a.context_pair) and (a.load != "trace" or a.ablate or a.sides != ["guest"] or (a.context_pair and a.model_io_pair)):
        p.error("select one mechanism pair with q1 trace --side guest without --ablate")
    return a


def switches(variant):
    return {key:int("no-"+name!=variant) for name,(key,_) in MATRIX.items()}


def task_trial(a,task_map,size,side,variant,directory,mode):
    tasks = scale_batch(task_map, a.task, a.seed, size)
    model = "gateway-fixture" if side=="guest" and a.fixture else ("model-forward" if side=="guest" else "native-codex")
    config = a.configs.get(variant)
    extension = {}
    fixed = side=="guest" and a.fixed_provider
    boot = switches(variant)
    if fixed and not a.replay_from:
        boot, extension["model_in_flight"] = fixed_model_policy(size, boot, timeout=a.timeout)
        extension["model_timeout_ms"] = int(boot["MODEL_TIMEOUT_MS"])
        extension["http_limits"] = {k: int(boot[k]) for k in ("HTTP_LISTEN_BACKLOG", "HTTP_MAX_CONNECTIONS", "HTTP_MAX_WEBSOCKETS")}
    elif side == "guest" and (a.replay_from or a.fixture):
        boot["MODEL_IN_FLIGHT"] = size
    if fixed:
        model = "terminal-fixed"
    if side=="claude":
        model = "native-claude"
    if side=="guest" and not config and not (a.fixture or fixed or a.replay_from):
        raise Pending("guest needs a model-forward configuration for "+variant)
    replay = None
    if side=="guest":
        if a.forward_log and not a.fixture and not a.forward_log.parent.is_dir():
            raise Pending("dedicated forward log directory unavailable")
        offset = a.forward_log.stat().st_size if a.forward_log and a.forward_log.exists() else 0
        clock_offset = time.time_ns()-time.monotonic_ns()
        if a.replay_from:
            from q1.task_replay import batch
            rows,calls,replay = batch(side,tasks,directory,a.timeout,bank=a.replay_from,kernel=a.kernel,switches=boot)
        elif fixed:
            rows,calls,replay = fixed_batch(tasks,directory,a.timeout,boot,a.kernel,
                                            a.replay and size==1 and variant=="full" and a.model_delay=="none",
                                            a.model_delay,a.timing_file,a.seed,a.file_interface_v2, collect_only=a.collect_only)
        else:
            rows = run_guest(tasks,directory,config,a.timeout,switches=boot,kernel=a.kernel)
        for r in rows:
            r["completed"] = bool(r.get("message") and r.get("elapsed_ns") is not None
                                  and r.get("reply_received", True) and not r.get("gateway_error"))
        if not fixed and not a.replay_from:
            calls = (read(directory/"fixture/calls.json",{}).get("calls") if a.fixture else
                 forward_calls(a.forward_log,offset,clock_offset) if a.forward_log and a.forward_log.is_file() else None)
        proc = qemu_resources(directory/"process")
        effective = rows[0].get("effective") if rows else None
    else:
        options = ["--replay-from",str(a.replay_from)] if a.replay_from else ["--fixed-provider"] if a.fixed_provider else []
        if a.fixed_provider:
            options += ["--model-delay",a.model_delay,"--seed",str(a.seed)]
            if a.timing_file and a.model_delay=="empirical":
                options += ["--timing-file",str(a.timing_file)]
        rows,extension = run_batch(tasks,a.cache,directory,a.timeout,a.trace_steps,mode,
                                   "claude" if side=="claude" else "codex",options)
        if options:
            calls = read(directory/"provider-metrics.json")
            replay = read(directory/"replay-check.json")
        else:
            calls = [c for r in rows for c in r["calls"]] if all(r["calls"] for r in rows) else None
        proc = resources([directory/str(i) for i in range(size)])
        effective = None
    if fixed:
        from q1.call_counts import gateway_counts
        details = gateway_counts(directory/"provider.jsonl", [t.name for t in tasks])
        for i, row in enumerate(rows):
            if i in details:
                row["model_calls"] = sum(details[i].values())
                row["model_calls_by_role_tool"] = [dict(role=r,tool=t,calls=n) for (r,t),n in sorted(details[i].items())]
    write(directory/"tasks.json",rows)
    if calls is not None:
        write(directory/"call-metrics.json",[{k:r.get(k) for k in ("start_ns","end_ns","input_tokens","output_tokens",
              "first_output_ns","first_token_ns","first_token_ms","connection_id","status","ended_at")} for r in calls])
    if a.collect_only:
        from benchmarks.artifacts import digest_file
        capture = dict(adapter_sha256=digest_file(Path(__file__).parent/"q1/file-decision.mjs"),
                       files={name: digest_file(directory/name) for name in
                       ("gateway-outputs.json", "provider.jsonl", "delay.jsonl", "logical-plans.json", "tasks.json")},
                       task_order=[task.name for task in tasks], provider_calls=len(calls),
                       proc=proc, effective=effective, replay=replay, extension=extension)
        policy = {k: extension[k] for k in ("model_in_flight", "model_timeout_ms", "http_limits") if k in extension}
        capture.update(policy)
        write(directory/"capture.json", capture)
        return dict(status="COLLECTED", task_order=capture["task_order"], upstream_commit=COMMIT, **policy)
    return task_metrics(directory, rows, calls, model, size, side, proc, extension, effective, replay,
                        [t.name for t in tasks], a.fixed_provider, bool(a.replay_from))


def task_metrics(directory, rows, calls, model, size, side, proc, extension, effective, replay,
                 task_order, fixed_provider, use_replay):
    first = min((r["start_ns"] for r in rows if r.get("start_ns") is not None),default=None)
    last = max((r["end_ns"] for r in rows if r.get("end_ns") is not None),default=None)
    fixture = model=="gateway-fixture"
    result = metrics(rows,calls,first,last,coverage=bool(calls),quality=not fixture,requested=size)
    result.update(grading_summary(rows))
    if side == "guest":
        result.update(adjusted_window(read(directory/"process/vcpu-window.json"), first, last, result["completed"]))
    gateway_error = next((r["gateway_error"] for r in rows if r.get("gateway_error")),None)
    status = "MEASURED" if result["completed"]==size and not gateway_error else "FAIL"
    reason = "" if status=="MEASURED" else gateway_error or f"{result['completed']}/{size} tasks produced a final reply; see tasks.json"
    if fixed_provider and result["fixed_answer_errors"]:
        status,reason = "FAIL",f"{result['fixed_answer_errors']} fixed answers differ from their checked references"
    if replay and replay.get("status")!="PASS":
        status,reason = "FAIL",replay["reason"]
    provider = "recorded-replay" if use_replay else "fixed-tool-calls" if fixed_provider else model
    return dict(result,**proc,**extension,effective=effective,model_source=provider,provider_type=provider,status=status,
                reason=reason,
                fixture_passed=sum(r["passed"] for r in rows) if fixture else None,
                task_order=task_order,upstream_commit=COMMIT,replay=replay)


def guest_turn_counts(summary, route, expected):
    """Only a summary for this workload can identify successful and failed turns."""
    done = summary.get("completed_turns")
    failed = summary.get("failed_turns")
    if (not route or summary.get("route_plan_sha256") != route
            or type(done) is not int or not 0 <= done <= expected
            or (failed is not None and (type(failed) is not int or not 0 <= failed <= expected - done))):
        return dict(completed=None, failed_turns=None)
    return dict(completed=done, failed_turns=failed)


def trace_trial(a,path,data,side,variant,directory,mode):
    extension = {}
    detail = any(getattr(a, flag, False) for flag in ("ablate", "model_io_pair", "context_pair", "trace_full_detail"))
    count = sum(len(data["groups"][c["template"]]["turns"]) for c in data["copies"])
    if a.timeout is None:
        a = copy(a)
        a.timeout = trace_timeout(data)
    if side=="guest":
        config = switches(variant)
        if getattr(a, "cpu_profile", False):
            config["profile"] = "cpu"
        config["MODEL_IN_FLIGHT"] = getattr(a,"trace_limit",None) or trace_limit(data)
        if detail:
            config["TRACE_TURN_DETAIL"] = 1
        if getattr(a, "ablate", False):
            # The registered arrival bursts can fill the default 2048 slots
            # between drains. All ablation arms need the same per-CPU buffer.
            config["MEASURE_RING_CAPACITY"] = 4096
            extension["measure_ring_capacity_per_cpu"] = config["MEASURE_RING_CAPACITY"]
        try:
            observed = guest_trace(path,directory,a.timeout,config,a.kernel)
        except (TimeoutError, subprocess.TimeoutExpired) as error:
            observed = dict(status="TIMEOUT", reason=str(error))
        summary = read(directory/"guest-summary.json",{})
        turn_counts = guest_turn_counts(summary, data["route_plan_sha256"], count)
        if observed["status"] == "TIMEOUT":
            return dict(status="TIMEOUT", reason=observed.get("reason"), observations=observed,
                        expected_turns=count, **turn_counts, **extension)
        records = directory/"wakes.jsonl"
        rows = [json.loads(line) for line in records.read_text().splitlines()] if records.exists() else []
        first,last = (summary.get(k) for k in ("host_start_ns","host_end_ns"))
        proc = qemu_resources(directory)
    elif side in ("codex", "claude", "dsh", "asyncio"):
        if side == "asyncio":
            from campaigns.t0382.runtime import run as async_trace
            observed, rows = async_trace(data, directory, a.timeout)
        else:
            from baselines.trace_cli import run as linux_trace
            observed, rows = linux_trace(side, data, directory, a.timeout)
        summary = {}
        first, last = observed["start_ns"], observed["end_ns"]
        proc = resources([directory])
    else:
        interpreter = mode in ("interpreter","both")
        if interpreter and a.vm_interpreter_account:
            a = copy(a)
            a.vm_account = a.vm_interpreter_account
        with sample(a.vm_pid) as proc:
            launched = mode if "linux-ext" in a.sides or a.vm_deployment else None
            observed = portal_trial(data,directory,a,interpreter=interpreter,linux_mode=launched)
        extension = observed.get("linux_launcher",{})
        if interpreter and extension:
            if observed["status"]=="PASS" and extension["interpreter_steps"]!=observed["interpreter_steps_requested"]:
                observed.update(status="FAIL",reason="VM interpreter statistics differ from replayed tool steps")
        summary = {}
        rows = read(directory/"portal-observations.json",{}).get("inputs",[])
        first,last = observed.get("start_ns"),observed.get("end_ns")
    calls = read(directory/"model/calls.json",{}).get("calls")
    if calls is not None:
        calls = [publication_call(c) for c in calls]
    metric_rows = rows
    if side in ("codex", "claude", "dsh", "asyncio"):
        metric_rows = [dict(completed=True, elapsed_ns=r["turn_elapsed_ns"]) for r in rows]
    elif side != "guest":
        for r in rows:
            r["completed"] = r.get("state") in ("completed", "done", "succeeded")
    groups = data.get("evidence",{})
    permitted = {(c["instance"],t["turn_id"],p["segment_id"]):(p["input_tokens"],p["output_tokens"]) for c in data["copies"]
                 if c["template"] in data.get("regression_groups",[]) or groups.get(c["template"],{}).get("complete",True)
                 for t in data["groups"][c["template"]]["turns"] for p in t["phases"]
                 if p["kind"]=="model" and None not in (p["duration_ms"],p["input_tokens"],p["output_tokens"])}
    eligible,seen = [],set()
    model_check = observed.get("model",{})
    exclusions = model_check.get("excluded",[])
    excluded = {entry["ordinal"] for entry in exclusions}
    for ordinal,r in enumerate(calls or []):
        if ordinal in excluded:
            continue
        key = (r.get("instance"),r.get("turn_id"),r.get("segment_id"))
        if not r.get("extra") and r.get("status")=="complete" and permitted.get(key)==(r.get("input_tokens"),r.get("output_tokens")):
            eligible.append(r)
            seen.add(key)
    eligible_complete = seen==permitted.keys() and len(eligible)==len(seen) and calls is not None
    shifted = {(r.get("instance"),r.get("turn_id"),r.get("planned_segment")) for r in exclusions}
    retained = seen==permitted.keys()-shifted and len(eligible)==len(seen)
    complete = observed["status"]=="PASS"
    measured = metrics(metric_rows,calls,first,last,coverage=complete and eligible_complete and eligible==calls,quality=False,requested=count)
    if side == "guest":
        # Wake events include turns that later fail. The guest counts terminal outcomes.
        measured.update(turn_counts, throughput_per_s=None)
    if "verified_input_tokens" in model_check:
        measured.update(input_tokens=model_check["verified_input_tokens"],output_tokens=model_check["verified_output_tokens"])
        if complete and measured["wall_ns"] and measured["output_tokens"] is not None:
            measured["recorded_output_tokens_per_s"] = measured["output_tokens"]*1e9/measured["wall_ns"]
    if complete and side=="guest" and turn_counts["completed"]==count and measured["wall_ns"]:
        measured.update(completed=count,throughput_per_s=count*1e9/measured["wall_ns"],
                        latency_p99_ns=summary.get("turn_ns",{}).get("p99"),latency_samples=count)
    if side in ("codex", "claude", "dsh", "asyncio"):
        measured.update(wake_summary(rows), wake_p99_ns=percentile([r["elapsed_ns"] for r in rows], .99),
                        invalid_wakes=read(directory/"wake-check.json")["invalid_wakes"])
    if side=="guest":
        if detail:
            details = directory/"finished.jsonl"
            with details.open() if details.is_file() else nullcontext(()) as stream:
                direct, audit = observe(data,rows,(json.loads(line) for line in stream))
            measured.update(direct)
            write(directory/"dependencies.json",audit)
        score = read(directory/"wake-check.json",{})
        measured.update(wake_summary(rows))
        counts = summary.get("mechanism_counts",{})
        measured.update(mechanism_counts=counts, trace_paths=trace_paths(counts, variant))
        if summary.get("replay_tool_backend") == "timer":
            measured.update(replay_tool_backend="timer", timer_phases=summary["tool_phases"])
        measured.update(scheduler_decisions=counts.get("scheduler_decisions"),
                        peak_wait_edges=counts.get("peak_wait_edges"))
        measured.update(wake_p99_ns=summary.get("wake_ns",{}).get("p99"), invalid_wakes=score.get("invalid_wakes"),
                        turn_system_p99_ns=summary.get("turn_system_ns",{}).get("p99"),
                        guest_peak_bytes=summary.get("guest_peak_bytes"),
                        copied_bytes=counts.get("copied_bytes",summary.get("copied_bytes")),
                        context_build_ns=summary.get("context_create_ns",summary.get("context_build_ns")))
        if summary.get("first_token_samples") and summary.get("first_token_ns",{}).get("p50") is not None:
            measured.update(first_token_p50_ns=summary["first_token_ns"]["p50"],
                            first_token_samples=summary["first_token_samples"], first_token_source="guest")
        if counts.get("request_connections") is not None:
            measured.update(connections=counts["request_connections"],connections_source="guest")
    rate_count = measured["completed"] if complete or side != "guest" else None
    measured.update(adjusted_window(read(directory/"vcpu-window.json"),first,last,rate_count))
    if complete and not model_check.get("retries"):
        measured.update(trace_clocks(summary,calls,first,last))
    if side != "guest" and extension.get("linux_effective", {}).get("interpreter") == "on":
        measured["replay_tool_backend"] = "interpreter"
    if side == "guest":
        measured.update(guest_timing(summary, measured["wall_ns"], count, directory/"finished.jsonl"))
        if measured["wall_ns"] and complete and measured["completed"] == count:
            measured["throughput_per_s"] = measured["completed"] * 1e9 / measured["wall_ns"]
            if measured.get("output_tokens") is not None:
                measured["recorded_output_tokens_per_s"] = measured["output_tokens"] * 1e9 / measured["wall_ns"]
    return dict(measured,**proc,**extension,status="MEASURED" if complete else observed["status"],reason=observed.get("reason",""),
                window=data.get("window"), tool_cap_ms=data.get("tool_cap_ms"), arrival_scale=data.get("arrival_scale",1), trace_source=data.get("source"),
                workload_sha256=hashlib.sha256(path.read_bytes() if path else json.dumps(data,sort_keys=True).encode()).hexdigest(),
                model_source="trace-fixture",selection=data.get("selection_rule","D31 input selection"),
                expected_turns=count,eligible_model_calls=len(eligible) if calls is not None else None,
                eligible_model_expected=len(permitted),
                eligible_model_wait_ns=interval_union(eligible,first,last) if complete and retained else None,observations=observed,
                effective=summary.get("effective"),route_plan_sha256=data["route_plan_sha256"])


def main(argv):
    if argv[:1]==["trace-check"]:
        from q1.trace_receipts import main as trace_check
        return trace_check(argv[1:])
    if argv[:1]==["wake-check"]:
        from q1.wake_receipt import main as wake_check
        return wake_check(argv[1:])
    if argv[:1]==["session-counts"]:
        from q1.session_counts import main as session_counts
        return session_counts(argv[1:])
    if argv[:1]==["identities"]:
        from q1.identity import main as identities
        return identities(argv[1:])
    if argv[:1]==["compare"]:
        from q1.terminal_comparison import main as compare
        return compare(argv[1:])
    if argv[:1]==["tasks"]:
        selection = argparse.ArgumentParser(add_help=False,allow_abbrev=False)
        selection.add_argument("--task-set")
        selection.add_argument("--size")
        group, rest = selection.parse_known_args(argv[1:])
        if group.task_set=="quality":
            if group.size not in (None,"1"):
                selection.error("the quality set uses one live session at a time")
            from q1.quality import main as run_quality
            return run_quality(["--task-set","quality",*rest])
    if argv[:1] == ["quality"]:
        from q1.quality import main as run_quality
        return run_quality(argv[1:])
    if argv[:1]==["window"]:
        from q1.m7_run import attach_window
        return attach_window(argv[1:])
    if argv[:1]==["report"]:
        p = argparse.ArgumentParser(prog="tests/bench.py q1 report",description="Render a saved M7 result directory")
        p.add_argument("directory",type=Path)
        p.add_argument("--import", dest="imports", type=Path, action="append", default=[],
                       help="add a formal trace, gateway or Linux cohort directory (repeatable)")
        p.add_argument("--out",type=Path,help="write the five tables separately from the inputs")
        from q1.m7_report import export
        args = p.parse_args(argv[1:])
        return export(args.directory, output=args.out, imports=args.imports)
    if not argv or argv[0]=="all":
        from q1.m7_run import run_all
        return run_all(arguments(argv or ["all"]), argv or ["all"])
    a = arguments(argv)
    if a.plan:
        from q1.trace_budget import print_budget
        sizes = [int(n) for n in a.size.split(",")] if a.size else [read(a.trace)["actual_agents"]] if a.trace else [100,1000,10000]
        if min(sizes) < 1 or a.sides != ["guest"]:
            raise ValueError("choose positive sizes and the guest side for the D45 trace plan")
        print_budget(sizes[:1] if a.quick else sizes, 1 if a.quick else a.repeat, 0 if a.quick else a.warmup,
                     ["full","no-wait","no-context","no-model"] if a.ablate else ["full","no-model"] if a.model_io_pair else ["full","no-context"] if a.context_pair else ["full"], a.arrival_scale)
        return 0
    a.out.mkdir(parents=True,exist_ok=True)
    if a.load=="tasks" and (a.fixed_provider or a.replay_from) and "guest" in a.sides and not os.environ.get("AGENT_OS_TOOL_QEMU"):
        return subprocess.run([sys.executable,"-B",str(ROOT/"tests/host/linux/with_toolbox.py"),
            "--directory",str(a.out.resolve()),
            *(["--pack-dir",os.environ["AGENT_OS_LINUX_TOOLS"]] if os.environ.get("AGENT_OS_LINUX_TOOLS") else []),
            "--memory-mib","4096","--blank-disk-mib","1024","--",sys.executable,"-B",str(ROOT/"tests/bench.py"),"q1",*argv]).returncode
    if a.load == "tasks" and "guest" in a.sides and os.environ.get("AGENT_OS_TOOL_QEMU"):
        os.environ.update(AGENT_OS_TOOL_MEMORY_MIB="4096", AGENT_OS_TOOL_BLANK_DISK_MIB="1024")
    dest = (a.checkpoint_dir or Path(tempfile.mkdtemp(prefix="q1-"+a.load+"-",dir=a.out))).resolve()
    dest.mkdir(parents=True,exist_ok=True)
    argv_repro = ["python3","tests/bench.py","q1",*argv]
    if not a.kernel and "guest" in a.sides:
        if supplied := os.environ.get("AGENT_OS_KERNEL"):
            a.kernel = (ROOT / supplied).resolve()
        elif a.load == "trace":
            a.kernel = build_probe()
        if a.kernel:
            argv_repro.extend(["--kernel", str(a.kernel)])
    binary = os.environ.get("M7_EXEC_CODEX")
    if a.load=="tasks" and binary and Path(binary).is_absolute() and os.access(binary,os.X_OK):
        argv_repro = ["env","M7_EXEC_CODEX="+binary,*argv_repro]
    command = shlex.join(argv_repro)
    kernel_digest = None
    if a.kernel and a.kernel.is_file():
        with a.kernel.open("rb") as elf:
            kernel_digest = hashlib.file_digest(elf,"sha256").hexdigest()
    supplied = read(a.trace) if a.trace else None
    if a.trace and not supplied:
        raise ValueError("preconverted trace unavailable")
    sizes = ([int(x) for x in a.size.split(",")] if a.size else [supplied["actual_agents"]] if supplied else
             [1,16,128] if a.load=="tasks" else [100,1000,10000])
    if not sizes or min(sizes)<1 or (supplied and sizes!=[supplied["actual_agents"]]):
        raise ValueError("invalid sizes or supplied trace does not match requested point")
    if a.quick:
        sizes,a.repeat,a.warmup = sizes[:1],1,0
    tasks,template = {},None
    if a.load=="tasks":
        if not (a.cache/"index.json").is_file():
            fetch(a.cache)
        tasks = catalog(a.cache)
    elif not supplied and a.source:
        template = convert(a.source,min(100,max(sizes)),a.seed,100,17,window_min=a.window_min)
    identity = dict(command=command, kernel_sha256=kernel_digest, model_policy="D47")
    if a.checkpoint_dir:
        marker = dest/"checkpoint.json"
        if marker.exists() and read(marker)!=identity:
            raise ValueError(f"checkpoint inputs or ELF differ from {marker}")
        if not marker.exists() and any(dest.iterdir()):
            raise ValueError(f"unidentified checkpoint in {dest}")
        write(marker,identity)
    previous = read(dest/"run.json",{})
    trials = list(previous.get("trials",[]))
    completed = {row["directory"] for row in trials}
    delays = ["none","empirical" if a.timing_file else "uniform"] if a.model_delay=="both" else [a.model_delay]
    timing_digest = hashlib.sha256(a.timing_file.read_bytes()).hexdigest() if a.timing_file else None
    host = metadata()
    print(dest,flush=True)
    for size in sizes:
        path,data = a.trace,supplied
        if a.trace_dir:
            path = a.trace_dir/f"input-{size}.json"
            data = read(path)
            if not data or data["actual_agents"]!=size:
                raise ValueError(f"missing or mismatched shared plan {path}")
        elif template:
            data = scale(template,size)
            path = dest/f"input-{size}.json"
            write(path,data)
        if data and a.arrival_scale != 1:
            data = compress_arrivals(data,a.arrival_scale)
            path = dest/f"synthetic-x{a.arrival_scale:g}-input-{size}.json"
            write(path,data)
        if data and a.tool_cap_ms is not None:
            data = cap_tool_durations(data, a.tool_cap_ms)
            path = dest/f"{path.stem}-toolcap{a.tool_cap_ms}.json"
            write(path, data)
        a.trace_limit = trace_limit(data) if a.load == "trace" and data and "guest" in a.sides else None
        for epoch in range(-a.warmup,a.repeat):
            for side,mode in linux_conditions(a.sides,a.linux_mode,a.load):
                variants = ["full","no-wait","no-context","no-model"] if a.ablate and side=="guest" else ["full"]
                if a.model_io_pair:
                    variants = ["full", "no-model"]
                elif a.context_pair:
                    variants = ["full", "no-context"]
                offset = epoch % len(variants)
                variants = variants[offset:] + variants[:offset]
                if epoch<0 and a.warmup_full_only:
                    variants = ["full"]
                singles = list(dict.fromkeys(a.task or SUITE)) if a.load=="tasks" and size==1 else [None]
                for variant, single, delay in itertools.product(variants,singles,delays):
                    trial_args = copy(a)
                    trial_args.model_delay = delay
                    if single:
                        trial_args.task = [single]
                    folder = dest/f"{size}-{side}-{variant}-{epoch}"
                    if single:
                        folder = folder.with_name(folder.name+"-"+single)
                    if delay!="none":
                        folder = folder.with_name(folder.name+"-delay-"+delay)
                    if folder.name in completed:
                        continue
                    if folder.exists():
                        folder.rename(dest/f"interrupted-{folder.name}-{time.time_ns()}")
                    folder.mkdir()
                    row = dict(side=side,size=size,variant=variant,seed=a.seed,trial=epoch,warmup=epoch<0,directory=folder.name)
                    if side == "guest":
                        config = a.configs.get(variant)
                        row["model_in_flight"] = a.trace_limit if a.load == "trace" else account_limit(config) if config else size
                        if a.load == "tasks" and a.fixed_provider and not a.replay_from:
                            row["model_in_flight"] = fixed_model_policy(size)[1]
                    if a.load=="tasks" and a.fixed_provider:
                        row.update(model_delay=delay,timing_sha256=timing_digest if delay=="empirical" else None)
                    if mode is not None:
                        row.update(linux_mode=mode,linux_target=a.linux_target,
                                   scheduler_requested=mode in ("scheduler","both"),
                                   interpreter_requested=mode in ("interpreter","both"),
                                   scheduler_decisions=None,peak_wait_edges=None,interpreter_steps=None,
                                   interpreter_duration_ns=None,interpreter_workers=None,interpreter_bytes=None)
                    if a.load == "trace" and data:
                        row.update(workload_sha256=hashlib.sha256(path.read_bytes()).hexdigest(),
                                   arrival_scale=data.get("arrival_scale", 1))
                    before = snapshot(folder)
                    started = time.monotonic_ns()
                    try:
                        if mode is not None:
                            if row["scheduler_requested"] and not a.target_selected:
                                raise Pending("select the Linux target for the scheduler condition with --linux-target")
                            if a.load == "trace" and side in ("codex", "claude", "dsh", "asyncio"):
                                check_target(a.linux_target if a.target_selected else "local", "tasks")
                                row["linux_target"] = a.linux_target if a.target_selected else "local"
                            else:
                                check_target(a.linux_target,a.load)
                        if a.load=="tasks":
                            row.update(task_trial(trial_args,tasks,size,side,variant,folder,mode))
                        elif data:
                            row.update(trace_trial(a,path,data,side,variant,folder,mode))
                        else:
                            raise Pending("supply the D31 checkout or a converted trace")
                        if side=="guest" and (a.ablate or a.model_io_pair or a.context_pair or a.trace_full_detail) and row["status"]=="MEASURED":
                            verified = switches_match(row.get("effective"), guest_switches(switches(variant)))
                            row["switch_verified"] = verified
                            if row["switch_verified"] and a.load == "trace" and variant != "full":
                                if not row["trace_paths"].get(variant.removeprefix("no-")):
                                    row.update(switch_verified=False, reason="trace counters did not demonstrate the disabled path")
                            if not verified:
                                row.update(status="INVALID" if row.get("effective") else "PENDING",
                                           reason="guest did not report the requested effective mechanisms")
                    except (TimeoutError, subprocess.TimeoutExpired) as err:
                        row.update(status="TIMEOUT", reason=str(err))
                    except Pending as err:
                        row.update(status="PENDING",reason=str(err))
                    except (OSError,ValueError,RuntimeError,KeyError,subprocess.SubprocessError) as err:
                        row.update(status="FAIL",reason=str(err))
                    if a.load == "tasks" and side == "guest" and a.fixed_provider and (folder/"provider.jsonl").is_file():
                        from q1.terminal_fixed import provider_conflicts
                        conflicts = provider_conflicts(folder/"provider.jsonl")
                        row["fixed_http409"] = len(conflicts)
                        if conflicts:
                            row.update(status="FAIL", latency_eligible=False,
                                       reason="偏离固定脚本，时延不计入 Q1。" + row.get("reason",""))
                    row["driver_wall_ns"] = time.monotonic_ns()-started
                    after = snapshot(folder)
                    qemu = read(folder/"qemu-host.json") or read(folder/"process/qemu-host.json")
                    conditions = assess(before,after,qemu,8 if side=="guest" or a.load=="trace" else None,LIMITS)
                    row["interference"] = conditions["status"]
                    write(folder/"host.json",dict(before=before,after=after,assessment=conditions))
                    write(folder/"result.json",row)
                    trials.append(row)
                    if single and a.fixed_provider and delay=="none" and not row["warmup"] and variant=="full" and row["status"]=="MEASURED":
                        tapes = read(dest/"tapes.json") or dict(upstream_commit=COMMIT,tapes={})
                        path = folder/("model/calls.json" if side=="guest" else "sessions/0/calls.json")
                        tapes["tapes"].setdefault(side,{})[single] = str(path.relative_to(dest))
                        write(dest/"tapes.json",tapes)
                    write(dest/"run.json",dict(schema=1,command=command,host=host,kernel_sha256=kernel_digest,
                                               kernel_commit=os.environ.get("AGENT_OS_KERNEL_COMMIT"),trials=trials))
                    print(side,size,variant,epoch,row["status"],row.get("reason",""),flush=True)
    for name, content in trial_tables(trials).items():
        (dest/name).write_bytes(content)
    incomplete = any(r["status"] != ("COLLECTED" if a.collect_only else "MEASURED") for r in trials)
    if incomplete:
        print("复现",command)
    return int(incomplete)
