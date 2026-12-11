"""Q232 evidence for a fixed worker polling an activity after a successful describe."""
from collections import defaultdict
from hashlib import sha256
import json
import re

from q1.model_wire import payload


def is_describe(row):
    return (row.get("role"), row.get("task"), row.get("tool")) == (
        "worker", "log-summary", "stream.describe")


def call_id(row, offset=0):
    return f'term_{row["message"].removeprefix("message_")}_{row["sequence"] + offset}'


def previous_result(body, observation):
    expected = call_id(observation, -1)
    return next((m for m in reversed(body["messages"])
                 if m.get("role") == "tool" and m.get("tool_call_id") == expected), None)


def nonterminal(position):
    return isinstance(position, str) and "继续。" in position and "活动已结束" not in position


def recorded_describe(row, calls, receipts):
    matches = [c for c in calls[row["index"]] if c["start_ns"] <= row["begin_ns"] <= c["end_ns"]]
    if len(matches) != 1 or matches[0]["status"] != "complete":
        raise ValueError("missing or ambiguous completed describe in recorder")
    call = matches[0]
    frames = [event["wire"] for event in call["events"]]
    digest = sha256("".join(frames).encode()).hexdigest()
    if digest != call["sha256"] or (row["index"], digest, call["wire_request_sha256"]) not in receipts:
        raise ValueError("recorded describe response differs from its delivery")
    tools = [tool for frame in frames for choice in payload(frame, True).get("choices", [])
             for tool in choice.get("delta", {}).get("tool_calls", [])]
    if (len(tools) != 1 or tools[0]["id"] != call_id(row)
            or tools[0]["function"]["name"] != "stream.describe"):
        raise ValueError("recorded describe belongs to a different worker step")
    activity = json.loads(tools[0]["function"]["arguments"]).get("activity")
    if not isinstance(activity, str) or not re.fullmatch(r"activity_[0-9a-f]{32}", activity):
        raise ValueError("missing activity in recorded describe")
    return call, activity


def describe_polls(arrivals, directory=None, complete=()):
    """Return verified successful repolls. Q084 error retries are counted separately."""
    previous = {}
    pairs = []
    for row in arrivals:
        marked = "describe_poll" in row
        marked_retry = "describe_retry" in row and is_describe(row)
        key = row.get("index"), row.get("message")
        prior = previous.get(key, {})
        if row.get("role") == "worker":
            previous[key] = row
        adjacent = (is_describe(row) and is_describe(prior)
                    and re.fullmatch(r"message_[0-9a-f]{32}", row.get("message") or "")
                    and re.fullmatch(r"environment_[0-9a-f]{32}", row.get("environment") or "")
                    and prior.get("environment") == row["environment"]
                    and type(prior.get("sequence")) is int and type(row.get("sequence")) is int
                    and row["sequence"] == prior["sequence"] + 1)
        if marked and (not adjacent or "describe_retry" in row):
            raise ValueError("describe poll does not follow its worker's previous describe")
        if marked_retry:
            if (not adjacent or not re.fullmatch(r"activity_[0-9a-f]{32}", row.get("activity") or "")
                    or prior.get("activity") != row["activity"]
                    or type(row["describe_retry"]) is not int
                    or row["describe_retry"] != prior.get("describe_retry", 0) + 1):
                raise ValueError("describe retry differs from its previous worker step")
            pairs.append((prior, row))
        if adjacent and "describe_retry" not in row:
            if not marked:
                raise ValueError("missing nonterminal result marker for describe poll")
            pairs.append((prior, row))
    if not pairs:
        return []

    tape = directory / "model/calls.json" if directory else None
    calls = defaultdict(list)
    if tape and tape.is_file():
        sessions = {row["index"] for _, row in pairs}
        for c in json.loads(tape.read_bytes())["calls"]:
            if c.get("session") in sessions:
                calls[c["session"]].append(c)
    receipts = {(r["session"], r["origin_sha256"], r.get("request_sha256")) for _, r in complete}
    proofs = []
    for prior, row in pairs:
        proof = dict(index=row["index"], message=row["message"], environment=row["environment"],
                     previous_call=call_id(prior), call=call_id(row))
        if "describe_poll" in row:
            marker = row["describe_poll"]
            activity = row.get("activity")
            position = marker.get("position") if isinstance(marker, dict) else None
            if (not isinstance(activity, str) or not re.fullmatch(r"activity_[0-9a-f]{32}", activity)
                    or activity != prior.get("activity") or not nonterminal(position)
                    or marker.get("result_call_id") != call_id(prior)):
                raise ValueError("describe poll marker differs from its previous activity or result")
            proof.update(activity=activity, position=position)
        else:
            proof["activity"] = row["activity"]

        if tape and tape.is_file():
            before, activity = recorded_describe(prior, calls, receipts)
            after, current = recorded_describe(row, calls, receipts)
            if current != activity or activity != proof["activity"]:
                raise ValueError("recorded describe poll changed activity")
            result = after.get("describe_result")
            if "describe_retry" in row:
                if (not result or result.get("tool_call_id") != call_id(prior)
                        or result.get("content") != 'tool error: Failed("Running")'):
                    raise ValueError("describe retry differs from the recorded tool result")
            else:
                result = result or {}
                try:
                    content = json.loads(result.get("content", "null"))
                except (TypeError, ValueError) as exc:
                    raise ValueError("describe poll has no successful recorded tool result") from exc
                if (result.get("tool_call_id") != call_id(prior) or not isinstance(content, list)
                        or len(content) != 1 or not nonterminal(content[0])
                        or content[0] != proof["position"]):
                    raise ValueError("describe poll marker differs from the recorded tool result")
            proof.update(activity=activity, recorder_ordinals=[before["ordinal"], after["ordinal"]],
                         request_sha256=[before["request_sha256"], after["request_sha256"]])
        if "describe_retry" not in row:
            proofs.append(proof)
    return proofs
