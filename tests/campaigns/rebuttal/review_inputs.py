"""Prepare the M11 recording starts and reconcile input availability without running a guest."""

import argparse
from collections import Counter
import csv
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

TESTS = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(TESTS))
from campaigns.rebuttal.freeze import IDENTITY, identify
from campaigns.rebuttal.inputs import native_receipt
from q1.campaign_inputs import native_file
from q1.eligibility import COHORT, paired_references, task_cohort
from q1.file_plan import canonical
from q1.input_qualification import WITHDRAWN
from q1.record_kit import freeze_runtime, read, write_start
from q1.reference_volume import digest
from q1.replay_bundle import validate
from q1.stage_terminal import qualified_tasks, registered_points
from q1.task_protocol import declaration
from q1.terminalbench import COMMIT


def reference_checks():
    result = {}
    for path in (COHORT.with_name("references.json"), COHORT.with_name("references-batch2.json")):
        rows = read(path)
        accepted = paired_references(rows)
        file_sha = digest(path)
        for row in rows:
            if row["task"] in accepted:
                evidence = result.setdefault(row["task"], dict(file=str(path.relative_to(TESTS.parent)),
                                                               sha256=file_sha, sides={}))
                evidence["sides"][row["side"]] = dict(row_sha256=hashlib.sha256(canonical(row)).hexdigest(),
                    benchmark_commit=row["commit"], oracle_sha256=row["oracle_sha256"], passed=row["passed"])
    return result


def coverage(roster):
    inventory = roster / "inventory.json"
    points, _ = registered_points(inventory, {"modes": ["A", "B"], "sources": ["recorded", "reference_solution"]},
                                  False, current_inputs=True, allow_pending=True)
    decisions = read(roster / "decisions.json")
    if set(decisions) != qualified_tasks():
        raise ValueError("C5 decisions do not cover the registered task population")
    by_task = {task: {} for task in decisions}
    for task, source, mode, bundle, sha, _ in points:
        by_task[task][mode] = (source, bundle, sha)
    rows = []
    references = reference_checks()
    original, receipts = {}, {}
    for task, decision in sorted(decisions.items()):
        modes = by_task[task]
        if not modes:
            if task not in WITHDRAWN or decision["status"] != "missing-qualified-input" or decision.get("modes"):
                raise ValueError(f"{task}: missing input and decision disagree")
            rows.append(dict(task=task, mode_a="awaiting-recording", mode_b="awaiting-mode-a",
                             reason=WITHDRAWN[task][2]))
            continue
        source, folder, sha = modes["A"]
        if (decision["status"] != "ready" or decision["source"] != source or decision["mode_a_sha256"] != sha
                or decision["modes"] != {m: p[2] for m, p in modes.items()}):
            raise ValueError(f"{task}: selected bundles differ from the C5 decision")
        pack = read(folder / "bundle.json")
        script = read(folder / "blobs" / pack["script"])
        script_sha = script["script_sha256"]
        oracle = pack["oracle"][declaration(task)["checker"]["path"]]
        if source == "reference_solution":
            original[task] = references[task]
        else:
            original[task] = dict(script_blob_sha256=pack["script"], sides=script.get("checks", {}))
        if any(side["oracle_sha256"] != oracle for side in original[task]["sides"].values()):
            raise ValueError(f"{task}: original checker evidence differs from the selected input")
        candidates = [c for c in decision["candidates"] if c["bundle_sha256"] == sha and c["source"] == source
                      and c["script_sha256"] == script_sha and not c.get("excluded")]
        if not candidates:
            raise ValueError(f"{task}: no decision for the selected Mode A bytes")
        row = dict(task=task, mode_a="ready", mode_b="ready", source=source,
                   script_sha256=script_sha, a_sha256=sha)
        if "B" in modes:
            row["b_sha256"] = modes["B"][2]
        else:
            native = native_file(task, script_sha, source == "recorded")
            if native and read(native).get("mode_b", True):
                raise ValueError(f"{task}: an available native registration is missing from the inventory")
            row.update(mode_b="no-corresponding-mode-b", reason=decision["mode_b_reason"])
        for candidate in candidates:
            if candidate.get("acceptance"):
                path = Path(candidate["acceptance"])
                if digest(path) != candidate["acceptance_sha256"]:
                    raise ValueError(f"{task}: changed native qualification receipt")
                reg = native_receipt(path, task, row["b_sha256"], script_sha)
                receipts[task] = dict(path=str(path), sha256=digest(path), kernel_commit=reg["kernel_commit"],
                                      registration_sha256=digest(path.with_name("registration.json")))
        rows.append(row)
    return rows, original, receipts


def counts(rows):
    tasks = qualified_tasks()
    if len(rows) != len(tasks) or {r["task"] for r in rows} != tasks:
        raise ValueError("input coverage must have exactly one row per registered task")
    return {mode: dict(total=len(tasks), status=dict(Counter(r[mode] for r in rows)),
                       ready_by_source=dict(Counter(r["source"] for r in rows if r[mode] == "ready")))
            for mode in ("mode_a", "mode_b")}


def write_tables(folder, review, campaign=None, review_dir=None):
    if campaign:
        for key in (*IDENTITY, "kernel_build_sha256", "inventory_sha256"):
            if review[key] != campaign[key]:
                raise ValueError(f"campaign and reviewed input identities differ: {key}")
        for name, key in (("inventory.json", "inventory_sha256"), ("decisions.json", "decisions_sha256"),
                          ("kernel-build.json", "kernel_build_sha256")):
            if digest(review_dir / name) != review[key]:
                raise ValueError(f"review receipt differs: {name}")
        decisions = read(review_dir / "decisions.json")
        registered = sorted((r["task"], r["source"], mode, r["sha256"])
                            for r in read(review_dir / "inventory.json") for mode in r["modes"])
        selected = []
        for row in review["tasks"]:
            task = row["task"]
            expected = decisions[task].get("modes", {})
            for mode in ("a", "b"):
                status = row["mode_" + mode]
                sha = row.get(mode + "_sha256")
                if sha != expected.get(mode.upper()) or (status == "ready") != bool(sha):
                    raise ValueError(f"{task}: coverage differs from the C5 {mode.upper()} decision")
                if sha:
                    selected.append((task, row["source"], mode.upper(), sha))
            if not row.get("b_sha256"):
                pending = "no-corresponding-mode-b" if row.get("a_sha256") else "awaiting-mode-a"
                if row["mode_b"] != pending:
                    raise ValueError(f"{task}: incorrect missing Mode B classification")
            accepted = {c["acceptance_sha256"] for c in decisions[task]["candidates"]
                        if c["bundle_sha256"] == row.get("a_sha256") and c.get("acceptance")}
            receipt = review["native_qualifications"].get(task, {})
            if accepted != ({receipt["sha256"]} if receipt else set()):
                raise ValueError(f"{task}: plotted native qualification differs from the selected input receipt")
        if sorted(selected) != registered:
            raise ValueError("coverage differs from the campaign's registered bundle inventory")
    totals = counts(review["tasks"])
    if totals != review["denominators"]:
        raise ValueError("input denominator differs from the per-task checklist")
    with (folder / "input-coverage.csv").open("w", newline="") as stream:
        writer = csv.DictWriter(stream, ["task", "mode_a", "mode_b", "source", "script_sha256",
                                         "a_sha256", "b_sha256", "reason", "b_first_check_sha256", "b_check_commit"])
        writer.writeheader()
        for row in review["tasks"]:
            evidence = review["native_qualifications"].get(row["task"], {})
            writer.writerow(dict(row, b_first_check_sha256=evidence.get("sha256"), b_check_commit=evidence.get("kernel_commit")))
    record = {key: review[key] for key in (*IDENTITY, "kernel_build_sha256", "inventory_sha256",
                                          "decisions_sha256", "roster_commit", "preparation_commit")}
    if campaign:
        record["campaign_adapter_commit"] = campaign["adapter_commit"]
        record["deployment"] = campaign["deployment"]
    record["review_sha256"] = hashlib.sha256(canonical(review)).hexdigest()
    (folder / "input-denominators.json").write_bytes(canonical(dict(**record, modes=totals)))
    if campaign:
        with (folder / "TABLES.md").open("a") as stream:
            stream.write("\n### Terminal input availability\n\n| Mode | Ready inputs | Registered tasks |\n|---|---:|---:|\n")
            for mode, result in totals.items():
                stream.write(f"| {mode[-1].upper()} | {result['status'].get('ready', 0)} | {result['total']} |\n")


def historical_start(stage, task, old, assets, volume_dir, historical_bundles):
    sha = old["bundle_sha256"]
    folder = historical_bundles / sha if historical_bundles else Path(old["bundle"]).parent
    pack = validate(folder, sha)
    script = read(folder / "blobs" / pack["script"])
    old_script, old_tape, reason = WITHDRAWN[task]
    entry, = (e for e in task_cohort(task)["tasks"] if e["task"] == task)
    if (pack["task"] != task or pack["provider_source"] != "recorded" or pack["script"] != old["script_blob_sha256"]
            or (script["script_sha256"], script["calls_sha256"]) != (old_script, old_tape)
            or old["checks"] != script["checks"] or set(old["checks"]) != {"linux", "wagent"}
            or pack["oracle"][declaration(task)["checker"]["path"]] != entry["oracle_sha256"]
            or pack["tool_volume_sha256"] != entry["tool_volume_sha256"]):
        raise ValueError(f"{task}: withdrawn receipt, bundle and approved checker differ")
    pin = entry["tool_volume_sha256"]
    volume = volume_dir / pin if pin else None
    if volume and digest(volume) != pin:
        raise ValueError(f"{task}: tool volume differs from its registration")
    target = Path("starts") / task
    write_start(stage / target, pack, folder, dict(**assets, volume=str(volume) if volume else None))
    return dict(start=str(target / "start.json"), start_sha256=digest(stage / target / "start.json"),
                withdrawn_bundle_sha256=sha, withdrawn_script_sha256=old_script, withdrawn_calls_sha256=old_tape,
                reason=reason, historical_checks=old["checks"])


def prepare(args):
    roster = args.roster.resolve(strict=True)
    out = args.out.resolve()
    if out.exists():
        raise FileExistsError(f"use a new review version: {out}")
    revision = roster / "adapter-commit"
    if not revision.is_file():
        revision = roster.parent / "adapter-commit"
    roster_commit = revision.read_text().strip()
    if not re.fullmatch("[0-9a-f]{40}", roster_commit):
        raise ValueError("missing the source inventory's adapter commit")
    manifest = args.images / "kernel-build.json"
    build = identify(args.images / "agent-kernel", args.images / "agent-probe-kernel", manifest)
    rows, original, receipts = coverage(roster)
    historical = read(args.withdrawn_checks)
    preparation = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=TESTS, text=True).strip()
    report = dict(schema=1, **build, kernel_build_sha256=digest(manifest), benchmark_commit=COMMIT,
                  roster_commit=roster_commit, preparation_commit=preparation, inventory=str(roster / "inventory.json"),
                  inventory_sha256=digest(roster / "inventory.json"), decisions_sha256=digest(roster / "decisions.json"),
                  population_sha256=digest(TESTS / "fixtures/t0337/tasks.csv"), tasks=rows, denominators=counts(rows),
                  withdrawn_checks=str(args.withdrawn_checks.resolve()), withdrawn_checks_sha256=digest(args.withdrawn_checks),
                  original_checks=original, native_qualifications=receipts, starts={})
    out.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=out.parent) as tmp:
        stage = Path(tmp) / "review"
        stage.mkdir(mode=0o700)
        for path in (roster / "inventory.json", roster / "decisions.json", manifest):
            shutil.copyfile(path, stage / path.name)
        runtime = freeze_runtime(stage / "runtime")
        toolbox = {f: digest(args.toolbox / f) for f in ("linux-tools.json", "linux-tools.pack")}
        assets = dict(**runtime, **build, toolbox=toolbox, preparation_commit=preparation)
        for task in sorted(WITHDRAWN):
            report["starts"][task] = historical_start(stage, task, historical[task], assets,
                                                     args.volume_dir.resolve(), args.historical_bundles)
        write_tables(stage, report)
        (stage / "review.json").write_bytes(canonical(report))
        stage.rename(out)
    print(out / "review.json", report["denominators"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("roster", "images", "toolbox", "volume-dir", "withdrawn-checks", "out"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--historical-bundles", type=Path, help="relocated withdrawn bundle directories named by digest")
    prepare(parser.parse_args())
