"""Verify an E1 scored rejection against the original recording and the sealed deliveries."""

import argparse
import json
from base64 import b64decode
from hashlib import sha256
from itertools import product
from pathlib import Path

from campaigns.rebuttal.recorded_answer import (
    read,
    recording,
    rejected_checks,
    require,
    verify_workspace,
)


def linux_arms(captured, sealed, directory, width, variants):
    # Multi-lane runs name their file "terminal-mix". The sealed record owns
    # the configuration identity and the per-lane task names.
    seen = set()
    raw_dir = Path("pair/data") / directory / "guest/raw"
    for key in captured:
        path = Path(key)
        if path.parent != raw_dir or path.suffix != ".json":
            continue
        arm = sealed(str(path.relative_to("pair/data")))
        identity = arm["cli"], arm["scheduler"], arm["interpreter"]
        require(
            arm["requested"] == width and identity in variants and identity not in seen,
            "Unexpected or duplicated Linux arm",
        )
        seen.add(identity)
        yield path.stem, arm["sessions"]
    require(seen == variants, "Incomplete Linux configuration set")


def verify(root, bundle):
    task, plan, source = recording(bundle)
    (group,) = (root / "E1").glob(task + "-A-*")
    width = int(group.name.rsplit("-", 4)[2])
    phase = read(group / "phase.json")
    require((phase["capture"], phase["grading"]) == ("sealed", "failed"), "Expected a sealed, scored failure")
    captured = read(group / "capture-seal.json", phase["seal_sha256"])["files"]
    score = group / "score-attempts" / str(phase["attempt"]) / "cell/pair"
    receipt = read(score / "receipt.json")
    require(
        receipt["experiment"] == "E1"
        and receipt["key"] == group.name
        and receipt["status"] == "failed"
        and receipt["capture_exit_code"] == 0
        and receipt["exit_code"] == 1
        and not receipt["collector_error"],
        "Expected a successful collection and a rejected grade",
    )

    def sealed(name):
        name = "pair/data/" + name
        return read(group / "raw" / name, captured[name][1])

    def scored(name):
        name = "data/" + name
        return read(score / name, receipt["evidence"][name])

    workspace_digests, failure_sets = set(), []

    def submission(file, check_path):
        body = b64decode(file["base64"], validate=True)
        digest = sha256(body).hexdigest()
        record = scored(check_path)
        require(digest == file["sha256"], "Different captured delivery")
        failure_sets.extend(rejected_checks(record, task, digest))
        if digest not in workspace_digests:
            verify_workspace(json.loads(body), source["declared_artifacts"])
            workspace_digests.add(digest)
        return digest

    gateway = sealed("gateway/capture.json")
    require(
        gateway["status"] == "collected"
        and gateway["bundle_sha256"] == source["bundle_sha256"]
        and gateway["script_sha256"] == plan["script_sha256"]
        and gateway["actual_http"] == gateway["expected_http"] == len(plan["rounds"]) * width,
        "Incomplete gateway work",
    )
    outputs = sealed("gateway/gateway-outputs.json")
    require(sorted(r["id"] for r in outputs) == list(range(width)), "Missing gateway lanes")
    gateway_files = {
        r["id"]: submission(r["file"], f"gateway/answers/{r['id']:04d}-{task}/check.json") for r in outputs
    }
    series = scored("linux/series.json")
    require(
        series["bundles"][task]["sha256"] == source["bundle_sha256"]
        and series["sessions"] == [width]
        and series["repeat"] == 1
        and series["warmup"] == 0,
        "Linux series registration differs",
    )
    (trial,) = series["rounds"]
    variants = set(product(("claude", "codex"), ("off", "on"), ("default", "resident")))
    require(
        trial["wire_verified"]
        and trial["collect_rc"] == 0
        and trial["missing_submissions"] == 0
        and trial["file_rounds_verified"] == width * len(variants) * len(plan["rounds"]),
        "Incomplete Linux work",
    )
    directory = "linux/" + trial["directory"]
    logical_rounds = list(range(len(plan["rounds"])))
    for name, rows in linux_arms(captured, sealed, directory, width, variants):
        require(sorted(r["session"] for r in rows) == list(range(width)), "Missing Linux lanes")
        for row in rows:
            lane = row["session"]
            require(
                row["task"] == task
                and row.get("completed") is True
                and [turn["logical_round"] for turn in row["file_rounds"]] == logical_rounds,
                "Incomplete Linux lane",
            )
            require(
                submission(row["original_check"], f"{directory}/checks/{name}/{lane}/check.json")
                == gateway_files[lane],
                "Linux and gateway workspace envelopes differ",
            )
    common = sorted(set.intersection(*failure_sets))
    require(common, "No common failing assertion across the scored deliveries and rechecks")
    return dict(
        run_id=root.name,
        cell=group.name,
        **source,
        paired_identical=len(variants) * width,
        delivery_sha256=sorted(workspace_digests),
        common_replay_failed_checks=common,
    )


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("run", type=Path)
    args.add_argument("bundle", type=Path)
    paths = args.parse_args()
    print(json.dumps(verify(paths.run, paths.bundle), sort_keys=True))
