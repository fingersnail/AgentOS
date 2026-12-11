"""Evidence from native dsh commands and the fixed Responses provider."""
import hashlib
import json
import re


def native_return(call_id, output):
    encoded = json.dumps(output, ensure_ascii=False, sort_keys=True).encode()
    receipt = dict(call_id=call_id, result_sha256=hashlib.sha256(encoded).hexdigest())
    receipt["reported_exit_code"] = None
    if isinstance(output, str):
        match = re.search(r"(?:^|\n)\[exit code: (-?\d+)\]\s*\Z", output)
        if match:
            receipt["reported_exit_code"] = int(match[1])
            if int(match[1]):
                receipt["error_tail"] = output[-4096:]
    return receipt


def guest_evidence(stdout, step_file, expected_steps, returncode):
    evidence = dict(cli_returncode=returncode, expected_steps=expected_steps, final=None,
                    observed_steps=[], native_tool_status=[])
    for line in stdout.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        if event.get("type") == "tool_result":
            evidence["native_tool_status"].append(dict(call_id=event.get("callId"), status=event.get("status")))
        elif event.get("type") == "final":
            evidence["final"] = dict(text=event.get("text"), reason=event.get("reason"))
    if step_file.is_file():
        for line in step_file.read_bytes().splitlines():
            try:
                row = json.loads(line)
                evidence["observed_steps"].append({key: row[key] for key in
                    ("step", "entered", "ready", "ended")})
            except (KeyError, TypeError, ValueError) as error:
                evidence["step_log_error"] = str(error)
                break
    return evidence
