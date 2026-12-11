"""Export checked Linux guest batches and measured host QEMU windows using schema version 1."""

import argparse
import base64
import csv
import fcntl
import hashlib
import itertools
import json
import os
from pathlib import Path
import sys
import tempfile
from summary import distribution, read
import terminal_tasks


DIMENSIONS = ("requested", "cli", "scheduler", "interpreter", "task")
DURATIONS = ("wall_ns", "model_wait_ns", "other_ns")
LATENCIES = (*DURATIONS, "rendezvous_ns")
SESSION_FIELDS = (
    "session",
    "batch_task",
    "passed",
    "first_passed",
    "recheck_passed",
    "answer_sha256",
    "matches_checked_answer",
    "check_record",
    "attribution",
    "unstable_check_count",
    "error",
    "policy",
    "checked_steps",
    "started_ns",
    "finished_ns",
    "cli_spawn_ns",
    "cli_exit_ns",
    *DURATIONS,
    "cli_cpu_ns",
    "cli_peak_rss_bytes",
    "peak_processes",
    "peak_threads",
    "rss_samples",
    "worker_cpu_ns",
    "client_control_requests",
    "pending_tool_polls",
    "model_requests",
    "model_calls",
    "rendezvous_ns",
    "first_model_request_ns",
    "cohort_release_ns",
)
GUEST_FIELDS = (
    "window_ns",
    "guest_cpu_ns",
    "guest_initial_bytes",
    "guest_peak_bytes",
    "wake_samples",
    "wake_mean_ns",
    "wake_p50_upper_ns",
    "wake_p99_upper_ns",
    "futex_wakes",
    "empty_wakes",
    "migrations",
)
BATCH_FIELDS = (
    *DIMENSIONS,
    "checked",
    "failed",
    "observed_concurrency",
    "common_overlap_ns",
    "checked_per_s",
    *(name[:-3] + "_" + q + "_ns" for name in LATENCIES for q in ("p50", "p99")),
    *GUEST_FIELDS,
    "observer_cpu_ns",
    "scheduler_bpf_ns",
    "host_cpu_ns", "host_window_ns", "host_initial_rss_bytes", "host_peak_rss_growth_bytes",
    "host_peak_rss_bytes",
    "host_samples",
    "host_load1_start",
    "host_load1_end",
)


def archive_checks(data, out, seed):
    """Preserve exact guest outputs and run a failed original checker once on the host."""
    for row in data["sessions"]:
        original = row.get("original_check")
        if original is None:  # Older recordings or a failure before the checker.
            continue
        first = row["first_passed"] = original["first_passed"]
        digest = row["answer_sha256"] = original["sha256"]
        if digest is not None:
            payload = base64.b64decode(original["base64"], validate=True)
            if hashlib.sha256(payload).hexdigest() != digest:
                raise ValueError("guest answer hash differs from its bytes")
            answers = out / "answers"
            answers.mkdir(exist_ok=True)
            path = answers / digest
            if not path.exists() or path.read_bytes() != payload:
                stage = path.with_suffix(".tmp")
                stage.write_bytes(payload)
                stage.replace(path)
        if first:
            continue
        directory = out / "rechecks" / data["name"]
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / f"{row['session']}.json"
        if not path.exists():
            sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests"))
            from q1.tasks import check, instances, read_output
            task = instances(seed)[0][data["task"]]
            with tempfile.TemporaryDirectory() as tmp:
                if digest is not None:
                    (Path(tmp) / task.output).write_bytes(payload)
                passed, detail = check(task, read_output(task, tmp))
            record = dict(sha256=digest, first_detail=original["first_detail"], passed=passed, detail=detail)
            staging = path.with_suffix(".tmp")
            staging.write_text(json.dumps(record) + "\n")
            staging.replace(path)
        record = read(path)
        if record["sha256"] != digest:
            raise ValueError("recheck answer changed")
        row["recheck_passed"] = record["passed"]


def overlaps(sessions, requested):
    """CLI intervals start after spawn and end when wait4 first observes exit."""
    spans = [(s["cli_spawn_ns"], s["cli_exit_ns"]) for s in sessions if "cli_spawn_ns" in s]
    events = []
    for start, end in spans:
        if start >= end:
            raise ValueError("invalid CLI lifetime")
        events.extend(((start, 1), (end, -1)))
    count = peak = 0
    for _, delta in sorted(events):  # End before start at identical timestamps.
        count += delta
        peak = max(peak, count)
    common = None
    if len(spans) == requested:
        common = max(0, min(end for _, end in spans) - max(start for start, _ in spans))
    return peak, common


def requested_matrix(arguments):
    p = argparse.ArgumentParser(add_help=False)
    for field in ("sessions", "cli", "scheduler", "interpreter", "task"):
        p.add_argument("--" + field, required=True, nargs="+", type=int if field == "sessions" else str)
    p.add_argument("--mixed", action="store_true")
    p.add_argument("--seed", type=int, default=17)
    args, _ = p.parse_known_args(arguments)
    for size in args.sessions:
        names = [label for label, _ in terminal_tasks.batches(args.task, size, args.mixed, args.seed)]
        yield from itertools.product([size], args.cli, args.scheduler, args.interpreter, names)


def summarize(data, dimensions, host):
    name = data["name"]
    if tuple(data[k] for k in DIMENSIONS) != dimensions:
        raise ValueError(f"{name}: matrix dimensions differ")
    width = dimensions[0]
    sessions = data["sessions"]
    if sorted(row["session"] for row in sessions) != list(range(width)):
        raise ValueError(f"{name}: missing or duplicate session")
    timed = (data.get("guest") or {}).get("measurement") == "host-window"
    checked = [s for s in sessions if s["passed"]]
    if len({s["cohort_release_ns"] for s in checked}) > 1:
        raise ValueError(f"{name}: clients did not share the same release")
    for row in checked:
        if (
            row["policy"] != (7 if data["scheduler"] == "on" else 0)
            or row["checked_steps"] != (len(row["file_rounds"]) - 1 if "file_rounds" in row else 2)
            or row["wall_ns"] != row["finished_ns"] - row["started_ns"]
            or row["wall_ns"] != row["other_ns"] + row["model_wait_ns"]
            or not 0 < row["model_wait_ns"] <= row["wall_ns"]
            or not 0 <= row["rendezvous_ns"] <= row["other_ns"]
            or row["rendezvous_ns"] != row["cohort_release_ns"] - row["first_model_request_ns"]
            or (not timed and not row["cli_spawn_ns"] <= row["first_model_request_ns"]
                <= row["cohort_release_ns"] <= row["cli_exit_ns"])
            or row["model_requests"] < (len(row["file_rounds"]) if "file_rounds" in row else 3)
            or not row["started_ns"] <= row["cli_spawn_ns"] < row["cli_exit_ns"] <= row["finished_ns"]
            or (not timed and min(row[k] for k in ("peak_processes", "peak_threads", "rss_samples", "cli_peak_rss_bytes")) < 1)
        ):
            raise ValueError(f"{name}, session {row['session']}: inconsistent task or resource measurement")
    peak, common = overlaps(sessions, width)
    result = dict(zip(DIMENSIONS, dimensions))
    result.update(
        checked=len(checked),
        failed=width - len(checked),
        observed_concurrency=peak,
        common_overlap_ns=common,
    )
    for field in LATENCIES:
        values = [s[field] for s in checked]
        if values:
            percentiles = distribution(values)
            result[field[:-3] + "_p50_ns"] = round(percentiles["p50"])
            result[field[:-3] + "_p99_ns"] = percentiles["p99"]
    guest = data["guest"]
    if guest:
        if timed and checked and data["scheduler"] == "on" and not (
                guest["scheduler_observing"] and guest["scheduler_decisions"] > 0):
            raise ValueError(f"{name}: requested scheduler did not dispatch measured CLI work")
        if guest["window_ns"] <= 0:
            raise ValueError(f"{name}: empty guest workload window")
        if not timed and ((checked and (guest["wake_samples"] <= 0 or guest["guest_cpu_ns"] <= 0))
                or guest["guest_peak_bytes"] < guest["guest_initial_bytes"]
                or len(guest["wake_histogram"]) != 32 or sum(guest["wake_histogram"]) != guest["wake_samples"]
                or guest["empty_wakes"] > guest["futex_wakes"]):
            raise ValueError(f"{name}: inconsistent diagnostic counters")
        result.update((key, guest.get(key)) for key in GUEST_FIELDS)
        for field in ("observer_cpu_ns", "scheduler_bpf_ns"):
            result[field] = guest.get(field)
        result["checked_per_s"] = len(checked) * 1e9 / guest["window_ns"]
        if (
            not host
            or host["samples"] <= 0
            or host["peak_rss_bytes"] <= 0
            or (checked and host["user_ns"] + host["system_ns"] <= 0)
        ):
            raise ValueError(f"{name}: missing host QEMU window")
        result.update(
            host_window_ns=host.get("wall_ns"), host_initial_rss_bytes=host.get("initial_rss_bytes"),
            host_peak_rss_growth_bytes=host.get("peak_rss_growth_bytes"),
            host_cpu_ns=host["user_ns"] + host["system_ns"],
            host_peak_rss_bytes=host["peak_rss_bytes"],
            host_samples=host["samples"],
            host_load1_start=host.get("load1_start"),
            host_load1_end=host.get("load1_end"),
        )
    elif checked or host:
        raise ValueError(f"{name}: missing guest window")
    return result, sessions, guest.get("wake_histogram") if guest else None


def export(guest, out, *, bundle_index=None):
    out.mkdir(parents=True, exist_ok=True)
    with (out / ".export.lock").open("a") as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        return export_locked(guest, out, bundle_index=bundle_index)


def export_locked(guest, out, *, bundle_index=None):
    environment = read(guest / "environment.json")
    if not (environment.get("boot_id") or environment.get("boot_ids")) or environment["vcpus"] != 8:
        raise ValueError("expected one eight-vCPU boot")
    host = read(guest / "host-qemu.json")
    batches, sessions, missing = [], [], []
    expected = set()
    recordings, terminal = [], []
    for dims in requested_matrix(environment["arguments"]):
        name = "-".join(map(str, dims))
        expected.add(name)
        path = guest / "raw" / (name + ".json")
        if not path.exists():
            missing.append(name)
            continue
        data = read(path)
        if data["name"] != name:
            raise ValueError(f"{path}: wrong batch name")
        recordings.append((dims, data))
        if bundle_index or data["task"] == terminal_tasks.MIX or data["task"] in terminal_tasks.NAMES:
            terminal.append(data)
        else:
            archive_checks(data, out, environment["task_seed"])
    if {p.stem for p in (guest / "raw").glob("*.json")} - expected or set(host["trials"]) - expected:
        raise ValueError("unexpected batch in guest or host records")
    if terminal:
        from terminal_grade import grade_batches
        if bundle_index:
            from contextlib import ExitStack
            from q1.bundle_task import checked_task
            with ExitStack() as stack:
                supplied = {}
                for name, entry in read(bundle_index).items():
                    sha = entry["sha256"]
                    task, _ = stack.enter_context(checked_task(bundle_index.parent / "bundles" / sha, sha,
                                                  Path(entry["volume"]) if entry["volume"] else None))
                    if task.name != name:
                        raise ValueError("registered bundle task changed")
                    task.workspace_metadata = entry.get("workspace_metadata", False)
                    supplied[name] = task
                grade_batches(terminal, out, supplied)
        else:
            grade_batches(terminal, out)
    for dims, data in recordings:
        row, records, histogram = summarize(data, dims, host["trials"].get(data["name"]))
        batches.append({**dict.fromkeys(BATCH_FIELDS), **row, "wake_histogram": histogram})
        identity = dict(zip(DIMENSIONS, dims))
        sessions.extend({**identity, "batch_task": data["task"], **record} for record in records)
    complete = not missing and all(
        not b["failed"] and b["observed_concurrency"] == b["requested"] for b in batches
    )
    services = {p.stem[8:]: read(p) for p in sorted(guest.glob("service-*.json"))}
    accepted = {(s["task"], s["answer_sha256"]) for s in sessions if s.get("first_passed") is True}
    for s in sessions:
        if s.get("first_passed") is False and s.get("answer_sha256") and "check_record" not in s:
            s["matches_checked_answer"] = (s["task"], s["answer_sha256"]) in accepted
    report = dict(
        schema="agent-os.linux-cli-cohort.v1",
        complete=complete,
        environment=environment,
        host_sample_period_ns=host["sample_period_ns"],
        services=services,
        missing_batches=missing,
        original_checks=dict(first_passed=sum(s.get("first_passed") is True for s in sessions),
                             first_failed=sum(s.get("first_passed") is False for s in sessions),
                             rechecked=sum("recheck_passed" in s for s in sessions),
                             recheck_passed=sum(s.get("recheck_passed") is True for s in sessions)),
        batches=batches,
    )
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        stage = Path(tmp)
        for file, fields, rows in (
            ("batches.csv", BATCH_FIELDS, batches),
            ("sessions.csv", (*DIMENSIONS, *SESSION_FIELDS), sessions),
        ):
            with (stage / file).open("w", newline="") as f:
                writer = csv.DictWriter(f, fields, extrasaction="ignore")
                writer.writeheader()
                writer.writerows(rows)
        (stage / "summary.json").write_text(json.dumps(report, allow_nan=False, indent=2) + "\n")
        for name in ("batches.csv", "sessions.csv", "summary.json"):
            os.replace(stage / name, out / name)
    print(
        f"{len(batches)} batches, {sum(b['checked'] for b in batches)}/{len(sessions)} sessions checked; "
        f"missing batches: {len(missing)}, complete={complete}"
    )
    return 0 if complete else 1


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--guest", required=True, type=Path)
    p.add_argument("--out", required=True, type=Path)
    args = p.parse_args()
    raise SystemExit(export(args.guest, args.out))
