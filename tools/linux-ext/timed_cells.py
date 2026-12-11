"""Boot one clean Linux VM per measured cohort and join host and guest receipts by lane."""
import itertools
import json
from pathlib import Path
import subprocess
import sys

import terminal_tasks
from q1.metrics import interval_union

HERE = Path(__file__).resolve().parent


def cells(args):
    result = [(size, cli, policy, mode, label)
              for size, cli, policy, mode in itertools.product(args.sessions, args.cli, args.scheduler, args.interpreter)
              for label, _ in terminal_tasks.batches(args.task, size, args.mixed, args.seed)]
    offset = args.rotation % len(result)
    return result[offset:] + result[:offset]


def join_sessions(data, providers):
    if (len(providers) != data["requested"]
            or sorted(row["session"] for row in data["sessions"]) != list(range(data["requested"]))):
        raise ValueError("guest and provider lane identities differ from requested workload")
    for row in data["sessions"]:
        provider = providers[row["session"]]
        if "bash_results" in provider:
            row.update(bash_results=provider["bash_results"], client_control_requests=provider["client_control_requests"])
        if not row.get("completed"):
            continue
        arrived, released = provider["first_model_request_ns"], provider["cohort_release_ns"]
        spans = [dict(start_ns=a, end_ns=b) for a,b in provider["spans"]]
        rounds = provider.get("file_rounds")
        expected_calls = len(rounds) if rounds else 3
        if (provider["errors"] or len(spans) != provider["calls"] or len(provider["sent"]) != expected_calls
                or arrived is None or released < arrived or not spans):
            row.update(completed=False, passed=False, error="missing or inconsistent host provider receipt")
            continue
        # The two guest timestamps are never subtracted from host timestamps.
        wait = interval_union(spans, min(s["start_ns"] for s in spans), max(s["end_ns"] for s in spans))
        rendezvous = released - arrived
        model = wait - rendezvous
        if not 0 < model <= row["wall_ns"] or rendezvous > row["wall_ns"] - model:
            row.update(completed=False, passed=False, error="provider durations exceed guest CLI lifetime")
            continue
        if rounds:
            controls = provider.get("shell_controls", [])
            if (len(rounds) + len(controls) != len(spans) or len(controls) != provider["polls"]
                    or len(rounds) != row["checked_steps"] + 1):
                row.update(completed=False, passed=False, error="file plan and executed tool steps disagree")
                continue
            row["file_rounds"] = rounds
            row["shell_controls"] = controls
            row["shell_terminals"] = provider.get("shell_terminals", [])
        client_controls = provider.get("client_control_requests", 0)
        if "bash_results" in provider:
            results = provider["bash_results"]
            if len(results) != row["checked_steps"]:
                row.update(completed=False, passed=False, error="native bash results differ from executed steps")
                continue
        row.update(model_wait_ns=model, other_ns=row["wall_ns"]-model, model_calls=provider["calls"],
                   model_requests=len(spans) + client_controls, first_model_request_ns=arrived, cohort_release_ns=released,
                   rendezvous_ns=rendezvous, model_clock="host", fixed_tools=provider["tools"],
                   pending_tool_polls=provider["polls"])


def collect(args, common):
    guest = args.out / "guest"
    raw = guest / "raw"
    raw.mkdir(parents=True)
    host, boots, commands, rc = {}, {}, [], 0
    ordered = cells(args)
    for size, cli, policy, mode, label in ordered:
        name = f"{size}-{cli}-{policy}-{mode}-{label}"
        cell = guest / "cells" / name
        tasks = args.task if label == terminal_tasks.MIX else [label]
        cmd = [sys.executable, "-B", str(HERE / "guest.py"), "--out", str(cell), "--smp", "8",
               "--memory-mib", str(args.memory_mib), "--timeout", str(args.timeout), "--",
               "/bin/sh", "/m7/tools/linux-ext/check-guest.sh", "cohort", "--timed-cell",
               "--sessions", str(size), "--cli", cli, "--task", *tasks, "--scheduler", policy,
               "--interpreter", mode, "--trial-timeout", str(args.trial_timeout), "--seed", str(args.seed),
               "--delay", args.delay]
        if args.arm_timeout is not None:
            cmd[cmd.index("--"):cmd.index("--")] = ["--arm-timeout", str(args.arm_timeout)]
        if getattr(args, "bundle_index", None):
            cmd[cmd.index("--"):cmd.index("--")] = ["--bundle-index", str(args.bundle_index)]
            cmd.append("--bundle-tasks")
        if getattr(args, "task_vm", False):
            cmd.append("--task-vm")
        if args.file_interface_v2:
            cmd.append("--file-interface-v2")
        if args.mixed:
            cmd.append("--mixed")
        if args.timing:
            cmd.extend(["--timing", str(args.timing.resolve())])
        completed = subprocess.run(cmd)
        commands.append(dict(name=name, returncode=completed.returncode, command=cmd))
        rc = rc or completed.returncode
        if not (cell / "raw" / (name + ".json")).exists():
            continue
        data = json.loads((cell / "raw" / (name + ".json")).read_bytes())
        join_sessions(data, json.loads((cell / "provider.json").read_bytes()))
        env = json.loads((cell / "environment.json").read_bytes())
        boot = env["boot_id"]
        if boot in boots.values() or env["vcpus"] != 8:
            raise ValueError("timed cohort did not boot a fresh eight-vCPU guest")
        boots[name] = boot
        data["boot_id"] = boot
        (raw / (name + ".json")).write_text(json.dumps(data) + "\n")
        host.update(json.loads((cell / "host-qemu.json").read_bytes())["trials"])
    (guest / "host-qemu.json").write_text(json.dumps(dict(trials=host, sample_period_ns=10_000_000), indent=2) + "\n")
    (guest / "environment.json").write_text(json.dumps(dict(
        vcpus=8, boot_ids=boots, arguments=common, task_seed=17, cells=commands, rotation=args.rotation,
        guest_memory_mib=args.memory_mib, measurement="fresh-vm-per-batch"), indent=2) + "\n")
    if args.collect_only or not boots:
        return rc or int(len(boots) != len(ordered))
    from cohort_export import export
    return max(int(bool(rc)), export(guest, args.out))
