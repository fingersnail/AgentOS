"""Grade an archived submission on the host, keeping first and repeated checks distinct."""
from functools import lru_cache
import hashlib
from inspect import getattr_static
import json
import os
from pathlib import Path

from q1.tasks import check
from q1_trace import write


def digest(data):
    return hashlib.sha256(data).hexdigest()


def delivery_failure(row):
    divergence = row.get("fixed_divergence")
    if divergence and divergence.get("round") is not None:
        if divergence.get("state") == "missing_delivery":
            return f"fixed final reply at round {divergence['round']}: {divergence['delivery_reason']}"
        reason = f"registered tool result diverged at round {divergence['round']}"
        detail = (divergence.get("reason") or "").splitlines()
        return f"{reason}: {detail[0]}" if detail else reason
    if row.get("gateway_error"):
        if row.get("reply") is not None:
            return row.get("delivery_error") or "delivery unfinished after final reply: " + row["gateway_error"]
        if row.get("session_status") == "not_submitted":
            return "no recorded session submission: " + row["gateway_error"]
        return "no final reply: " + row["gateway_error"]
    return row.get("delivery_error")


@lru_cache(maxsize=1)
def references():
    from q1.terminalbench import COMMIT
    path = Path(__file__).resolve().parents[1]/"fixtures/terminal-bench-reference.json"
    data = json.loads(path.read_bytes())
    if data["upstream_commit"] != COMMIT:
        raise ValueError("reference answers belong to a different Terminal-Bench revision")
    for ref in data["answers"].values():
        if digest(ref["text"].encode()) != ref["sha256"]:
            raise ValueError("reference answer digest mismatch")
    return data["answers"]


def check_once(task, data, directory):
    unavailable = False
    directory.mkdir(parents=True, exist_ok=True)
    with (directory/"stdout.log").open("w+b") as stdout, (directory/"stderr.log").open("w+b") as stderr:
        # Raw-byte grading is an explicit capability. Proxy tasks can synthesize
        # arbitrary attributes for text checkers via __getattr__.
        binary = getattr_static(task, "check_bytes", None) is not None
        if binary:
            content = data
        else:
            try:
                content = data.decode("utf-8")
            except UnicodeDecodeError:
                return dict(passed=False, reason="task output is not UTF-8")
        if hasattr(task, "check_output"):
            checker = task.check_bytes if binary else task.check_output
            passed, reason = checker(content, stdout, stderr)
            # A denied loopback setup happens before bwrap execs the checker.
            # Keep ordinary nonzero checker exits (including empty output)
            # distinct from this specific launcher diagnostic.
            if not passed and not reason:
                stdout.seek(0)
                stderr.seek(0)
                unavailable = (not stdout.read(1) and stderr.read(256).strip() ==
                               b"bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted")
            failures = set()
            for stream in (stdout,stderr):
                stream.seek(0)
                for line in stream:
                    kind, _, node = line.decode(errors="replace").strip().partition(" ")
                    if kind in ("FAILED","ERROR") and "::" in node:
                        failures.add(node.partition(" - ")[0].strip())
        else:
            passed, reason = check(task, content)
            stdout.write((("PASS" if passed else "FAIL")+" "+reason+"\n").encode())
            failures = set() if passed else {task.name}
    verdict = dict(passed=passed, reason=reason, failed_checks=sorted(failures))
    if unavailable:
        verdict.update(checker_error="sandbox-start", reason="checker sandbox could not configure loopback")
    if hasattr(os, "sched_getaffinity"):
        verdict["checker_cpus"] = sorted(os.sched_getaffinity(0))
    timeout = getattr(task, "checker_timeout_s", None)
    if isinstance(timeout, (float, int)):
        verdict["checker_timeout_s"] = timeout
    return verdict


def outcome(record, path):
    first = record["first"] or {"passed":False,"reason":"no task deliverable; cause undetermined"}
    after = (record["recheck"] or first)["passed"]
    if not record["first"] or record["attribution"] in ("recheck_pending", "checker_unavailable"):
        after = None
    second = record["recheck"]
    changes = 0
    if second and after is not None:
        before_nodes = set(first.get("failed_checks",[]))
        after_nodes = set(second.get("failed_checks",[]))
        # A timeout or validation error can end a check before pytest lists node IDs.
        changes = max(len(before_nodes ^ after_nodes), int(first["passed"] != after))
    return dict(passed=first["passed"],reason=first["reason"],after_recheck=after,
                unstable_check=changes>0,unstable_check_count=changes,reference_equal=record["reference_equal"],
                attribution=record["attribution"],answer_sha256=record["sha256"],check_record=str(path))


def assess(task, content, directory, *, fixed=False, resume=False):
    directory.mkdir(parents=True, exist_ok=True)
    filename = task.output
    submission = directory/filename
    upstream = hasattr(task, "check_output")
    record = dict(task=task.name, benchmark="terminal-bench" if upstream else "authored", output=filename,
                  sha256=None, first=None, recheck=None, reference_equal=None,attribution="undetermined")
    path = directory/"check.json"
    if upstream:
        from q1.terminalbench import COMMIT
        record["upstream_commit"] = COMMIT
    else:
        record["seed"] = task.seed
    attribution = "undetermined"
    if content is not None:
        data = content.encode("utf-8") if isinstance(content,str) else content
        prior = None
        if resume and path.exists():
            prior = json.loads(path.read_bytes())
            if (prior["task"] != task.name or prior["sha256"] != digest(data)
                    or submission.read_bytes() != data):
                raise ValueError(f"{path}: archived checker input differs")
            if prior.get("first") and (prior["first"]["passed"] or prior.get("recheck")):
                return outcome(prior, path)
        submission.write_bytes(data)
        record.update(sha256=digest(data), bytes=len(data))
        if upstream and filename=="bundle.json" and len(data)<=65536:
            from q1.terminalbench import bundle_files
            try:
                members, mode = bundle_files(task.name,data)
            except (ValueError, KeyError, TypeError, AttributeError):
                pass  # The checker will report the invalid bundle. Keep its original bytes.
            else:
                (directory/"files").mkdir(exist_ok=True)
                record["files"] = {}
                if mode is not None:
                    record["output_dir_mode"] = format(mode,"03o")
                for name,(body,permissions) in members.items():
                    (directory/"files"/name).write_bytes(body)
                    record["files"][name] = dict(sha256=digest(body),mode=format(permissions,"03o"))
        record["first"] = prior.get("first") if prior else None
        write(path,record)
        if record["first"] is None:
            record["first"] = check_once(task, submission.read_bytes(), directory/"first")
        passed = after = record["first"]["passed"]
        if not passed and not record["first"].get("checker_error"):
            record["attribution"] = "recheck_pending"
            write(path,record)
            record["recheck"] = check_once(task,submission.read_bytes(),directory/"recheck")
            after = record["recheck"]["passed"]
        attribution = "passed" if passed else "checker_unstable" if after else "checker_rejected"
        if any(check and check.get("checker_error") for check in (record["first"], record["recheck"])):
            attribution = "checker_unavailable"
        elif fixed:
            ref = references().get(task.name)
            if ref and ref["output"]==filename:
                equal = data == ref["text"].encode("utf-8")
                record.update(reference_equal=equal,reference_sha256=ref["sha256"])
                attribution = "answer_mismatch" if not equal else "passed" if passed else "checker_timing"
            else:
                attribution = "reference_unavailable"
    record["attribution"] = attribution
    write(path,record)
    return outcome(record,path)


def saved_or_missing(task, directory):
    path = directory/"check.json"
    return outcome(json.loads(path.read_bytes()),path) if path.is_file() else assess(task,None,directory)


def timing_digest(path):
    """Q396 witness from the original first check, unchanged submission and recheck."""
    from q1.terminalbench import COMMIT

    record = json.loads(path.read_bytes())
    first = record.get("first") or {}
    second = record.get("recheck") or {}
    failed = set(first.get("failed_checks", []))
    family = {f"../tests/test_outputs.py::test_tasks_cancel_{level}_max_concurrent"
              for level in ("below", "at", "above")}
    window_path = path.parent / "checker-window.json"
    if window_path.exists() and record.get("task") == "cancel-async-tasks" and first.get("passed") is False:
        from joint.checker import original_check
        from joint.quality import delivery
        window = {"checker_window": json.loads(window_path.read_bytes())}
        check = original_check(path.parent, {})
        # The second arm is independently matched by its raw hash at pair comparison.
        if delivery((check, check), (window, window), {}) == "checker_timing":
            return check["sha256"]
    if (record.get("upstream_commit") != COMMIT or record.get("task") != "cancel-async-tasks"
            or first.get("passed") is not False or second.get("passed") is not True
            or second.get("failed_checks") or not failed or not failed <= family
            or record.get("reference_equal") is not True):
        return None
    reference = references()["cancel-async-tasks"]
    if record.get("output") != reference["output"]:
        return None
    content = (path.parent / reference["output"]).read_bytes()
    if (content == reference["text"].encode() and len(content) == record.get("bytes")
            and digest(content) == record.get("sha256") == record.get("reference_sha256")):
        return record["sha256"]
    return None


def summary(rows):
    """A missing D41 record in historical trials must stay unmeasured."""
    known = bool(rows) and all(isinstance(r.get("after_recheck"),bool) for r in rows)
    compared = [r["reference_equal"] for r in rows if isinstance(r.get("reference_equal"),bool)]
    return dict(after_recheck_pass_rate=sum(r["after_recheck"] for r in rows)/len(rows) if known else None,
                unstable_checks=sum(r.get("unstable_check_count",int(bool(r.get("unstable_check")))) for r in rows) if known else None,
                reference_compared=len(compared) if compared else None,
                reference_equal_count=sum(compared) if compared else None,
                checker_timing=sum(r.get("attribution")=="checker_timing" for r in rows) if known else None,
                fixed_answer_errors=compared.count(False) if compared else None)
