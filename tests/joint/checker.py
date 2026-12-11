"""Keep original checker attempts, exact delivery bytes and timeout evidence."""

import json
import re
from q1.clock_fields import masked
from q1.grading import digest, references

Q513_NODE = "test_tasks_cancel_above_max_concurrent"


def original_check(folder, clocks):
    check = json.loads((folder / "check.json").read_bytes())
    ref = references()[check["task"]]
    raw = (folder / check["output"]).read_bytes()
    reference = ref["text"].encode()
    if digest(raw) != check["sha256"] or digest(reference) != ref["sha256"]:
        raise ValueError(f"{folder}: delivery fingerprint mismatch")
    check.update(reference_equal=raw == reference, reference_sha256=ref["sha256"])
    for name in ("first", "recheck"):
        attempt = check.get(name)
        if attempt and not attempt["passed"]:
            nodes = {
                n.rsplit("::", 1)[-1].split("[", 1)[0]
                for n in attempt.get("failed_checks", [])
            }
            logs = b"\n".join(
                (folder / name / f).read_bytes() for f in ("stdout.log", "stderr.log")
            )
            attempt["five_second_timeout"] = bool(
                nodes == {Q513_NODE}
                and re.search(rb"timed out after 5(?:\.0+)? seconds", logs, re.I)
            )
    rule = clocks.get(check["task"])
    if rule and raw != reference:
        proof = masked(raw, rule)
        proof["reference_masked_sha256"] = masked(reference, rule)["masked_sha256"]
        check["clock"] = proof
    return check
