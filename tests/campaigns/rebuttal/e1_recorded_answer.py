"""Verify an E1 scored rejection against the original recording and the sealed deliveries."""
import argparse
from base64 import b64decode
from hashlib import sha256
from itertools import product
import json
from pathlib import Path

from q1.bundle_task import delivery_paths
from q1.replay_bundle import validate
from q1.task_protocol import declaration
from q1.workspace_archive import FORMAT


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def read(path, digest=None):
    body = path.read_bytes()
    if digest is not None:
        require(sha256(body).hexdigest() == digest, f"Changed receipt: {path}")
    return json.loads(body)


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
        require(arm["requested"] == width and identity in variants and identity not in seen,
                "Unexpected or duplicated Linux arm")
        seen.add(identity)
        yield path.stem, arm["sessions"]
    require(seen == variants, "Incomplete Linux configuration set")


def verify(root, bundle):
    bundle_sha = sha256((bundle / "bundle.json").read_bytes()).hexdigest()
    pack = validate(bundle, bundle_sha)
    task = pack["task"]
    group, = (root / "E1").glob(task + "-A-*")
    width = int(group.name.rsplit("-", 4)[2])
    plan = read(bundle / "blobs" / pack["script"], pack["script"])
    checks = plan["checks"]
    oracle = pack["oracle"][declaration(task)["checker"]["path"]]
    require(pack["provider_source"] == "recorded" and set(checks) == {"wagent", "linux"}
            and all(v["checker_ran"] and v["passed"] is False and v["status"] == 1 and v["oracle_sha256"] == oracle
                    for v in checks.values()), "Original recording lacks both checker rejections")
    paths = delivery_paths(pack, plan)
    artifacts = {p: v for p, v in plan["artifacts"].items() if any(p == d or p.startswith(d.rstrip("/") + "/") for d in paths)}
    require(artifacts, "Recording lacks declared delivery files")
    phase = read(group / "phase.json")
    require((phase["capture"], phase["grading"]) == ("sealed", "failed"), "Expected a sealed, scored failure")
    captured = read(group / "capture-seal.json", phase["seal_sha256"])["files"]
    score = group / "score-attempts" / str(phase["attempt"]) / "cell/pair"
    receipt = read(score / "receipt.json")
    require(receipt["experiment"] == "E1" and receipt["key"] == group.name and receipt["status"] == "failed"
            and receipt["capture_exit_code"] == 0 and receipt["exit_code"] == 1 and not receipt["collector_error"],
            "Expected a successful collection and a rejected grade")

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
        require(digest == file["sha256"] == record["sha256"] and record["task"] == task
                and record["attribution"] in ("answer_mismatch", "checker_rejected"),
                "Checker did not reject the captured submission")
        for verdict in (record["first"], record["recheck"]):
            require(verdict["passed"] is False and verdict["failed_checks"], "Missing failing assertion")
            failure_sets.append(set(verdict["failed_checks"]))
        if digest not in workspace_digests:
            archive = json.loads(body)
            require(archive["format"] == FORMAT, "Unrecognized delivery format")
            files = [e for e in archive["entries"] if e["kind"] == "file"]
            require(len(files) == len(artifacts) and {e["path"] for e in files} == set(artifacts), "Different declared files")
            for entry in files:
                expected = artifacts[entry["path"]]
                data = b64decode(entry["base64"], validate=True)
                require(len(data) == entry["length"] == expected["bytes"] and entry["mode"] == expected["mode"]
                        and sha256(data).hexdigest() == expected["sha256"], "Delivery differs from the recording")
            workspace_digests.add(digest)
        return digest

    gateway = sealed("gateway/capture.json")
    require(gateway["status"] == "collected" and gateway["bundle_sha256"] == bundle_sha
            and gateway["script_sha256"] == plan["script_sha256"]
            and gateway["actual_http"] == gateway["expected_http"] == len(plan["rounds"]) * width, "Incomplete gateway work")
    outputs = sealed("gateway/gateway-outputs.json")
    require(sorted(r["id"] for r in outputs) == list(range(width)), "Missing gateway lanes")
    gateway_files = {r["id"]: submission(r["file"], f"gateway/answers/{r['id']:04d}-{task}/check.json") for r in outputs}
    series = scored("linux/series.json")
    require(series["bundles"][task]["sha256"] == bundle_sha and series["sessions"] == [width]
            and series["repeat"] == 1 and series["warmup"] == 0, "Linux series registration differs")
    trial, = series["rounds"]
    variants = set(product(("claude", "codex"), ("off", "on"), ("default", "resident")))
    require(trial["wire_verified"] and trial["collect_rc"] == 0 and trial["missing_submissions"] == 0
            and trial["file_rounds_verified"] == width * len(variants) * len(plan["rounds"]), "Incomplete Linux work")
    directory = "linux/" + trial["directory"]
    logical_rounds = list(range(len(plan["rounds"])))
    for name, rows in linux_arms(captured, sealed, directory, width, variants):
        require(sorted(r["session"] for r in rows) == list(range(width)), "Missing Linux lanes")
        for row in rows:
            lane = row["session"]
            require(row["task"] == task and row.get("completed") is True
                    and [turn["logical_round"] for turn in row["file_rounds"]] == logical_rounds,
                    "Incomplete Linux lane")
            require(submission(row["original_check"], f"{directory}/checks/{name}/{lane}/check.json") == gateway_files[lane],
                    "Linux and gateway workspace envelopes differ")
    common = sorted(set.intersection(*failure_sets))
    require(common, "No common failing assertion across the scored deliveries and rechecks")
    return dict(run_id=root.name, cell=group.name, bundle_sha256=bundle_sha, script_sha256=plan["script_sha256"],
                recorded_checks=checks, oracle_sha256=oracle, declared_artifacts=artifacts, paired_identical=len(variants) * width,
                delivery_sha256=sorted(workspace_digests), common_replay_failed_checks=common)


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("run", type=Path)
    args.add_argument("bundle", type=Path)
    paths = args.parse_args()
    print(json.dumps(verify(paths.run, paths.bundle), sort_keys=True))
