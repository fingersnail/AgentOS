"""Grade either participant's delivered workspace in the same offline Linux image."""
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import tempfile
from contextlib import closing
from types import SimpleNamespace

from benchmarks.artifacts import digest_file
from q1.row_archive import read_rows
from q1.bundle_task import checked_task
from q1.reference_guests import assessment, submitted_files
from q1.reference_snapshot import write_contents
from q1.workspace_archive import restore

from .checker_vm import run


def image_identity(image):
    names = ("grade-boot/kernel", "grade-boot/initrd", "grade-job/system.tar", "grade-job/check.sh")
    files = {name: digest_file(image / name) for name in names}
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def restore_submission(data, spec, task, root):
    expected = spec["submission_sha256"]
    if spec["quality_side"] == "linux":
        files, sha, layout = submitted_files(data / "submission", data / "submission-layout.json", task.workspace_roots)
        if sha != expected:
            raise ValueError("Linux workspace differs from the recorded submission")
        write_contents(root, files, layout)
        for name, mode in layout["files"].items():
            (root / name[1:]).chmod(mode)
        for name in sorted(layout["directories"], key=lambda n: len(Path(n).parts), reverse=True):
            (root / name[1:]).chmod(layout["directories"][name])
    elif spec["quality_side"] == "wagent":
        row, = read_rows(data / "gateway-outputs.json")
        artifact = row["file"]
        raw = base64.b64decode(artifact["base64"], validate=True)
        if (row["id"] != 0 or artifact["path"] != "app/" + task.output or artifact["format"] != "workspace-v2"
                or artifact["bytes"] != len(raw) or artifact["sha256"] != expected
                or hashlib.sha256(raw).hexdigest() != expected):
            raise ValueError("gateway workspace differs from the delivered file")
        envelope = json.loads(raw)
        published = envelope["published_paths"]
        if not published or published != sorted(set(published)):
            raise ValueError("gateway did not identify its published workspace")
        initial = {name: (content, task.layout["files"][name]) for name, content in task.initial.items()}
        restore(root, envelope, set(published), initial, task.workspace_roots)
    else:
        raise ValueError("unknown quality participant")


def guest_grade(data, spec):
    volume = Path("/m7/volume.img")
    with checked_task(Path("/m7/bundle"), spec["bundle_sha256"], volume if volume.is_file() else None,
                      Path("/tmp/offline/cache")) as (task, _), tempfile.TemporaryDirectory() as tmp:
        bundle = json.loads(Path("/m7/bundle/bundle.json").read_bytes())
        if task.name != spec["task"] or spec["oracle_sha256"] not in bundle["oracle"].values():
            raise ValueError("checker bundle does not identify the participant's task")
        root = Path(tmp)
        restore_submission(data, spec, task, root)
        with (data / "stdout.log").open("w+b") as stdout, (data / "stderr.log").open("w+b") as stderr:
            passed, output = task.check_workspace(root, stdout, stderr)
        check = assessment(0 if passed else 1, output)
        check.update(spec)
        (data / "check.json").write_text(json.dumps(check, indent=2) + "\n")
        return int(not check["passed"])


def grade(args, out, task, side, sha, oracle_sha):
    """Mount only the delivered snapshot and the public checking inputs in the VM."""
    image_sha = image_identity(args.checker_image)
    expected = os.environ.get("REBUTTAL_CHECKER_SHA256", image_sha)
    if image_sha != expected:
        raise ValueError("quality checker image changed after registration")
    quality = dict(quality_side=side, task=task, submission_sha256=sha, oracle_sha256=oracle_sha,
                   checker_image_sha256=image_sha)
    if os.environ.get("REBUTTAL_PHASE") == "capture":
        return dict(state="pending", ran=False, passed=None, receipt_sha256=None,
                    oracle_sha256=oracle_sha, submission_sha256=sha, checker_image_sha256=image_sha)
    dest = out / "checks" / side
    dest.mkdir(parents=True)
    with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR")) as tmp:
        arm = Path(tmp)
        data = arm / "data"
        data.mkdir()
        if side == "linux":
            shutil.copytree(out / "submission", data / "submission", symlinks=True)
            shutil.copyfile(out / "submission-layout.json", data / "submission-layout.json")
        else:
            shutil.copyfile(out / "gateway-outputs.json", data / "gateway-outputs.json")
        vm = SimpleNamespace(arm=arm, bundle=args.bundle, bundle_sha=args.sha256, volume=args.tool_volume,
                             image=args.checker_image, kernel_sha=digest_file(args.kernel), width=1,
                             timeout=args.timeout, cache=args.cache)
        try:
            status = run(vm, quality=quality)
        finally:
            for file in (data / "check.json", data / "stdout.log", data / "stderr.log",
                         arm / "guest-exit", arm / "checker-serial.log", arm / "command.log",
                         arm / "grading-resource.json"):
                if file.is_file():
                    shutil.copyfile(file, dest / file.name)
    record = dest / "check.json"
    if not record.exists():
        raise ValueError(f"offline checker exited {status} without a verdict; see {dest}")
    check = json.loads(record.read_bytes())
    if any(check.get(k) != value for k, value in quality.items()) or (status == 0) != check["passed"]:
        raise ValueError("offline checker verdict and capture identity disagree")
    return dict(passed=check["passed"], ran=check["checker_ran"], receipt_sha256=digest_file(record),
                oracle_sha256=oracle_sha, checker_image_sha256=image_sha, submission_sha256=sha)


def score_submission(out, args, fixture):
    from benchmarks.artifacts import read_json, save_json
    file = out / "quality.json"
    result = read_json(file)
    original = result["original"]
    if (original.get("state") != "pending" or result["answer_sha256"] != original["submission_sha256"]
            or original["checker_image_sha256"] != image_identity(args.checker_image)):
        raise ValueError("E2 capture differs from the registered original check")
    result["original"] = grade(args, out, result["task"], result["side"], result["answer_sha256"], original["oracle_sha256"])
    save_json(file, result)
    return result["original"]["ran"] and (not fixture or result["original"]["passed"])


def pair_evidence(group, task, arms, image_sha, fixture, ledger=None):
    verdicts = {}
    for arm, command in arms:
        side = {"gateway": "wagent", "linux": "linux"}[arm]
        data = group / arm / "data"
        result = json.loads((data / "quality.json").read_bytes())
        source = data / "checks" / side / "check.json"
        check = json.loads(source.read_bytes())
        original = result["original"]
        expected = dict(quality_side=side, task=task, checker_image_sha256=image_sha,
                        bundle_sha256=command[command.index("--sha256") + 1],
                        submission_sha256=result["answer_sha256"], oracle_sha256=original["oracle_sha256"])
        if (result["side"] != side or result["task"] != task or not result["answer_sha256"]
                or result["provider"] != ("local-fixture" if fixture else "configured-provider")
                or result["provider_error"] or result["attempts"] < 1
                or any(check.get(k) != v for k, v in expected.items())
                or original["checker_image_sha256"] != image_sha
                or original["submission_sha256"] != result["answer_sha256"]
                or not check["checker_ran"] or not original["ran"]
                or original["passed"] != check["passed"] or (fixture and not check["passed"])
                or original["receipt_sha256"] != digest_file(source)
                or result["calls_sha256"] != digest_file(data / "transport/calls.json")):
            raise ValueError(f"{task}/{side}: quality verdict differs from the participant evidence")
        if fixture and ledger:
            with closing(sqlite3.connect(ledger.as_uri() + "?mode=ro", uri=True)) as db:
                count, = db.execute("SELECT count(*) FROM attempts WHERE task=? AND quality_side=?",
                                    (task, side)).fetchone()
            if count != result["attempts"]:
                raise ValueError(f"{task}/{side}: fixture ledger and recorded requests differ")
        verdicts[side] = dict(original, attempts=result["attempts"], provider=result["provider"],
                              bundle_sha256=expected["bundle_sha256"])
    if set(verdicts) != {"linux", "wagent"} or any(verdicts["linux"][k] != verdicts["wagent"][k]
            for k in ("bundle_sha256", "oracle_sha256", "checker_image_sha256")):
        raise ValueError(f"{task}: both producers must use the same task and offline checker")
    return verdicts
