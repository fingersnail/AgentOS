"""Compare declared scenario outcomes and actual serial/host observations under concurrency."""
from concurrent.futures import ThreadPoolExecutor
import csv
import os
from pathlib import Path
import subprocess

from bench_m6 import ROOT, LIMITS, assess, command, distribution, read, save

MODES = ("single", "parallel", "overlap-a", "overlap-b")


def allowed(baseline, name, mode):
    if name in baseline["always_pass"]:
        return {"PASS"}
    history = baseline["exceptions"].get(name)
    if not history:
        return {"PASS"}
    pair = {"single": 0, "parallel": 2, "overlap-a": 4, "overlap-b": 4}[mode]
    return {"PASS", *history[pair:pair+2]}


def signature(row):
    return [(t["seed"], t.get("failure"), t["events"]) for t in row.get("trials", [])]


def trial_quality(trial):
    missing = dict(status="unknown", observed={}, exceeded={}, unavailable=["host snapshot"])
    if not trial.get("before") or not trial.get("after"):
        return missing
    guests = trial["guests"]
    samples = [assess(trial["before"], trial["after"], g["stats"], g["cpus"], LIMITS) for g in guests]
    if len(guests) < trial["boots"] or not samples:
        samples.append(assess(trial["before"], trial["after"], None, 0 if trial["host"] else 1, LIMITS))
    exceeded = {k: v for s in samples for k, v in s["exceeded"].items()}
    unavailable = sorted({k for s in samples for k in s["unavailable"]})
    return dict(status="disturbed" if exceeded else "unknown" if unavailable else "clean",
                exceeded=exceeded, unavailable=unavailable)


def compare(item, cases, raw, baseline):
    issues = {}
    matrix = {}
    missing = []
    for name in sorted(cases):
        rows = {mode: raw.get(mode, {}).get(name, {"status": "UNRUN"}) for mode in MODES}
        first = rows["single"]
        reasons = []
        timing = {}
        for mode, row in rows.items():
            status = row["status"]
            seconds = float(row["seconds"]) if "seconds" in row else None
            delta = seconds - float(first["seconds"]) if seconds is not None and "seconds" in first else None
            timing[mode] = dict(status=status, seconds=seconds, delta_from_single_s=delta, repro=row.get("repro"))
            if status == "UNRUN":
                missing.append(name + "/" + mode)
                continue
            if name.startswith("linux-") and status != "PASS":
                reasons.append(f"{mode}: Linux compatibility {status}")
            optional = (name == "q2-trace-wakes" and not os.environ.get("Q1_WAKE_TRACE")
                        and row.get("detail", "").startswith("set Q1_WAKE_TRACE"))
            if not (status == "SKIP" and optional) and status not in allowed(baseline, name, mode):
                reasons.append(f"{mode}: {status} outside D17 baseline")
            if mode != "single":
                if status != first["status"]:
                    reasons.append(f"{mode}: {status} vs single {first['status']}")
                elif status == "SKIP" and row.get("detail") != first.get("detail"):
                    reasons.append(f"{mode}: different skip reason")
                elif signature(row) != signature(first):
                    reasons.append(f"{mode}: different key lines, counts or failure point")
            if status == "PASS" and (not row.get("trials") or any(not t["events"] for t in row["trials"])):
                missing.append(name + "/" + mode + ": no key output observed")
            for trial in row.get("trials", []):
                item.sample(f"{mode}/{name}/seed={trial['seed']}", trial, trial_quality(trial))
            item.metrics[f"{name}.{mode}.seconds"] = distribution([t["seconds"] for t in row.get("trials", [])])
        matrix[name] = timing
        if reasons:
            issues[name] = dict(reasons=reasons, repro=first.get("repro"), observations={
                mode: signature(row) for mode, row in rows.items()})
    return matrix, issues, missing


def suite(item, args, elf):
    def revision():
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()

    commit = revision()
    listing = subprocess.check_output(["node", "tests/run-scenarios.mjs", "--list"], cwd=ROOT, text=True)
    cases = {line.split()[0] for line in listing.splitlines() if line.strip()}
    if not cases:
        raise ValueError("empty scenario catalogue")
    baseline = read(Path(__file__).with_name("m6-d17.json"))

    def run(mode):
        folder = item.path/mode
        return command(folder, ["node", "tests/run-scenarios.mjs", "--kernel", elf, "--seeds", args.suite_seeds,
            "--jobs", 1 if mode == "single" else args.jobs, "--report", folder/"scenarios.json"])

    receipts = {}
    for mode in MODES[:2]:
        receipts[mode] = run(mode)
    with ThreadPoolExecutor(max_workers=2) as pool:
        # Submit both processes before waiting for either result.
        active = {mode: pool.submit(run, mode) for mode in MODES[2:]}
        receipts.update({mode: future.result() for mode, future in active.items()})
    overlap = (min(receipts[m]["ended_ns"] for m in MODES[2:]) -
               max(receipts[m]["started_ns"] for m in MODES[2:]))/1e9
    if overlap <= 0 or revision() != commit:
        item.issue("suite runs did not overlap or the checkout revision changed")
    raw = {}
    for mode, receipt in receipts.items():
        path = item.path/mode/"scenarios.json"
        if path.is_file():
            report = read(path)
            if report.get("schema") == 1:
                raw[mode] = report["cases"]
        if set(raw.get(mode, {})) != cases:
            item.issue(f"{mode}: incomplete suite report", pending=True)
        statuses = [r["status"] for r in raw.get(mode, {}).values()]
        if statuses and receipt["returncode"] != int("FAIL" in statuses):
            item.issue(f"{mode}: exit {receipt['returncode']} disagrees with recorded outcomes")
        item.metrics[mode+".suite_seconds"] = distribution([receipt["seconds"]])
    matrix, issues, missing = compare(item, cases, raw, baseline)
    removed = sorted((set(baseline["always_pass"]) | baseline["exceptions"].keys()) - cases)
    if removed:
        item.issue("catalogue lacks D17 scenarios: " + ", ".join(removed))
    if issues:
        item.issue(f"{len(issues)} scenarios differ across modes, regress against D17 or fail Linux checks (differences.json)")
    if missing:
        item.issue(f"{len(missing)} missing outcomes or key observations (differences.json)", pending=True)
    item.details.update(commit=commit, baseline_kernel=baseline["kernel"], baseline_runner=baseline["runner"],
                        overlap_seconds=overlap, scenarios=len(cases), affected=sorted(issues), removed=removed,
                        missing=len(missing), suite_seconds={m: receipts[m]["seconds"] for m in MODES},
                        repro=f"python3 tests/bench.py m6 --item 5 --jobs {args.jobs} --suite-seeds {args.suite_seeds}")
    save(item.path/"differences.json", dict(repro=item.details["repro"], differences=issues, missing=missing, removed=removed))
    with (item.path/"matrix.csv").open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["scenario", "mode", "status", "seconds", "delta_from_single_s", "repro"])
        for name, modes in matrix.items():
            for mode, row in modes.items():
                writer.writerow([name, mode, *(row[k] for k in ("status", "seconds", "delta_from_single_s", "repro"))])
