"""D70/Q499 comparison of one predeclared upstream clock field in a complete delivery."""
import base64
import hashlib
import json
import re
from datetime import datetime

from .row_archive import read_rows
from .workspace_archive import FORMAT


ORGANIZATION_SCRIPT = "8267ddc98f317493c35196140e1d24d6497d085f6ffee380f6f545e9d4280f88"
RULES = {
    "organization-json-generator": dict(path="/app/organization.json", json_path="metadata.timestamp",
        source="solution.sh:150 datetime.datetime.now().strftime",
        pattern=r'"timestamp"\s*:\s*"([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})"'),
    "ilp-solver": dict(path="/app/ilp_output.txt", source="solution.sh:45 model.optimize() (SCIP report)",
        pattern=r"(?m)^Solving Time \(sec\)[ \t]*:[ \t]*([0-9]+(?:\.[0-9]+)?)(?=\r?$)"),
}

RECORDED_UTC = dict(path="/app/organization.json", json_path="metadata.timestamp",
    source="recorded round 6: datetime.now(timezone.utc)", script_sha256=ORGANIZATION_SCRIPT,
    pattern=r'"timestamp"\s*:\s*"([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z)"')


def rule_for(task, script_sha):
    if task == "organization-json-generator" and script_sha == ORGANIZATION_SCRIPT:
        return RECORDED_UTC
    return RULES.get(task)


def check_rule(folder, rule):
    receipt = folder / "clock-rule.json"
    if receipt.is_file() and json.loads(receipt.read_bytes()) != rule:
        raise ValueError("capture declared a different clock field")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def encode(archive):
    return json.dumps(archive, separators=(",", ":"), ensure_ascii=False).encode()


def unique_keys(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON key in clock-field delivery")
    return result


def masked(archive_bytes, rule):
    archive = json.loads(archive_bytes, object_pairs_hook=unique_keys)
    if archive["format"] != FORMAT or encode(archive) != archive_bytes:
        raise ValueError("noncanonical workspace envelope")
    entry, = (e for e in archive["entries"] if e["path"] == rule["path"] and e["kind"] == "file")
    data = base64.b64decode(entry["base64"], validate=True)
    if entry["length"] != len(data):
        raise ValueError("incorrect clock-field file length")
    hit, = re.finditer(rule["pattern"].encode(), data)
    value = hit.group(1).decode("ascii")
    if rule == RECORDED_UTC:
        datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
    output = data[:hit.start(1)] + b"<CLOCK>" + data[hit.end(1):]
    if "json_path" in rule:
        obj = json.loads(output, object_pairs_hook=unique_keys)
        if obj["metadata"]["timestamp"] != "<CLOCK>":
            raise ValueError("timestamp does not belong to metadata")
        if json.loads(data, object_pairs_hook=unique_keys)["metadata"]["timestamp"] != value:
            raise ValueError("original timestamp does not match the captured bytes")
    entry.update(length=len(output), base64=base64.b64encode(output).decode())
    return dict(raw_sha256=sha(archive_bytes), file_sha256=sha(data), value=value,
                masked_file_sha256=sha(output), masked_sha256=sha(encode(archive)))


def compare_gateway_deliveries(group, task, script_sha, on, off):
    """Return evidence for differing lanes only, after both original checkers passed."""
    if len(on) != len(off) or not on or not all(on) or not all(off):
        raise ValueError("missing paired delivery hashes")
    differing = {i for i, pair in enumerate(zip(on, off)) if pair[0] != pair[1]}
    if not differing:
        return []
    rule = rule_for(task, script_sha)
    if not rule:
        raise ValueError("delivered hashes differ")
    proofs = {i: dict(lane=i, rule=rule) for i in sorted(differing)}
    for side, hashes in (("on", on), ("off", off)):
        data = group / side / "data"
        check_rule(data, rule)
        trial = json.loads((data / "trial.json").read_bytes())
        rows = sorted(trial["rows"], key=lambda row: row["id"])
        if (trial["script_sha256"] != script_sha or [r["id"] for r in rows] != list(range(len(hashes)))
                or any(r["task"] != task or r["answer_sha256"] != hashes[r["id"]]
                       or r.get("original_checker_passed", r.get("passed")) is not True for r in rows)):
            raise ValueError(f"{side}: clock comparison lacks the original passing verdicts for this script")
        seen = set()
        for row in read_rows(data / "gateway-outputs.json"):
            lane = row["id"]
            if type(lane) is not int or not 0 <= lane < len(hashes) or lane in seen:
                raise ValueError(f"{side}: unexpected or duplicate delivery lane")
            seen.add(lane)
            if lane not in differing:
                continue
            payload = row["file"]
            proof = masked(base64.b64decode(payload["base64"], validate=True), rule)
            if proof["raw_sha256"] != hashes[lane] or payload["sha256"] != hashes[lane]:
                raise ValueError(f"{side} lane {lane}: original delivery hash differs")
            proofs[lane][side] = proof
        if len(seen) != len(hashes):
            raise ValueError(f"{side}: delivery archive is missing lanes")
    for lane, proof in proofs.items():
        if proof["on"]["masked_sha256"] != proof["off"]["masked_sha256"]:
            raise ValueError(f"lane {lane}: delivered hashes differ outside the registered clock field")
    return list(proofs.values())


def compare(folder, name, hashes):
    rule = RULES[name]
    if json.loads((folder / "clock-rule.json").read_bytes()) != rule:
        raise ValueError(f"{name}: different predeclared clock rule")
    raw, = (folder / "linux/round-1/guest/raw").glob("*.json")
    session, = json.loads(raw.read_bytes())["sessions"]
    linux = base64.b64decode(session["original_check"]["base64"], validate=True)
    gateway, = (folder / "gateway/answers").glob("*/" + rule["path"].split("/")[-1])
    sides = [masked(value, rule) for value in (linux, gateway.read_bytes())]
    if tuple(s["raw_sha256"] for s in sides) != tuple(hashes):
        raise ValueError(f"{name}: delivered bytes differ from session hashes")
    return dict(rule=rule, linux=sides[0], wagent=sides[1],
                equal=sides[0]["masked_sha256"] == sides[1]["masked_sha256"])
