"""Join isolated, untimed native observations to their original serial records.

The input is the complete JSONL serial capture (with only the transport prefix
removed), never the public gateway projection. The caller owns the pre-run
command order, launch identity, independent file seals and domain checks.
"""
from hashlib import sha256
import json


def _unique(items):
    result = dict(items)
    if len(result) != len(items):
        raise ValueError("duplicate observation field")
    return result


def _invalid(token):
    raise ValueError(f"invalid number in native observation: {token}")


def _load(raw):
    if not raw.endswith(b"\n") or b"\n" in raw[:-1]:
        raise ValueError("incomplete or joined observation frame")
    return json.loads(raw.decode("utf-8"), object_pairs_hook=_unique, parse_constant=_invalid)


def _number(value):
    return type(value) is int and value >= 0


def dispatches(stream, expected):
    """Return (raw line number, hash, record) for each single-shot command.

    Require a one-to-one join with a separately captured sequence of tool
    returns. Do not filter duplicates, process controls or foreign lanes.
    """
    joined = []
    expected = iter(expected)
    activities = set()
    offset = 0
    for raw in stream:
        offset += 1
        row = _load(raw)
        if not isinstance(row, dict) or not isinstance(row.get("kind"), str):
            raise ValueError("invalid trace record")
        if row["kind"] != "native-dispatch":
            if "observation" in row:
                raise ValueError("orphan native observation")
            continue
        item = next(expected, None)
        if item is None:
            raise ValueError("extra native dispatch")
        activity, source = item
        if (not isinstance(activity, str) or not activity or row.get("activity") != activity
                or activity in activities or row.get("complete") is not True
                or row.get("command_sha256") != sha256(source).hexdigest()
                or not isinstance(row.get("events"), list) or not row["events"]
                or {"child_pid", "child_pids", "control_number"} & row.keys()):
            raise ValueError("unbound, repeated or incomplete dispatch")
        if not isinstance(row.get("observation"), dict) or not row["observation"]:
            raise ValueError("missing native observation")
        activities.add(activity)
        joined.append((offset, sha256(raw).hexdigest(), row))
    if not activities or next(expected, None) is not None:
        raise ValueError("missing dispatch")
    return joined


def language_frames(lines, pid):
    """Verify a single invocation before exposing any language events.

    Hash the exact producer bytes including each LF. A valid prefix or an
    observer that signalled loss is never a complete invocation.
    """
    if not _number(pid) or not pid:
        raise ValueError("missing language process identity")
    digest = sha256()
    size = 0
    events = []
    stack = [0]
    sealed = False
    for raw in lines:
        if sealed:
            raise ValueError("data after language seal")
        event = _load(raw)
        if not isinstance(event, list) or len(event) != 5:
            raise ValueError("invalid language frame")
        seq, site, parent, kind, data = event
        if seq == "seal":
            if (not _number(site) or not _number(parent) or site != len(events)
                    or parent != size or kind != digest.hexdigest() or data is not None):
                raise ValueError("language seal mismatch or reported loss")
            sealed = True
            continue
        if (not _number(seq) or seq != len(events) + 1 or not _number(parent) or parent >= seq
                or not isinstance(site, list) or len(site) != 2 or not all(map(_number, site))
                or not isinstance(kind, str) or not kind
                or parent != stack[-1]):
            raise ValueError("language sequence, location or ancestry mismatch")
        if kind == "begin":
            if (events or not isinstance(data, list) or len(data) != 5
                    or not _number(data[0]) or data[0] != 1 or not _number(data[1]) or data[1] != pid):
                raise ValueError("language process mismatch")
        elif not events or events[-1][3] == "end":
            raise ValueError("unframed language event")
        if kind == "call":
            stack.append(seq)
        elif kind in ("return", "raise"):
            if len(stack) == 1:
                raise ValueError("unmatched return")
            stack.pop()
        size += len(raw)
        digest.update(raw)
        events.append(event)
    if not sealed or not events or events[-1][3] != "end" or events[-1][2] != 0:
        raise ValueError("missing language completion")
    return events
