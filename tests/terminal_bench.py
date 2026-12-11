#!/usr/bin/env python3
"""Select and run the pinned scale and quality Terminal-Bench tasks for M7."""
import argparse
import csv
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
from baselines.q1_logged import run_logged
from q1.fixture_provider import GatewayFixture
from q1.grading import saved_or_missing, summary
from q1.proxy import Recorder, serving
from q1.terminalbench import CACHE, COMMIT, QUALITY_SUITE, TASK_SETS, catalog, fetch, inventory, select_tasks
from q1.workloads import guest_batch
from q1_trace import write


def run_guest(tasks, directory, config, timeout, env=None, switches=None, kernel=None, public_outputs=None,
              answer_dir=None, fixed=False, drain_url=None, file_delivery=False, collect_only=False):
    if config:
        result = guest_batch(tasks, 0, config, env=env, timeout_s=timeout, account_dir=directory/"process",kernel=kernel,
                             public_outputs=public_outputs, answer_dir=answer_dir, fixed=fixed, drain_url=drain_url, file_delivery=file_delivery, collect_only=collect_only)
    else:
        with serving(Recorder(directory/"fixture", GatewayFixture()), width=len(tasks)) as recorder, tempfile.TemporaryDirectory() as tmp:
            result = guest_batch(tasks, 0, recorder.guest_config(tmp,switches), env=env, timeout_s=timeout,
                                 account_dir=directory/"process",kernel=kernel,answer_dir=answer_dir,fixed=True)
    for row in result:
        row["reply_received"] = isinstance(row.pop("reply", None), str) and not row.get("gateway_error")
    return result


def save(directory, rows, selected):
    groups = {}
    for row in rows:
        groups.setdefault((row["side"],row["task"]),[]).append(row)
    quality = [dict(side=side,task=task,attempted=len(attempts),
                    pass_rate=sum(r["passed"] for r in attempts)/len(attempts),**summary(attempts))
               for (side,task),attempts in groups.items()]
    data = dict(source="Terminal-Bench", commit=COMMIT, selection=selected, trials=rows, quality=quality)
    write(directory/"quality.json",data)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["fetch", "list", "run"])
    parser.add_argument("--cache", type=Path, default=CACHE)
    parser.add_argument("--out", type=Path, default=Path(__file__).resolve().parent/"results")
    parser.add_argument("--task-set",choices=TASK_SETS)
    parser.add_argument("--task",choices=QUALITY_SUITE,action="append")
    parser.add_argument("--first-round",action="store_true",help="quality group representatives only")
    parser.add_argument("--kernel",type=Path)
    parser.add_argument("--forward-log",type=Path)
    parser.add_argument("--side", choices=["codex", "claude", "guest"], action="append")
    parser.add_argument("--config", type=Path, help="guest boot configuration from tools/model-forward")
    parser.add_argument("--timeout", type=int, help="per-task seconds")
    parser.add_argument("--trace-steps", action="store_true")
    args = parser.parse_args(argv)
    if args.timeout is not None and args.timeout < 1:
        parser.error("timeout must be positive")
    if args.config and not args.config.is_file():
        parser.error("guest boot configuration does not exist")
    if args.action == "fetch" or not (args.cache/"index.json").exists():
        fetch(args.cache)
    if args.action == "fetch":
        print(args.cache)
        return 0
    group = args.task_set or ("quality" if args.action=="list" else "scale")
    try:
        selected = select_tasks(group,args.task)
    except ValueError as exc:
        parser.error(str(exc))
    if args.action=="list":
        writer = csv.DictWriter(sys.stdout,fieldnames=("task","selected","scale","quality","family","reason","files","bytes"))
        writer.writeheader()
        writer.writerows(row for row in inventory(args.cache,group) if not args.task or row["task"] in selected)
        return 0
    if group=="quality":
        if args.trace_steps:
            parser.error("quality trials record answers and single-call timings; --trace-steps requires the scale runner")
        from q1.quality import main as run_quality
        from q1.m7_run import flags
        return run_quality(["--task-set","quality","--repeat","1",*flags(args,"side task first_round cache out config forward_log kernel timeout")])
    if args.first_round or args.forward_log:
        parser.error("--first-round and --forward-log require the quality group")
    tasks = catalog(args.cache)
    args.out.mkdir(parents=True, exist_ok=True)
    dest = Path(tempfile.mkdtemp(prefix="terminal-bench-", dir=args.out)).resolve()
    print(dest, flush=True)
    rows = []
    for side in dict.fromkeys(args.side or ("codex", "claude", "guest")):
        for i, name in enumerate(selected):
            folder = dest/side/name
            folder.mkdir(parents=True)
            task = tasks[name]
            row = dict(task=name, side=side, model_source="fixture" if side == "guest" and not args.config else
                       ("model-forward" if side == "guest" else "logged-in"), completed=False)
            try:
                if side == "guest":
                    observed, = run_guest([task], folder, args.config, args.timeout or task.timeout_s,kernel=args.kernel)
                    observed["completed"] = bool(observed.get("message") and observed.get("elapsed_ns") is not None
                                                 and not observed.get("gateway_error"))
                else:
                    observed = run_logged(side, task, i, 0, folder, args.timeout or task.timeout_s, args.trace_steps)
                row.update({"completed":True, **observed})
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                row.update(saved_or_missing(task,folder/"answers"/f"{0 if side=='guest' else i:04d}-{name}"))
                row["runtime_error"] = type(error).__name__
            rows.append(row)
            save(dest, rows, selected)
            print(side, name, "PASS" if row["passed"] else "FAIL", flush=True)
    return int(any(not r["passed"] or not r["completed"] or r.get("reference_equal") is False for r in rows))


if __name__ == "__main__":
    sys.exit(main())
