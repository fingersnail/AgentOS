"""Recompute receiver checks and wake intervals from immutable trace inputs and wake records."""
import argparse
import hashlib
import json
from pathlib import Path

from benchmarks.core import csv_file
from q1.metrics import percentile
from q1.trace import check_wakes
from q1.wake_timing import wake_summary

FIELDS = ("batch", "run", "status", "host", "old_expected", "expected", "verified", "external_planned",
          "external_verified", "observed", "missed", "duplicate", "wrong", "unexpected", "invalid_wakes",
          "old_raw_p99_ns", "raw_p99_ns", "owner_queue_p50_ns", "owner_queue_p99_ns", "system_wake_p50_ns",
          "system_wake_p99_ns", "wake_samples", "wake_split_samples", "preserved_checks", "input_sha256", "wakes_sha256")


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def recompute(folder, inputs=()):
    manifest = json.loads((folder/"run.json").read_bytes())
    plans = {}
    saved = [p for p in folder.glob("*.json") if "input" in p.name or "toolcap" in p.name]
    for p in [*saved, *inputs]:
        raw = p.read_bytes()
        plans[digest(raw)] = json.loads(raw)
    for trial in manifest["trials"]:
        dest = folder/trial["directory"]
        row = dict(batch=folder.parent.name, run=dest.name, status=trial["status"],
                   host=trial.get("interference"), input_sha256=trial.get("workload_sha256"))
        if trial["status"] != "MEASURED":
            yield row
            continue
        plan = plans.get(row["input_sha256"])
        if plan is None:
            raise ValueError(f"{dest}: no input matching workload_sha256 in {folder}")
        raw = (dest/"wakes.jsonl").read_bytes()
        wakes = [json.loads(line) for line in raw.splitlines() if line.strip()]
        old = json.loads((dest/"wake-check.json").read_bytes())
        score = check_wakes(plan, wakes)
        old_fields = ("planned_turns","observed","missed","duplicate","wrong","unexpected","invalid_wakes",
                      "differences","unknown_senders")
        row.update({key: score[key] for key in FIELDS if key in score})
        row.update(wake_summary(wakes), wakes_sha256=digest(raw), external_planned=score["excluded_turns"],
                   old_expected=old["expected"], old_raw_p99_ns=trial.get("wake_p99_ns"),
                   raw_p99_ns=percentile([r["elapsed_ns"] for r in wakes], .99),
                   preserved_checks=all(old[k] == json.loads(json.dumps(score[k])) for k in old_fields))
        yield row


def main(argv):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory", type=Path, help="run directory or paper raw/trace root")
    p.add_argument("--input", type=Path, action="append", default=[], help="additional preconverted plan to match by SHA-256")
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args(argv)
    folders = [args.directory] if (args.directory/"run.json").is_file() else [
        f.parent for f in sorted(args.directory.glob("*/q1-trace-final/run.json"))]
    if not folders:
        p.error("no recorded trace runs")
    rows = [r for folder in folders for r in recompute(folder, args.input)]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    csv_file(args.out, FIELDS, rows)
    failed = sum(not r["preserved_checks"] or r["old_raw_p99_ns"] != r["raw_p99_ns"] or
                 r["expected"] != r["verified"] or r["external_planned"] != r["external_verified"] or
                 any(r[k] for k in ("missed","duplicate","wrong","unexpected"))
                 for r in rows if r["status"] == "MEASURED")
    print(f"{len(rows)} recorded trials, {failed} check differences: {args.out}")
    return int(bool(failed))
