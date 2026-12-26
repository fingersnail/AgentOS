#!/usr/bin/env python3
"""Run registered Terminal-Bench workloads with their native clients and workload order."""

import argparse
from collections import Counter, defaultdict
import csv
import hashlib
import json
from pathlib import Path
from statistics import median, stdev
import subprocess
import sys

from clients import DEFAULT_SESSION_TIMEOUT, select_deployment
from cohort_export import export
from terminal_tasks import NAMES

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parents[1] / "tests"))
from q1_trace import write


def capture(args, folder, name, mode):
    destination = folder / name
    cmd = [sys.executable, "-B", str(HERE / "cohort.py"), "--out", str(destination), "--mixed",
           "--sessions", *map(str, args.sessions), "--cli", *args.cli, "--scheduler", *args.scheduler,
           "--interpreter", *args.interpreter, "--task", *args.task_names, "--seed", str(args.seed), "--delay", mode,
           "--rotation", str(int(name.rsplit("-", 1)[1]) - 1 + (args.warmup if name.startswith("round-") else 0)),
           "--collect-only"]
    if args.trial_timeout is not None:
        cmd += ["--trial-timeout", str(args.trial_timeout)]
    cmd.extend(["--timeout", str(getattr(args, "idle_timeout", 7200))])
    if args.task_bundle:
        cmd += ["--bundle-index", str(folder / "bundle-index.json")]
    memory_mib = getattr(args, "memory_mib", None)
    if memory_mib is not None:
        cmd += ["--memory-mib", str(memory_mib)]
    if getattr(args, "task_vm", False):
        cmd.append("--task-vm")
    if args.file_interface_v2:
        cmd.append("--file-interface-v2")
    if args.timing:
        cmd += ["--timing", str(args.timing)]
    with (folder / (name + ".log")).open("w") as log:
        rc = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT).returncode
    return audit_capture(destination, mode, rc, args.cli)


def audit_capture(destination, mode, rc, cli):
    from q1.model_delay import timed_calls
    result = dict(directory=destination.name, collect_rc=rc, calls=0, wire_verified=False)
    try:
        paths = sorted((destination / "guest/raw").glob("*.json"))
    except OSError as error:
        paths = []
        result["wire_error"] = str(error)
    for path in paths:
        try:
            data = json.loads(path.read_bytes())
            cell = destination / "guest/cells" / path.stem
            if data.get("cli") == "dsh":
                from dsh_audit import audit_cell
                plans = json.loads((destination.parent / "logical-plans.json").read_bytes())
                audit = audit_cell(cell, data, plans, mode, save_reports=True)
                result["calls"] += audit["calls"]
                controls = audit["client_control_requests"]
                if controls is not None:
                    result["client_control_requests"] = result.get("client_control_requests", 0) + controls
                rows = audit["sessions"]
                result.setdefault("dsh_cells", {})[path.stem] = dict(
                    sessions=len(rows), final_logical_received=sum(s["final_logical_received"] for s in rows),
                    guest_completed=sum(s["guest_completed"] for s in rows),
                    reported_bash_errors=sum(len(s["reported_native_errors"]) for s in rows),
                    missing_observations=sum(len(s["missing_observations"]) for s in rows))
                if audit["errors"]:
                    result.setdefault("wire_errors", {})[path.stem] = audit["errors"]
            else:
                # A collector can exit normally after recording lane errors.
                # "calls" counts only audited calls. Keep observed traffic
                # separately, including rejected configurations and controls.
                sessions = data["sessions"]
                row = dict(requested=data.get("requested"), recorded=len(sessions),
                           completed=sum(s.get("completed") is True for s in sessions),
                           errors=sum("error" in s for s in sessions), wire={})
                result.setdefault("client_cells", {})[path.stem] = row
                expected = sum(s.get("model_calls", 0) for s in sessions)
                result["calls"] += len(timed_calls(cell, expected, linux_counts=row["wire"]))
        except (KeyError, TypeError, ValueError, OSError) as error:
            result.setdefault("wire_error", str(error))
            result.setdefault("wire_errors", {})[path.stem] = [str(error)]
    result["wire_verified"] = bool(paths) and rc == 0 and not result.get("wire_errors")
    if "dsh" in cli:
        cells = result.get("dsh_cells", {}).values()
        result["execution_complete"] = bool(cells) and all(
            c["guest_completed"] == c["sessions"] and not c["missing_observations"] for c in cells)
    from terminal_bundles import captured
    result["captured_sha256"] = captured(destination, providers="dsh" in cli)
    return result


def new_series(args, folder, mode):
    folder.mkdir(parents=True, exist_ok=False)
    series = dict(mode=mode, seed=args.seed, timing=str(args.timing) if args.timing else None,
                  revision=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=HERE, text=True).strip(),
                  tcp_nodelay=True, trial_timeout_s=args.trial_timeout, idle_timeout_s=args.idle_timeout,
                  tasks=list(args.task_names), sessions=args.sessions, cli=args.cli, scheduler=args.scheduler,
                  interpreter=args.interpreter, repeat=args.repeat, warmup=args.warmup, rounds=[])
    if args.task_bundle:
        from terminal_bundles import fingerprint, register
        entries, plans = register(folder, args.task_bundle, args.tool_volume,
                                  sync_shell=getattr(args, "codex_sync_shell", False),
                                  job_lifetime_ms=1000 * (args.trial_timeout or DEFAULT_SESSION_TIMEOUT),
                                  separate_shell_deadlines=getattr(args, "separate_shell_deadlines", False))
        series["bundle_adapter_sha256"] = {
            name: fingerprint(HERE / name) for name in (
                "terminal_bundles.py", "terminal-series.py", "bench.py", "guest.py", "warm_slot.py",
                "terminal_tasks.py", "terminal_grade.py", "replay.py", "cohort.py", "host_fixture.py",
                "shell_continuation.py", "timed_cells.py", "stdio.sh", "clients.py", "guest_account.py",
            )
        }
        series["bundle_adapter_sha256"]["recorded_rows.py"] = fingerprint(HERE.parents[1] / "tests/q1/recorded_rows.py")
        series["bundle_adapter_sha256"]["workspace_archive.py"] = fingerprint(HERE.parents[1] / "tests/q1/workspace_archive.py")
        series["bundle_adapter_sha256"]["recorded_timing.py"] = fingerprint(HERE.parents[1] / "tests/q1/recorded_timing.py")
        if any(plan.get("terminal_observations") for plan in plans.values()):
            for name in ("recorded_tools.py","recorded_session.py","model_delay.py"):
                series["bundle_adapter_sha256"][name] = fingerprint(HERE.parents[1]/"tests/q1"/name)
        if any(plan.get("checked_previews") for plan in plans.values()):
            series["bundle_adapter_sha256"]["recorded_preview.py"] = fingerprint(HERE.parents[1] / "tests/q1/recorded_preview.py")
            series["bundle_adapter_sha256"]["recorded_listing.py"] = fingerprint(HERE.parents[1] / "tests/q1/recorded_listing.py")
        if "dsh" in args.cli:
            for name in ("dsh_audit.py", "dsh_receipts.py"):
                series["bundle_adapter_sha256"][name] = fingerprint(HERE / name)
            tests = HERE.parents[1] / "tests"
            for name in ("campaigns/t0387/adapter.py", "campaigns/t0387/model.yml", "q1/trace_model.py"):
                series["bundle_adapter_sha256"][name] = fingerprint(tests / name)
        series["bundles"] = entries
        series["bundle_index_sha256"] = fingerprint(folder / "bundle-index.json")
        series["tasks"] = list(entries)
        args.task_names = list(entries)
        if getattr(args, "task_vm", False):
            policy = HERE.parents[1] / "tests/fixtures/terminal-task-users.json"
            users = json.loads(policy.read_bytes())["tasks"]
            if set(entries) - users.keys():
                raise ValueError("original task user has not been registered for this bundle")
            series["task_users"] = {name: users[name] for name in entries}
            series["task_users_sha256"] = fingerprint(policy)
            series["bundle_adapter_sha256"]["task_environment.py"] = fingerprint(HERE / "task_environment.py")
        write(folder / "logical-plans.json", plans)
    elif args.file_interface_v2:
        from q1.file_plan import file_plans
        from q1.terminalbench import CACHE, catalog
        tasks = catalog(CACHE)
        write(folder / "logical-plans.json", file_plans([tasks[name] for name in NAMES]))
    if args.file_interface_v2:
        series["interface"] = "file-interface-v2"
        series["adapter_sha256"] = {name: hashlib.sha256((HERE / name).read_bytes()).hexdigest()
                                    for name in ("bench.py", "replay.py", "terminal_tasks.py")}
    write(folder / "series.json", series)
    return series


def verify_file_rounds(path, folder, series):
    """Match CLI replies and forwarded bytes to the exact task plan independently of timing."""
    from q1.linux_wire import provider_rounds
    from q1.model_wire import logical_round
    plans = json.loads((folder / "logical-plans.json").read_bytes())
    from shell_continuation import verify_controls
    expected_controls = Counter()
    seen = Counter()
    for raw in sorted((path / "guest/raw").glob("*.json")):
        for row in json.loads(raw.read_bytes())["sessions"]:
            plan = plans[row["task"]]
            steps = row.get("file_rounds", [])
            controls = verify_controls(row, plan)
            for control in controls:
                expected_controls[(row["session"],json.dumps(control,sort_keys=True))] += 1
            if (row.get("model_calls") != len(plan["rounds"]) + len(controls) or len(steps) != len(plan["rounds"])
                    or not row.get("completed")):
                raise ValueError("incomplete CLI logical sequence for "+row["task"])
            for i, receipt in enumerate(provider_rounds(steps)):
                step = logical_round(plan, i)
                if type(receipt.get("logical_round")) is not int or any(receipt.get(k) != value for k,value in step.items()):
                    raise ValueError("CLI logical response differs from "+row["task"])
                digest = receipt["wire_sha256"]
                if len(bytes.fromhex(digest)) != 32:
                    raise ValueError("invalid encoded CLI response digest")
                seen[(step["script_sha256"],i,digest)] += 1
    if not seen:
        raise ValueError("missing CLI file-delivery receipts")
    logs = sorted((path / "guest/cells").glob("*/delay.jsonl"))
    if logs or series["mode"] in ("uniform", "recorded"):
        received = Counter()
        received_controls = Counter()
        logs = logs or [folder / (path.name + "-model") / "delay.jsonl"]
        for raw in (line for log in logs for line in log.read_text().splitlines()):
            receipt = json.loads(raw)
            if receipt["status"] != "complete":
                continue  # timed_calls independently validates every transport attempt.
            if "shell_control" in receipt:
                if ("logical_round" in receipt or any(receipt["target_ns"])
                        or receipt["origin_sha256"] != receipt["forwarded_sha256"]):
                    raise ValueError("native control incorrectly consumed a logical reply")
                received_controls[(receipt["session"],json.dumps(receipt["shell_control"],sort_keys=True))] += 1
                continue
            i = receipt["logical_round"]
            step = logical_round(plans[receipt["task"]],i)
            if series["mode"] == "recorded":
                from q1.recorded_timing import verify
                pair = plans[receipt["task"]]["recorded_ns"][i]
                verify(receipt, pair)
                end = pair[1]
            else:
                end = 0 if series["mode"] == "none" else 40_000_000 + 5_000_000 * step["logical_tokens"]
            if (any(receipt.get(k) != v for k,v in step.items())
                    or receipt["target_ns"][-1] != end
                    or receipt["origin_sha256"] != receipt["forwarded_sha256"]):
                raise ValueError("forwarded logical delay or bytes differ from the CLI receipt")
            received[(step["script_sha256"],i,receipt["forwarded_sha256"])] += 1
        if received != seen or received_controls != expected_controls:
            raise ValueError("CLI and delay proxy encoded different responses")
    return sum(seen.values())


def grade(folder, series):
    from terminal_bundles import captured, fingerprint
    if "bundles" in series:
        index = folder / "bundle-index.json"
        if (fingerprint(index) != series["bundle_index_sha256"]
                or json.loads(index.read_bytes()) != series["bundles"]):
            raise ValueError("saved task registration changed")
    formal = defaultdict(list)
    for result in series["rounds"]:
        path = folder / result["directory"]
        if not (path / "guest/host-qemu.json").is_file() or not (path / "guest/environment.json").is_file():
            result["grading"] = "missing guest recording"
            write(folder / "series.json", series)
            continue
        if "captured_sha256" in result:
            hashes = result["captured_sha256"]
            if captured(path, providers=any(k.endswith("/provider.json") for k in hashes)) != hashes:
                raise ValueError("captured guest receipt or answer changed before grading")
        result["export_rc"] = export(path / "guest", path, bundle_index=folder / "bundle-index.json"
                                     if "bundles" in series else None)
        summary = json.loads((path / "summary.json").read_bytes())
        result["original_checks"] = summary["original_checks"]
        with (path / "sessions.csv").open() as source:
            rows = list(csv.DictReader(source))
        result["reference_mismatches"] = sum(r["matches_checked_answer"] == "False" for r in rows)
        result["missing_submissions"] = sum(not r["answer_sha256"] for r in rows)
        result["passed_after_recheck"] = sum(r["first_passed"] == "True" or r["recheck_passed"] == "True"
                                            for r in rows)
        result["unstable_checks"] = sum(int(r["unstable_check_count"] or 0) for r in rows)
        result["fixed_path_complete"] = summary["complete"] and result.get("execution_complete", True)
        result["attempts"] = len(rows)
        if series.get("interface") == "file-interface-v2":
            try:
                result["file_rounds_verified"] = verify_file_rounds(path, folder, series)
            except (KeyError, TypeError, OSError, ValueError) as exc:
                result["file_round_error"] = str(exc)
            result["fixed_path_complete"] = bool(result["fixed_path_complete"] and result.get("file_rounds_verified")
                and not result["reference_mismatches"] and not result["missing_submissions"]
                and all(r["first_passed"] == "True" for r in rows))
        if not result["warmup"]:
            for batch in summary["batches"]:
                dims = tuple(batch[k] for k in ("requested", "cli", "interpreter", "scheduler", "task"))
                formal[dims].append(batch)
        print(result["directory"], result["original_checks"], flush=True)
        write(folder / "series.json", series)
    fields = ("requested", "cli", "interpreter", "scheduler", "task", "rounds", "timed_rounds",
              "checked", "wall_median_ns", "wall_sd_ns", "wall_cv", "checked_per_s")
    with (folder / "formal.csv").open("w", newline="") as dest:
        writer = csv.DictWriter(dest, fields)
        writer.writeheader()
        for dims, batches in sorted(formal.items()):
            windows = [b["window_ns"] for b in batches if b["window_ns"]]
            checked = sum(b["checked"] for b in batches)
            sd = stdev(windows) if len(windows) > 1 else None
            writer.writerow(dict(zip(fields, dims), rounds=len(batches), timed_rounds=len(windows),
                                 checked=checked, wall_median_ns=median(windows) if windows else None,
                                 wall_sd_ns=sd, wall_cv=sd * len(windows) / sum(windows) if sd is not None else None,
                                 checked_per_s=checked * 1e9 / sum(windows) if windows else None))
    return len(series["rounds"]) == series["repeat"] + series["warmup"] and all(
               not r["collect_rc"] and r.get("fixed_path_complete")
               and r.get("wire_verified", series["mode"] == "none") for r in series["rounds"])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--memory-mib", type=int, help="guest RAM for each Linux configuration in MiB")
    p.add_argument("--delay", choices=("none", "uniform", "empirical", "both", "recorded"), default="none")
    p.add_argument("--task-vm", action="store_true", help="use the original task user in each isolated Q553 guest lane")
    p.add_argument("--codex-sync-shell", action="store_true", help="use the Q566 synchronous shell for registered task bundles")
    p.add_argument("--separate-shell-deadlines", action=argparse.BooleanOptionalAction, default=None,
                   help="follow live reference shells and apply registered job lifetimes to recorded terminal commands")
    p.add_argument("--timing", type=Path)
    p.add_argument("--repeat", type=int, default=3)
    p.add_argument("--warmup", type=int, default=1)
    p.add_argument("--seed", type=int, default=17)
    p.add_argument("--sessions", nargs="+", type=int, default=[1, 16, 128])
    p.add_argument("--cli", nargs="+", choices=("codex", "claude", "dsh"), default=["codex", "claude"])
    p.add_argument("--scheduler", nargs="+", choices=("off", "on"))
    p.add_argument("--interpreter", nargs="+", choices=("default", "resident"))
    p.add_argument("--idle-timeout", type=int, default=7200, help="maximum seconds without guest or logical model progress")
    p.add_argument("--trial-timeout", type=int, help="hard wall-clock limit in seconds for each guest arm")
    phase = p.add_mutually_exclusive_group()
    phase.add_argument("--collect-only", action="store_true", help="archive submissions for later grading")
    p.add_argument("--task-bundle", nargs=2, metavar=("DIRECTORY", "SHA256"), action="append", default=[])
    p.add_argument("--tool-volume", type=Path, action="append", default=[])
    phase.add_argument("--grade-only", action="store_true", help="grade saved rounds from this directory")
    p.add_argument("--file-interface-v2", action="store_true", help="use the common Q354 logical file delivery script")
    args = p.parse_args()
    select_deployment(p, args)
    if args.separate_shell_deadlines is None:
        args.separate_shell_deadlines = bool(args.task_bundle)
    if args.separate_shell_deadlines and not args.task_bundle and not args.grade_only:
        p.error("--separate-shell-deadlines requires a registered bundle")
    if args.codex_sync_shell and not args.task_bundle and not args.grade_only:
        p.error("--codex-sync-shell requires a registered bundle")
    if args.task_vm and not args.task_bundle and not args.grade_only:
        p.error("--task-vm requires a registered Terminal-Bench bundle")
    if args.memory_mib is not None and args.memory_mib < 512:
        p.error("--memory-mib must be at least 512")
    args.task_names = list(NAMES)
    if args.task_bundle:
        args.file_interface_v2 = True
    if args.file_interface_v2 and args.delay == "empirical":
        p.error("file-interface-v2 supports none and uniform logical schedules")
    if ((args.delay == "empirical") != bool(args.timing) or args.repeat < 1 or args.warmup < 0
            or args.idle_timeout < 1 or (args.trial_timeout is not None and args.trial_timeout < 1) or any(w < 1 or w > 128 for w in args.sessions)):
        p.error("invalid timing source, repetition count, timeout or cohort width")
    root = args.out.resolve()
    modes = ["none", "uniform"] if args.delay == "both" else [args.delay]
    folders = {mode: root / mode if len(modes) > 1 else root for mode in modes}
    if args.grade_only:
        series = {mode: json.loads((folder / "series.json").read_bytes()) for mode, folder in folders.items()}
    else:
        series = {mode: new_series(args, folder, mode) for mode, folder in folders.items()}
        for epoch in range(-args.warmup, args.repeat):
            name = f"warmup-{epoch+args.warmup+1}" if epoch < 0 else f"round-{epoch+1}"
            for mode in (modes if (epoch + args.warmup) % 2 == 0 else reversed(modes)):
                result = capture(args, folders[mode], name, mode)
                result.update(warmup=epoch < 0)
                series[mode]["rounds"].append(result)
                write(folders[mode] / "series.json", series[mode])
                print(mode, name, result, flush=True)
                raw = folders[mode] / name / "guest/raw"
                if result["collect_rc"] and not any(raw.glob("*.json")):
                    raise SystemExit(f"guest collected no sessions; see {folders[mode] / name / 'guest/command.log'}")
    if args.collect_only:
        return int(any(r["collect_rc"] or not r["wire_verified"] or r.get("execution_complete") is False
                       for s in series.values() for r in s["rounds"]))
    # Keep every original checker outside the timed windows of both policies.
    return int(not all([grade(folders[mode], series[mode]) for mode in modes]))


if __name__ == "__main__":
    raise SystemExit(main())
