"""Match Q046 control HTTPs to contiguous pages of the original shell activity."""
import hashlib
import json


class MissingTerminal(ValueError):
    """An observed command still has pending reads when its trace ends or advances."""

    def __init__(self, reason, pending, issued):
        super().__init__(reason)
        self.turn = min(page["round"] for page in pending.values())
        self.count = len(pending)
        # Each pending entry is the tail of a contiguous zero-based chain.
        self.open_reads = sum(page["number"] + 1 for page in pending.values())
        self.linked = issued - self.open_reads


def page_matches(claim, records):
    record = records[claim["source"]]
    job = json.loads(record["result"])
    data = bytes(job["bytes"]) if "bytes" in job else job["text"].encode()
    for key in ("activity", "output", "version", "state", "exit_code", "offset", "next_offset", "total_bytes"):
        if job[key] != claim[key]:
            raise ValueError("shell control differs from the captured tool result: " + key)
    if (len(data) != job["next_offset"] - job["offset"] or job["next_offset"] > job["total_bytes"]
            or job["truncated"] != (job["next_offset"] < job["total_bytes"])
            or claim["page_sha256"] != hashlib.sha256(data).hexdigest()
            or job["stream"] != "stdout+stderr"):
        raise ValueError("shell control page differs from its captured bytes")


def page_ids(trace):
    wanted = set()
    for calls in trace.values():
        for call in calls:
            if control := call.get("shell_control"):
                wanted.update((control["source"], control["id"]))
    return wanted


def remember_page(item, wanted, records):
    name = item.get("call")
    if name in wanted and records.setdefault(name, item)["result"] != item["result"]:
        raise ValueError("conflicting shell tool result for " + name)


def observations(root, trace):
    wanted = page_ids(trace)
    records = {}
    if wanted:
        with (root / "tool-results.jsonl").open() as stream:
            for line in stream:
                remember_page(json.loads(line), wanted, records)
    return records


def check_successor(old, page):
    if (page["offset"] != old["next_offset"] or page["activity"] != old["activity"]
            or page["output"] != old["output"] or page["version"] < old["version"]
            or page["total_bytes"] < old["total_bytes"]):
        raise ValueError("shell control changed activity or skipped published output")
    if old["state"] == "completed" and any(page[k] != old[k] for k in ("state", "exit_code", "total_bytes")):
        raise ValueError("completed shell changed while reading its output")


def logical_calls(calls, message, plan, records):
    logical = []
    pending = {}
    ids = set()
    previous = None
    wait_ns = 0
    control_bytes = 0
    for call in calls:
        if previous and previous.get("shell_control"):
            if call["start_ns"] < previous["end_ns"]:
                raise ValueError("overlapping shell control and its result")
            wait_ns += call["start_ns"] - previous["end_ns"]
        previous = call
        for closed in call.get("shell_terminals", []):
            source = closed["source"]
            if source not in pending:
                continue  # a retained worker history can include an older terminal receipt
            old = pending.pop(source)
            page_matches(closed, records)
            coord = f'{old["round"]}/{old["index"]}'
            expected_exit = plan.get("shell_exit_codes", {}).get(coord, plan.get("shell_previews", {}).get(coord, {}).get("exit_code", 0))
            check_successor(old, closed)
            if (closed["state"] != "completed" or closed["exit_code"] != expected_exit
                    or closed["next_offset"] != closed["total_bytes"] or closed["index"] != old["index"]
                    or closed["round"] != old["round"] or closed["number"] != old["number"] + 1):
                raise ValueError("unfinished shell control returned a different or incomplete terminal page")
            control_bytes += closed["next_offset"] - closed["offset"]
        control = call.get("shell_control")
        if not control:
            if pending:
                raise MissingTerminal("logical turn advanced before a real shell terminal", pending, len(ids))
            logical.append(call)
            continue
        turn, index, number = control["round"], control["index"], control["number"]
        stem = f"{message.removeprefix('message_')}_{turn}_{index}"
        coord = f"{turn}/{index}"
        if (call["status"] != "complete" or control["kind"] != "shell_output"
                or coord not in plan.get("terminal_observations", [])
                or turn != len(logical) - 1 or control["id"] != f"wait_{stem}_{number}"
                or control["id"] in ids or "logical_round" in call
                or any(call["target_ns"]) or call["origin_sha256"] != call["forwarded_sha256"]):
            raise ValueError("unregistered, duplicated or late shell control")
        page_matches(control, records)
        source = control["source"]
        if number == 0:
            if source != f"file_{stem}" or control["offset"] != 0:
                raise ValueError("wrong initial foreground page")
            if control["state"] != "running":
                preview = plan.get("shell_previews", {}).get(coord)
                if (not preview or plan.get("execution") != "native-tools"
                        or plan["guest"][turn][index][0] != "native_run"
                        or control["next_offset"] != preview["preview_bytes"]
                        or control["next_offset"] >= control["total_bytes"]):
                    raise ValueError("expected a running observation or a truncated native preview")
        else:
            old = pending.pop(source)
            if source != f"wait_{stem}_{number-1}":
                raise ValueError("out-of-order shell control")
            check_successor(old, control)
            control_bytes += control["next_offset"] - control["offset"]
        if (control["state"] not in ("running", "completed") or control["wait"] != (control["state"] == "running")
                or (not control["wait"] and control["next_offset"] == control["total_bytes"])):
            raise ValueError("unnecessary or invalid shell continuation")
        pending[control["id"]] = control
        ids.add(control["id"])
    if pending:
        raise MissingTerminal("missing terminal return for issued shell control", pending, len(ids))
    return logical, {"count": len(ids), "output_bytes": control_bytes, "wait_ns": wait_ns}
