"""D70 reference-check population and inclusion rules for Terminal-Bench 1."""
from collections import Counter
import argparse
import csv
import json
import os
from pathlib import Path
import re

from .selection_reasons import EXCLUDED, SELECTED
from .task_protocol import EXTENDED, declaration
from .terminalbench import CACHE, COMMIT, read_index

GUEST_MEMORY_MIB = 4096
REPLAY_EVIDENCE = Path(os.environ.get("AGENT_OS_REPLAY_EVIDENCE", Path(__file__).resolve().parents[1])).resolve()
COHORT = REPLAY_EVIDENCE / "fixtures/t0324/recording-cohort.json"
BATCH2 = COHORT.with_name("recording-batch2.json")
RULES = (
    ("offline", "Task inputs, tools and the original checker are available offline."),
    ("device", "No GPU, graphics or audio device, or nested VM is required."),
    ("service", "The task can finish without a persistent service."),
    ("memory", "The task and its checker fit in the guest memory budget."),
    ("reference", "The original checker passes the same reference on both guests."),
)

# These entries can be counted from the pinned index without running an attack,
# starting a vulnerable service or sending a task to a model.
METADATA_ONLY = frozenset("""
    break-filter-js-from-html catch-me-if-you-can crack-7z-hash password-recovery
    privilege-escalation security-celery-redis-rce security-vulhub-minio
    spring-messaging-vul vul-flask vul-flink
""".split())


def population(cache):
    index = read_index(cache)
    names = SELECTED.keys() | EXCLUDED.keys()
    candidates = index["candidates"]
    previous_small_inputs = {name for name, size in candidates.items()
                             if size["files"] <= 4 and size["bytes"] <= 8192}
    if index["commit"] != COMMIT or len(names) != 178 or names != previous_small_inputs:
        raise ValueError("the pinned D70 population differs from the 178 named tasks")
    return {name: candidates[name] for name in sorted(names)}


def paired_references(rows):
    """Count a task once when both independent guest receipts justify admission."""
    by_task = {}
    for row in rows:
        name, side = row["task"], row["side"]
        pair = by_task.setdefault(name, {})
        if side not in ("linux", "wagent") or side in pair:
            raise ValueError(f"{name}: unexpected or duplicated guest {side}")
        if (row["commit"] != COMMIT or row["memory_mib"] != GUEST_MEMORY_MIB
                or row["passed"] is not True or row["status"] != 0 or row["qemu_status"] != 0
                or type(row["pytest_passed"]) is not int or row["pytest_passed"] < 1):
            raise ValueError(f"{name}/{side}: expected a successful original checker inside the guest")
        pair[side] = row
    for name, pair in by_task.items():
        if set(pair) != {"linux", "wagent"}:
            raise ValueError(f"{name}: missing guest receipt")
        left, right = pair["linux"], pair["wagent"]
        if name in EXTENDED or any("task_protocol" in r or "directory_sha256" in r for r in (left, right)):
            protocol = declaration(name)
            directories = left.get("directory_sha256", {})
            if (any(r.get("task_protocol") != protocol for r in (left, right))
                    or set(directories) != set(protocol["roots"]) or directories != right.get("directory_sha256")
                    or not all(isinstance(v, str) and re.fullmatch(r"[0-9a-f]{64}", v) for v in directories.values())):
                raise ValueError(f"{name}: guests differ in original entry or directory digests")
        paths = declaration(name)["checker"].get("paths")
        if paths:
            oracles = left.get("oracle_files_sha256", {})
            if (set(oracles) != set(paths) or right.get("oracle_files_sha256") != oracles
                    or not all(re.fullmatch(r"[0-9a-f]{64}", value) for value in oracles.values())):
                raise ValueError(f"{name}: guests differ in upstream checker files")
        digests = ["oracle_sha256", "reference_sha256", "verifier_sha256"]
        digests.extend(key for key in ("tool_volume_sha256", "snapshot_sha256", "file_modes_sha256")
                       if key in left or key in right)
        for key in digests:
            if not re.fullmatch(r"[0-9a-f]{64}", left.get(key) or "") or left[key] != right.get(key):
                raise ValueError(f"{name}: guests differ in {key}")
        if any("upstream_resources" in row or "offline_reference" in row for row in pair.values()):
            proof = left.get("offline_reference") or {}
            if (not left.get("upstream_resources") or left["upstream_resources"] != right.get("upstream_resources")
                    or proof != right.get("offline_reference") or proof.get("reference_sha256") != left["reference_sha256"]):
                raise ValueError(f"{name}: guests did not attest to the same upstream snapshot and reference")
        if left["pytest_passed"] != right["pytest_passed"]:
            raise ValueError(f"{name}: guest check counts differ")
    return set(by_task)


def audit(cache, results):
    names = set(population(cache))
    with (results / "capabilities.csv").open(newline="", encoding="utf-8") as table:
        ledger = list(csv.DictReader(table))
    if len(ledger) != len(names) or {r["task"] for r in ledger} != names:
        raise ValueError("capability ledger does not cover the pinned population exactly once")
    receipts = json.loads((results / "references.json").read_bytes())
    admitted = paired_references(receipts)
    passed_stages = {"通过", "预置上游快照后纳入"}
    if admitted != {r["task"] for r in ledger if r["stage"] in passed_stages} or admitted & METADATA_ONLY:
        raise ValueError("admission ledger disagrees with the paired references")
    cached = {r["task"] for r in receipts if r.get("upstream_resources")}
    if cached != {r["task"] for r in ledger if r["stage"] == "预置上游快照后纳入"}:
        raise ValueError("snapshot admission ledger disagrees with guest resource receipts")
    for row in ledger:
        if row["stage"] == "工具卷" and not row["checker_packages"]:
            raise ValueError(f"{row['task']}: missing the original checker's identified dependency")
    return dict(population=len(names), paired_tasks=sorted(admitted), stages=Counter(r["stage"] for r in ledger),
                coverage=Counter(r["category"] for r in ledger if r["task"] in admitted))


def task_cohort(task):
    first = approved_cohort()
    if any(row["task"] == task for row in first["tasks"]):
        return first
    return approved_cohort(BATCH2)


def approved_cohort(path=COHORT):
    """Check each frozen entry against the paired receipts, allowing later admissions to live separately."""
    cohort = json.loads(path.read_bytes())
    if cohort["status"] != "approved" or cohort["terminal_bench_commit"] != COMMIT:
        raise ValueError("expected an approved cohort for the pinned Terminal-Bench revision")
    if path == BATCH2:
        from hashlib import sha256
        data = path.with_name("references-batch2.json").read_bytes()
        if sha256(data).hexdigest() != cohort["references_sha256"]:
            raise ValueError("supplementary reference receipts changed")
        first = json.loads(COHORT.read_bytes())
        if (cohort["call_limits"] != first["call_limits"] or cohort["max_calls_per_trial"] != 85
                or cohort["recording_cpus"] != first["recording_cpus"]
                or {r["task"] for r in first["tasks"]} & {r["task"] for r in cohort["tasks"]}):
            raise ValueError("supplementary cohort overlaps or changes its approved budget")
    else:
        data = (COHORT.parent / "references.json").read_bytes()
    rows = json.loads(data)
    passed = paired_references(rows)
    references = {r["task"]: r for r in rows if r["side"] == "linux"}
    names = set()
    for entry in cohort["tasks"]:
        name = entry["task"]
        if name in names or name not in passed or name in METADATA_ONLY:
            raise ValueError(f"invalid or duplicate recording task: {name}")
        ref = references[name]
        if (entry["checks_per_guest"] != ref["pytest_passed"]
                or entry["requires_upstream_snapshot"] != bool(ref.get("upstream_resources"))
                or any(entry[k] != ref.get(k) for k in ("oracle_sha256", "reference_sha256", "tool_volume_sha256"))):
            raise ValueError(f"{name}: cohort differs from paired original-checker receipts")
        names.add(name)
    if len(names) != cohort["included"] or sum(r["checks_per_guest"] for r in cohort["tasks"]) != cohort["checks_per_guest"]:
        raise ValueError("cohort counts differ from its entries")
    return cohort


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=CACHE)
    parser.add_argument("--results", type=Path, default=Path(__file__).resolve().parents[1] / "results/t0324")
    args = parser.parse_args()
    print(json.dumps(audit(args.cache, args.results), indent=2, ensure_ascii=False))
