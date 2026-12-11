"""Compare one checked gateway cohort to matching checked CLI cohorts in a graded Linux series."""
import argparse
from collections import Counter
import csv
import hashlib
import json
from pathlib import Path


def read(path):
    return json.loads(path.read_bytes())


def native_timing_failures(folder, run, timing_hashes):
    """Qualify only a complete collection with corroborated Q396 first-check failures."""
    if (not timing_hashes or run.get("collect_rc") != 0 or run.get("export_rc") != 0
            or not read(folder / "summary.json").get("complete")
            or run.get("reference_mismatches") != 0 or run.get("missing_submissions") != 0
            or run.get("passed_after_recheck") is None):
        return None
    from q1.grading import timing_digest

    with (folder / "sessions.csv").open() as source:
        rows = list(csv.DictReader(source))
    failed = [r for r in rows if r["first_passed"] != "True"]
    if len(rows) != run["attempts"] or not failed:
        return None
    passed_final = sum(r["first_passed"] == "True" or r.get("recheck_passed") == "True" for r in rows)
    if passed_final != run["passed_after_recheck"]:
        return None
    for row in failed:
        path = folder / row["check_record"]
        if row.get("recheck_passed") != "True":
            proof = read(path)
            if ((proof.get("recheck") or {}).get("passed") is not False
                    or not (path.parent / "checker-window.json").is_file()):
                return None
        if (row["first_passed"] != "False" or row["answer_sha256"] not in timing_hashes
                or timing_digest(path) != row["answer_sha256"]):
            return None
    return Counter((r["requested"], r["cli"], r["scheduler"], r["interpreter"], r["batch_task"])
                   for r in failed)


def compare(guest, linux, *, round_number=None, gateway_receipt=None, timing_hashes=()):
    gateway = gateway_receipt if gateway_receipt is not None else read(guest / "file-interface-v2.json")
    series = read(linux / "series.json")
    if gateway.get("version") != "file-interface-v2" or series.get("interface") != "file-interface-v2":
        raise ValueError("both runs must have file-interface-v2 receipts")
    plans = read(guest / "logical-plans.json")
    native_plans = read(linux / "logical-plans.json")
    if any(p != native_plans.get(n) for n,p in plans.items()):
        raise ValueError("the two runs used different plans")
    tasks = {}
    gw_order = []
    for session in gateway["sessions"]:
        name = session["task"]
        plan = plans[name]
        targets = [0 if series["mode"] == "none" else 40_000_000 + ((size+3)//4)*5_000_000
                   for size in plan["logical_bytes"]]
        if session["targets_ns"] != targets or session["calls"] != len(targets):
            raise ValueError("gateway rounds or delay differ for "+name)
        row = dict(calls=session["calls"], file_sha256=session["file"]["sha256"],
                   script_sha256=plan["sha256"], logical_delay_ns=targets)
        if name == "log-summary":
            native = plan["linux"][1]
            isa = plan["guest"][1][0][1][1]
            row.update(guest_source_sha256=hashlib.sha256(isa.encode()).hexdigest(),
                       linux_source_sha256=hashlib.sha256(native.encode()).hexdigest())
        if tasks.setdefault(name,row) != row:
            raise ValueError("inconsistent gateway deliveries for "+name)
        gw_order.append(name)
    cohorts = []
    for run in series["rounds"]:
        if run["warmup"] or (round_number is not None and run["directory"] != f"round-{round_number}"):
            continue
        failed = Counter()
        if not run.get("fixed_path_complete"):
            failed = native_timing_failures(linux / run["directory"], run, timing_hashes)
        if failed is None or not run.get("file_rounds_verified"):
            raise ValueError("Linux round has incomplete file checks: "+run["directory"])
        for path in sorted((linux / run["directory"] / "guest/raw").glob("*.json")):
            batch = read(path)
            if batch["requested"] != len(gw_order):
                continue
            rows = sorted(batch["sessions"], key=lambda r: r["session"])
            if ([row["session"] for row in rows] != list(range(len(gw_order)))
                    or [row["task"] for row in rows] != gw_order):
                continue
            for row in rows:
                expected = tasks[row["task"]]
                if (row["model_calls"] != expected["calls"]
                        or row["original_check"]["sha256"] != expected["file_sha256"]
                        or any(s["script_sha256"] != expected["script_sha256"] for s in row["file_rounds"])):
                    raise ValueError("CLI and gateway differ for "+row["task"])
            key = tuple(str(batch[k]) for k in ("requested", "cli", "scheduler", "interpreter", "task"))
            cohorts.append(dict(round=run["directory"], batch=batch["name"], sessions=len(rows),
                                checker_timing=failed[key]))
    if not cohorts:
        raise ValueError("no matching checked Linux cohort")
    return dict(interface=gateway["version"], model_delay=series["mode"], guest_sessions=len(gw_order),
                guest_adapter_sha256=gateway["adapter_sha256"], linux_adapters_sha256=series["adapter_sha256"],
                tasks=tasks, linux_cohorts=cohorts)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("guest", type=Path, help="single gateway trial directory")
    parser.add_argument("linux", type=Path, help="Linux series directory for the same delay")
    args = parser.parse_args()
    print(json.dumps(compare(args.guest,args.linux),ensure_ascii=False,indent=2))
