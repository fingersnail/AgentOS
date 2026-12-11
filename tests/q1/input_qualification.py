"""Qualify replacement terminal inputs for new M11 runs from the original evidence."""

import hashlib
import json
from functools import lru_cache

from .eligibility import COHORT, paired_references
from .reference_plan import INDEX
from .task_protocol import declaration


FROZEN_CHECKERS = "frozen-checkers.json"

# Both the logical script and the tape survive repackaging with a new bundle hash.
WITHDRAWN = {
    "puzzle-solver": (
        "f1a4f19602d1dd69c335e505fb7cdd88cde34a6e356cda1bbdf77affbde9b5e1",
        "8c2c2fc3d763823e48b3e899792a57e22873a46c06b06732f8084c3f188ef030",
        "Q692: directory listing depended on files outside the registered initial snapshot",
    ),
    "rare-mineral-allocation": (
        "4b4a620b1940171404f7ba2459d5686f07ce99518657c1ab53851fae3da9990e",
        "5d3f7bef46f4b05650924eed19cfc162eb5b1a0c35f6eca64d337093c4b5880a",
        "the recording wrote solution.npy but declared solution.txt",
    ),
    "classifier-debug": (
        "8e16d12caa00e82bc2e4126e48ed25f2cbf51df535caa3601a4a212fd9762f88",
        "9ef9f7cbe8722233aacdb1740a778a607369add85f03b62e6c80dad785fa2f59",
        "the recorded CLI timed out during write_stdin without a final submission",
    ),
    "chem-property-targeting": (
        "ec9357102ebd7faf90ec720d2a83383219f33931eb43dbba43a1f7b4708ef425",
        "173eaa6040c15dc56839c76dd7eb3cf1137cb87d2d66cdace6ae1e2abd46a35f",
        "Q715: the fourth round depended on undeclared filesystem state",
    ),
}


@lru_cache(maxsize=None)
def reference_receipt(task):
    for name in ("references.json", "references-batch2.json"):
        rows = [row for row in json.loads(COHORT.with_name(name).read_bytes()) if row["task"] == task]
        if rows and task in paired_references(rows):
            return next(row for row in rows if row["side"] == "linux")
    return None


def input_problem(pack, script):
    task = pack["task"]
    if task not in WITHDRAWN:
        return None
    if pack["provider_source"] == "recorded":
        old_script, old_tape, reason = WITHDRAWN[task]
        if script["script_sha256"] == old_script or script.get("calls_sha256") == old_tape:
            return reason
        if script.get("timed_out") is not False or script.get("cli_exit") != 0 or not script.get("calls_sha256"):
            return "replacement recording needs a completed CLI session and a tape"
        start = script.get("independent_input", {})
        if (start.get("private_usr") is not True or start.get("snapshot_sha256") != pack["snapshot_sha256"]
                or start.get("guest_exit") != 0 or start.get("qemu_status") != 0
                or not all(start.get(k) for k in ("kit_sha256", "review_sha256", "preparation_commit",
                                                  "linux_kernel_sha256", "usr_index_sha256",
                                                  "initrd_sha256", "kernel_commit", "probe_elf_sha256"))):
            return "replacement recording lacks its versioned start and isolated guest receipt"
        oracle = pack["oracle"][declaration(task)["checker"]["path"]]
        for side in ("linux", "wagent"):
            check = script.get("checks", {}).get(side, {})
            if (check.get("passed") is not True or check.get("checker_ran") is not True
                    or check.get("status") != 0 or check.get("qemu_status") != 0
                    or check.get("oracle_sha256") != oracle or not check.get("sha256")):
                return f"replacement recording lacks a passing original {side} checker receipt"
        return None
    if task == "chem-property-targeting":
        return "Q715 requires an independently reproducible replacement recording"
    receipt = reference_receipt(task)
    if receipt is None:
        return "no paired original reference qualification"
    upstream = json.loads(INDEX.read_bytes())["solutions"][task]
    if ([script.get("source_path"), script.get("source_blob")] != upstream
            or pack["tool_volume_sha256"] != receipt.get("tool_volume_sha256")
            or pack["oracle"].get(declaration(task)["checker"]["path"]) != receipt["oracle_sha256"]):
        return "reference source, original checker or tool volume differs from the paired qualification"
    # The paired reference receipt hashes the tree after the solution ran.
    # The bundle identifies the participant tree before the first command.
    initial = {"layout": pack["layout"], "sha256": pack["initial"]}
    if hashlib.sha256(json.dumps(initial, sort_keys=True).encode()).hexdigest() != pack["snapshot_sha256"]:
        return "reference initial file bytes or modes differ from its snapshot"
    return None
