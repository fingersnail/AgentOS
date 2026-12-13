"""Verify a rejected model I/O pair against the same recording, without running a checker."""

import argparse
import json
from hashlib import sha256
from pathlib import Path

from campaigns.rebuttal.recorded_answer import (
    read,
    recording,
    rejected_checks,
    require,
    verify_workspace,
)


def lanes(rows, width):
    require(sorted(r["id"] for r in rows) == list(range(width)), "Incomplete or duplicate lanes")
    return sorted(rows, key=lambda r: r["id"])


def verify(root, bundle):
    task, plan, source = recording(bundle)
    (group,) = (root / "E6").glob("model-io-*")
    registered_task, size, _ = group.name.removeprefix("model-io-").rsplit("-", 2)
    width = int(size)
    require(registered_task == task and width > 0, "Unexpected model I/O registration")
    phase = read(group / "phase.json")
    require((phase["capture"], phase["grading"]) == ("sealed", "failed"), "Expected a scored failure")
    sealed = read(group / "capture-seal.json", phase["seal_sha256"])["files"]
    arms = {}
    submissions = {}
    failures = []
    for side in ("off", "on"):
        arm = group / "score-attempts" / str(phase["attempt"]) / "cell" / side
        receipt = read(arm / "receipt.json")
        require(
            receipt["experiment"] == "E6"
            and receipt["key"] == group.name
            and receipt["side"] == side
            and receipt["status"] == "failed"
            and not receipt.get("collector_error")
            and receipt["capture_exit_code"] == 0
            and receipt["exit_code"] == 1,
            "Expected a rejected grade",
        )
        evidence = receipt["evidence"]
        require("data/trial.json" in evidence, "Missing scored trial, verdicts are incomplete")
        capture_hash = sealed[f"{side}/data/capture.json"][1]
        require(evidence["data/capture.json"] == capture_hash, "Grade refers to another capture")
        capture = read(group / "raw" / side / "data/capture.json", capture_hash)
        trial_hash = evidence["data/trial.json"]
        trial = read(arm / "data/trial.json", trial_hash)
        require(
            all(
                item["bundle_sha256"] == source["bundle_sha256"]
                and item["script_sha256"] == plan["script_sha256"]
                for item in (capture, trial)
            ),
            "Capture or grade used another recording",
        )
        require(
            capture["status"] == "collected"
            and capture["actual_http"] == capture["expected_http"] == len(plan["rounds"]) * width,
            "Incomplete gateway work",
        )
        changed = []
        submissions[side] = []
        for original, row in zip(lanes(capture["rows"], width), lanes(trial["rows"], width)):
            digest = original["answer_sha256"]
            require(
                row["passed"] is False and row["after_recheck"] is False and row["answer_sha256"] == digest,
                "Lane lacks a confirmed rejection of the captured submission",
            )
            name = Path("data") / row["check_record"]
            path = (arm / name).resolve()
            require(path.is_relative_to((arm / "data/answers").resolve()), "Unexpected checker record")
            record = read(path, evidence[str(name)])
            first, again = rejected_checks(record, task, digest)
            require(row["unstable_check"] == (first != again), "Conflicting assertion sets")
            if first != again:
                changed.append({"lane": row["id"], "first": sorted(first), "recheck": sorted(again)})
            failures.extend((first, again))
            output = (path.parent / record["output"]).resolve()
            require(output.is_relative_to(path.parent), "Unexpected submission path")
            verify_workspace(read(output, digest), source["declared_artifacts"])
            submissions[side].append(digest)
        arms[side] = {
            "lanes": width,
            "passed": 0,
            "rejected_on_both_checks": width,
            "same_assertion_sets": width - len(changed),
            "changed_assertion_sets": changed,
            "trial_sha256": trial_hash,
            "receipt_sha256": sha256((arm / "receipt.json").read_bytes()).hexdigest(),
            "kernel": receipt["kernel_commit"],
            "collector": receipt["adapter_commit"],
        }
    common = sorted(set.intersection(*failures))
    require(
        submissions["on"] == submissions["off"] and common, "No common rejection across paired deliveries"
    )
    return dict(
        run_id=root.name,
        cell=group.name,
        **source,
        paired_identical=width,
        delivery_sha256=sorted(set(submissions["on"])),
        common_replay_failed_checks=common,
        arms=arms,
    )


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("run", type=Path)
    args.add_argument("bundle", type=Path)
    paths = args.parse_args()
    print(json.dumps(verify(paths.run, paths.bundle), sort_keys=True))
