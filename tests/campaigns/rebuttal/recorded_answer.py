"""Evidence common to replaying a recorded submission rejected by both original checkers."""

import json
from base64 import b64decode
from hashlib import sha256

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


def recording(bundle):
    bundle_sha = sha256((bundle / "bundle.json").read_bytes()).hexdigest()
    pack = validate(bundle, bundle_sha)
    plan = read(bundle / "blobs" / pack["script"], pack["script"])
    checks = plan["checks"]
    oracle = pack["oracle"][declaration(pack["task"])["checker"]["path"]]
    require(
        pack["provider_source"] == "recorded"
        and set(checks) == {"wagent", "linux"}
        and all(
            v["checker_ran"] is True
            and v["passed"] is False
            and v["status"] == 1
            and v["oracle_sha256"] == oracle
            for v in checks.values()
        ),
        "Original recording lacks both checker rejections",
    )
    paths = delivery_paths(pack, plan)
    artifacts = {
        p: v
        for p, v in plan["artifacts"].items()
        if any(p == d or p.startswith(d.rstrip("/") + "/") for d in paths)
    }
    require(artifacts, "Recording lacks declared delivery files")
    return (
        pack["task"],
        plan,
        {
            "bundle_sha256": bundle_sha,
            "script_sha256": plan["script_sha256"],
            "recorded_checks": checks,
            "oracle_sha256": oracle,
            "declared_artifacts": artifacts,
        },
    )


def rejected_checks(record, task, digest):
    """A fixed answer reference is optional. The recording is compared separately."""
    require(record["task"] == task and record["sha256"] == digest, "Different checker input")
    tag = record["attribution"]
    require(
        tag in ("answer_mismatch", "checker_rejected")
        or (tag == "reference_unavailable" and record.get("reference_equal") is None),
        "Unconfirmed rejection",
    )
    failures = []
    for stage in ("first", "recheck"):
        verdict = record.get(stage) or {}
        names = verdict.get("failed_checks")
        require(
            verdict.get("passed") is False
            and isinstance(names, list)
            and names
            and all(isinstance(name, str) and name for name in names),
            "Missing failing assertion",
        )
        failures.append(set(names))
    return failures


def verify_workspace(archive, artifacts):
    require(archive["format"] == FORMAT, "Unrecognized delivery format")
    files = [e for e in archive["entries"] if e["kind"] == "file"]
    require(
        len(files) == len(artifacts) and {e["path"] for e in files} == set(artifacts),
        "Different declared files",
    )
    for entry in files:
        expected = artifacts[entry["path"]]
        data = b64decode(entry["base64"], validate=True)
        require(
            len(data) == entry["length"] == expected["bytes"]
            and entry["mode"] == expected["mode"]
            and sha256(data).hexdigest() == expected["sha256"],
            "Delivery differs from the recording",
        )
