"""Run the pinned Terminal-Bench checker for each CLI submission outside its measured window."""

import base64
from functools import lru_cache
import hashlib
import json
from pathlib import Path
import sys

sys.path.append(str(Path(__file__).resolve().parents[2] / "tests"))
from q1.grade_pool import checked_map
from q1.grading import assess, check_once, outcome, references
from q1.terminalbench import CACHE, COMMIT, catalog
from q1_trace import write


@lru_cache(maxsize=1)
def tasks():
    return catalog(CACHE)


def grade_batches(batches, directory, supplied=None):
    catalog = tasks() if supplied is None else supplied
    accepted = references() if supplied is None else {}

    def grade(entry):
        data, row = entry
        task = catalog[row.get("task", data["task"])]
        reference = accepted.get(task.name)
        submission = row.get("original_check", {})
        encoded = submission.get("base64")
        payload = base64.b64decode(encoded, validate=True) if encoded is not None else None
        digest = hashlib.sha256(payload).hexdigest() if payload is not None else None
        if digest != submission.get("sha256"):
            raise ValueError("submitted bytes do not match the guest hash")
        target = directory / "checks" / data["name"] / str(row["session"])
        path = target / "check.json"
        if path.exists():
            record = json.loads(path.read_text())
            if (record["task"], record["output"], record["upstream_commit"]) != (task.name, task.output, COMMIT):
                raise ValueError("saved checks belong to a different upstream task")
            if record["sha256"] != digest or (payload is not None and (target / task.output).read_bytes() != payload):
                raise ValueError("saved answer differs from the supplied guest recording")
        else:
            record = None
        if record is None or (payload is not None and record["first"] is None):
            assess(task, payload, target, fixed=supplied is None)
            record = json.loads(path.read_text())
        elif record["attribution"] == "recheck_pending":
            record["recheck"] = check_once(task, payload, target / "recheck")
            if reference:
                record["reference_equal"] = payload == reference["text"].encode()
                record["reference_sha256"] = reference["sha256"]
                record["attribution"] = "checker_timing" if record["reference_equal"] else "answer_mismatch"
            else:
                record["attribution"] = "checker_unstable" if record["recheck"]["passed"] else "checker_rejected"
            write(path, record)
        first = record["first"]
        row.update(
            passed=bool(row.get("completed") and (record["reference_equal"] if supplied is None else first and first["passed"])),
            first_passed=first["passed"] if first is not None else None,
            answer_sha256=digest,
            matches_checked_answer=record["reference_equal"],
            check_record=str(path.relative_to(directory)),
            attribution=record["attribution"],
            unstable_check_count=outcome(record, path)["unstable_check_count"],
        )
        if record["recheck"] is not None:
            row["recheck_passed"] = record["recheck"]["passed"]

    # The async checker waits for subprocesses. Share the same worker budget
    # across widths so single-session checks do not serialize an entire round.
    entries = ((data, row) for data in batches for row in data["sessions"])
    checked_map(grade, entries, task_name=lambda entry: entry[1].get("task", entry[0]["task"]))


def grade_batch(data, directory):
    grade_batches([data], directory)
