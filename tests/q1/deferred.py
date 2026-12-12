"""Reopen immutable gateway submissions and grade each captured file on a functional CPU."""

import base64
import hashlib
import json

from benchmarks.artifacts import digest_file
from .row_archive import read_rows
from .grade_pool import checked_map
from .grading import assess, delivery_failure


def grade_files(directory, tasks, rows, outputs_sha256, checker_window=None):
    outputs = directory / "gateway-outputs.json"
    if digest_file(outputs) != outputs_sha256:
        raise ValueError(f"{outputs}: captured gateway output changed")
    captured = read_rows(outputs)

    def grade(entry):
        i, (task, event, row) = entry
        if event["id"] != i or row["id"] != i or row["task"] != task.name:
            raise ValueError(f"wrong gateway submission at lane {i}")
        file = event.get("file")
        content = None
        if not file and row.get("answer_sha256"):
            raise ValueError(f"{task.name} lane {i}: captured answer missing")
        if file:
            content = base64.b64decode(file["base64"], validate=True)
            if (hashlib.sha256(content).hexdigest() != file["sha256"]
                    or file["sha256"] != row["answer_sha256"] or len(content) != file["bytes"]
                    or file["path"] != "app/" + task.output):
                raise ValueError(f"{task.name} lane {i}: captured answer differs")
        graded = assess(task, content, directory / "answers" / f"{i:04d}-{task.name}", fixed=True, resume=True)
        if content is None and (cause := delivery_failure(row)):
            graded["reason"] = cause
        if checker_window is not None:
            from joint.images import save
            save(directory / "answers" / f"{i:04d}-{task.name}" / "checker-window.json", checker_window)
        return row | graded

    entries = enumerate(zip(tasks, captured, rows, strict=True))
    return checked_map(grade, entries, task_name=lambda entry: entry[1][0].name)


def grade_fixed_series(root, cache, *, timing_hashes=(), checker_window=None):
    from bench_q1 import task_metrics
    from q1.file_plan import audit_guest
    from q1.metrics import trial_tables
    from q1.model_delay import timed_calls
    from q1.terminalbench import catalog
    from joint.images import save

    (manifest,) = root.glob("*/run.json")
    series = json.loads(manifest.read_bytes())
    bank = catalog(cache)
    for trial in series["trials"]:
        folder = manifest.parent / trial["directory"]
        if trial["status"] == "MEASURED":
            continue
        if trial["status"] != "COLLECTED":
            raise ValueError(f"{folder}: fixed gateway did not finish collecting")
        raw = json.loads((folder/"capture.json").read_bytes())
        for name, sha in raw["files"].items():
            # tasks.json is the public graded table after finalization. The immutable
            # version remains available when a segment ends between the two writes.
            path = folder / ("captured-tasks.json" if name == "tasks.json" else name)
            if not path.exists() and name == "tasks.json":
                data = (folder/name).read_bytes()
                if hashlib.sha256(data).hexdigest() != sha:
                    raise ValueError(f"{folder}: task hashes differ")
                path.write_bytes(data)
            if digest_file(path) != sha:
                raise ValueError(f"{path}: capture changed before original grading")
        tasks = [bank[n] for n in raw["task_order"]]
        rows = json.loads((folder/"captured-tasks.json").read_bytes())
        rows = grade_files(folder, tasks, rows, raw["files"]["gateway-outputs.json"], checker_window)
        plans = json.loads((folder/"logical-plans.json").read_bytes())
        save(folder/"tasks.json", rows)
        audit = audit_guest(folder, tasks, plans, rows, timing_hashes=timing_hashes)
        if "adapter_sha256" in raw:
            audit["adapter_sha256"] = raw["adapter_sha256"]
        save(folder/"file-interface-v2.json", audit)
        calls = timed_calls(folder, raw["provider_calls"])
        result = task_metrics(folder, rows, calls, "terminal-fixed", len(tasks), "guest", raw["proc"],
                              raw["extension"], raw["effective"], raw["replay"], raw["task_order"], True, False)
        trial.update(result)
        save(folder/"result.json", trial)
        save(manifest, series)
    for name, content in trial_tables(series["trials"]).items():
        (manifest.parent/name).write_bytes(content)
    if any(t["status"] != "MEASURED" for t in series["trials"]):
        raise ValueError(f"{manifest}: an original-check or capture gate failed")
