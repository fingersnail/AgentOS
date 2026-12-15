"""Count E1 Linux HTTP traffic independently of the CLI's success-only counters."""
from collections import Counter
import hashlib
import json


def provider_rounds(records):
    """Read a complete permutation of native receipts in logical order.

    host_fixture workers append after flushing the last frame and hashing
    the response. A later turn can finish that bookkeeping first. Keep
    ambiguous or partial evidence intact for the caller's discrepancy audit.
    Request order is checked independently on the wire.
    """
    turns = [r.get("logical_round") for r in records]
    if all(type(t) is int for t in turns) and sorted(turns) == list(range(len(records))):
        return sorted(records, key=lambda r: r["logical_round"])
    return records


def counts(directory):
    if directory.parent.name != "cells" or directory.parent.parent.name != "guest":
        return None
    guest = directory.parents[1]
    plan = guest.parent.parent / "logical-plans.json"
    raw = guest / "raw" / (directory.name + ".json")
    if not (plan.is_file() and raw.is_file()):
        return None
    plans = json.loads(plan.read_bytes())
    data = json.loads(raw.read_bytes())
    sessions = data["sessions"]
    if len(plans) == 1:
        expected = int(data["requested"]) * len(next(iter(plans.values()))["rounds"])
    else:
        if len(sessions) != data["requested"]:
            raise ValueError("mixed-task Linux capture lacks the registered session assignments")
        expected = sum(len(plans[s["task"]]["rounds"]) for s in sessions)
    log = directory / "delay.jsonl"
    complete = actual = digest = None
    controls = Counter()
    registered = Counter((row["session"], json.dumps(control, sort_keys=True))
                         for row in sessions for control in row.get("shell_controls", [])
                         if row["task"] in plans and control["round"] in plans[row["task"]].get("terminal_observations", ()))
    if log.is_file():
        actual = complete = 0
        h = hashlib.sha256()
        with log.open("rb") as stream:
            for line in stream:
                h.update(line)
                if line.strip():
                    actual += 1
                    receipt = json.loads(line)
                    complete += receipt["status"] == "complete"
                    if "shell_control" in receipt and receipt["status"] == "complete":
                        controls[(receipt["session"],json.dumps(receipt["shell_control"],sort_keys=True))] += 1
        digest = h.hexdigest()
    return dict(planned=expected, control_requests=sum(controls.values()),
                verified_control_requests=sum((controls & registered).values()), actual=actual, complete=complete, wire_sha256=digest,
                sessions=data["requested"], missing_model_calls=sum(s.get("model_calls") is None for s in sessions),
                **{k: data.get(k) for k in ("cli", "scheduler", "interpreter")})


def verify_controls(row, plan, *, failed_terminal=None):
    """Only diagnostics may supply a corroborated failed terminal for linkage."""
    controls = row.get("shell_controls", [])
    terminals = row.get("shell_terminals", [])
    if len(controls) != row.get("pending_tool_polls", 0):
        raise ValueError("native shell control count differs from the session receipt")
    by_round = {}
    for item in [*controls, *terminals]:
        by_round.setdefault(item["round"], []).append(item)
    prior = 0
    for turn, chain in sorted(by_round.items()):
        if turn not in plan.get("terminal_observations", ()) or len(chain) < 2:
            raise ValueError("native shell control outside its terminal operation")
        cursor = 0
        activity = chain[0]["activity"]
        for index, item in enumerate(chain):
            source = turn + prior + index
            if (item["activity"] != activity or item["offset"] != cursor or item["next_offset"] < cursor
                    or item["source"] != f"call_{source}" or len(bytes.fromhex(item["page_sha256"])) != 32
                    or len(bytes.fromhex(item["result_sha256"])) != 32 or item["result_bytes"] < 1):
                raise ValueError("native continuation lost its activity, call or output position")
            if index and item.get("since_control_ns", -1) < 0:
                raise ValueError("native shell control missing elapsed wait")
            cursor = item["next_offset"]
            if index == len(chain)-1:
                if (item not in terminals or item["state"] != "completed"
                        or (item["exit_code"] != 0 and item is not failed_terminal)):
                    raise ValueError("native shell control missing its real terminal result")
            else:
                if item.get("id") != f"call_{source+1}" or item["state"] != "running" or item["exit_code"] is not None:
                    raise ValueError("native control was not prompted by a running observation")
                args = item["arguments"]
                if item["kind"] != chain[0]["kind"]:
                    raise ValueError("native control changed its read operation")
                if item["kind"] == "session_result":
                    budget = (plan.get("job_lifetime_ms", {}).get(str(turn))
                              or plan.get("terminal_job_lifetime_ms", {}).get(str(turn)))
                    if (not budget or not isinstance(activity, str) or len(activity) != 32 or len(bytes.fromhex(activity)) != 16
                            or args != dict(code="", resume=activity) or item["next_offset"] != 0
                            or item["page_sha256"] != hashlib.sha256(b"").hexdigest()):
                        raise ValueError("resident control sent input or switched execution")
                elif item["kind"] == "write_stdin":
                    if str(args["session_id"]) != activity or args["chars"] != "" or args["yield_time_ms"] != 5000:
                        raise ValueError("native control sent new input or switched process")
                elif item["kind"] != "TaskOutput" or args != dict(task_id=activity, block=True, timeout=30000):
                    raise ValueError("unregistered native control")
        prior += len(chain)-1
    return controls
