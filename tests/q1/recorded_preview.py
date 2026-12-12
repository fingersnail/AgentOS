"""Resolve recorded shell previews against their registered inputs."""
import hashlib
import json
import re
import subprocess
from datetime import datetime

from .clock_fields import ORGANIZATION_SCRIPT, RECORDED_UTC, unique_keys


ORGANIZATION_FILE = "/app/organization.json"
TREE_SCRIPT = "a035a66bcea93cb7a8fbb8c390324f6d8e4ec1eec272b7fb70463df79a1a624e"
TREE_SNAPSHOT = "2b06ea98c318fdb3370c772a5187a03fcca081cedfe0a04372e1674fa806060a"
TREE_FILE = "/app/tree_map.txt"


def registered_tree_recording(pack, script):
    if script["script_sha256"] != TREE_SCRIPT:
        return False
    if pack.get("snapshot_sha256") == TREE_SNAPSHOT:
        return True
    # Repacking can change layout metadata. This command reads only the tree file.
    # Bind its bytes to the artifact in the original recording before reconstructing output.
    source = pack.get("initial", {}).get(TREE_FILE)
    recorded = script.get("artifacts", {}).get(TREE_FILE, {})
    return (script.get("initial", {}).get("snapshot_sha256") == TREE_SNAPSHOT
            and source is not None and source == recorded.get("sha256"))


def tree_preview(pack, blobs, operation, result):
    """Recover the displayed cat -A stream from the immutable tree, before either arm runs."""
    from .recorded_tools import EXIT, OUTPUT, PREVIEW_BYTES

    if not isinstance(result, str) or not re.search(r"…\d+ chars truncated…", result):
        return None
    path = TREE_FILE
    if operation["tool"] != "exec_command" or operation["arguments"] != {"cmd": f"cat -A {path} | sed -n '1,230p'"}:
        raise ValueError("tree preview command differs from the registration")
    source = pack["initial"][path]
    data = (blobs / source).read_bytes()
    if hashlib.sha256(data).hexdigest() != source:
        raise ValueError("tree preview input digest differs")
    marker = OUTPUT.search(result)
    code = marker and EXIT.search(result, 0, marker.start())
    if not code or int(code[1]) != 0:
        raise ValueError("tree preview has no successful recorded output")
    displayed = re.fullmatch(
        r"Warning: truncated output \(original token count: \d+\)\nTotal output lines: (\d+)\n\n"
        r"(.*?)…(\d+) chars truncated…(.*)", result[marker.end():], re.S)
    if not displayed:
        raise ValueError("tree preview has no recorded clipping boundary")
    # cat -A renders each non-printable byte as ASCII. sed selects the first 230 lines.
    rendered = subprocess.run(["/usr/bin/cat", "-A"], input=data, capture_output=True, check=True).stdout
    output = b"".join(rendered.splitlines(keepends=True)[:230])
    lines, head, omitted, tail = displayed.groups()
    if (not output.isascii() or len(output.splitlines()) != int(lines)
            or len(head) + int(omitted) + len(tail) != len(output)
            or not output.startswith(head.encode()) or not output.endswith(tail.encode())):
        raise ValueError("tree preview differs from the visible recording or omitted length")
    return dict(exit_code=0, total_bytes=len(output), preview_bytes=PREVIEW_BYTES,
                preview_sha256=hashlib.sha256(output[:PREVIEW_BYTES]).hexdigest(), recovered_from_input=source)


def registered_clock(task, script_sha, ordinal, index, arguments, deliveries):
    return (task == "organization-json-generator" and script_sha == ORGANIZATION_SCRIPT
            and (ordinal, index) == (6, 0) and arguments == {"cmd": "cat " + ORGANIZATION_FILE}
            and ORGANIZATION_FILE in deliveries)


def preview_clock(script, ordinal, index, arguments, deliveries, output, preview_bytes):
    if not registered_clock(script.get("task"), script["script_sha256"], ordinal, index, arguments, deliveries):
        return None
    # Resolve the path on the complete recording before pinning an offset in the first page.
    data = output.encode()
    hit, = re.finditer(RECORDED_UTC["pattern"].encode(), data)
    start, end = hit.span(1)
    tagged = data[:start] + b"<observed UTC>" + data[end:]
    if end > preview_bytes or json.loads(tagged, object_pairs_hook=unique_keys)["metadata"]["timestamp"] != "<observed UTC>":
        raise ValueError("recorded timestamp does not belong to metadata in the first page")
    recorded = hit[1].decode("ascii")
    datetime.strptime(recorded, "%Y-%m-%dT%H:%M:%SZ")
    return dict(field="metadata.timestamp", offset=start, recorded=recorded)


def check_linux_preview(output, exit_code, expected, now):
    """Verify command output bytes before the Linux CLI clips or decodes them."""
    from datetime import datetime, timezone
    import hashlib
    import re

    size = expected["preview_bytes"]
    if len(output) != expected["total_bytes"] or exit_code != expected["exit_code"] or len(output) <= size:
        raise ValueError("recorded shell output size or exit differs")
    page = output[:size]
    if "clock" not in expected:
        digest = hashlib.sha256(page).hexdigest()
        if digest != expected["preview_sha256"]:
            raise ValueError("shell preview differs from the registered input or recording")
        return dict(exit_code=exit_code, total_bytes=len(output), preview_bytes=size, preview_sha256=digest)
    clock = expected["clock"]
    start = clock["offset"]
    stop = start + len(clock["recorded"])
    observed = page[start:stop].decode("ascii")
    if not re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", observed):
        raise ValueError("invalid UTC timestamp in shell output")
    instant = datetime.strptime(observed, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()
    # The registered batch deadline is two hours. Allow one minute of forward RTC skew.
    if not now - 7200 <= instant <= now + 60:
        raise ValueError("UTC timestamp outside the replay window")
    actual_sha = hashlib.sha256(page).hexdigest()
    reconstructed = page[:start] + clock["recorded"].encode("ascii") + page[stop:]
    if hashlib.sha256(reconstructed).hexdigest() != expected["preview_sha256"]:
        raise ValueError(f"recorded shell preview differs outside metadata.timestamp ({actual_sha})")
    return dict(exit_code=exit_code, total_bytes=len(output), preview_bytes=size, preview_sha256=actual_sha,
                recorded_preview_sha256=expected["preview_sha256"], field=clock["field"],
                recorded=clock["recorded"], observed=observed)
