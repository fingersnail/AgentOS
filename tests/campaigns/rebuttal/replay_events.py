"""Per-lane evidence against the enrolled source, independent of grading and ratios.

Run with PYTHONPATH=tests python3 -m campaigns.rebuttal.replay_events CELL
--inputs trace-inputs.csv --roster ROSTER --seal-sha256 SHA. Each line describes
one observable arm. Missing arms and unassigned events are explicit. An empty
list of differences only covers the observed bytes and events.
"""

import argparse
import base64
import csv
import hashlib
import json
import re
import zlib
from collections import Counter, defaultdict
from pathlib import Path

from q1 import shell_controls
from q1.bundle_task import logical_replies
from q1.linux_wire import provider_rounds, verify_controls
from q1.recorded_plan import script_digest
from q1.recorded_tools import OUTPUT
from q1.replay_bundle import validate

from .replay_work import Seal


def require(condition, message):
    if not condition:
        raise ValueError(message)


def source(roster, row):
    folder = Path(roster) / row["bundle"]
    pack = validate(folder, row["bundle_sha256"])
    script = json.loads((folder / "blobs" / pack["script"]).read_bytes())
    require(
        pack["task"] == row["task"] == script["task"] and pack["provider_source"] == row["source"],
        "Different recorded task",
    )
    require(
        script_digest(script["rounds"]) == script["script_sha256"] == row["script_sha256"],
        "Different recorded script",
    )
    actions, _ = logical_replies(script, row["script_sha256"], row["source"] == "recorded")
    # A recording may include the entire conversation in each successive request.
    # Repeated result history is a single observation of a tool call.
    results = {}
    for turn in script["rounds"]:
        for item in turn.get("tool_results", []):
            if "call_id" in item:
                require(
                    results.setdefault(item["call_id"], item.get("output")) == item.get("output"),
                    "Conflicting results for a recorded call",
                )
    outputs = {}
    for i, turn in enumerate(script["rounds"]):
        for j, op in enumerate(turn["operations"]):
            value = results.get(op.get("call_id"))
            parts = OUTPUT.split(value, maxsplit=1) if isinstance(value, str) else []
            if len(parts) == 2:
                outputs[i, j] = parts[1].encode()
    return {
        "task": row["task"],
        "mode": row["mode"],
        "source": row["source"],
        "bundle": row["bundle_sha256"],
        "script": row["script_sha256"],
        "blob": pack["script"],
        "actions": actions,
        "outputs": outputs,
        "rounds": [r["logical_sha256"] for r in script["rounds"]],
        "result_count": len(results),
    }


def trace(expected, events, script):
    """Keep transport errors, controls and logical responses on separate axes."""
    counts = Counter()
    first_seen = {}
    first_position = None
    logical = []
    first = None
    modes = set()
    seeds = set()
    for position, event in enumerate(sorted(events, key=lambda row: row["start_ns"])):
        counts["requests"] += 1
        modes.add(str(event.get("mode", "")))
        if "seed" in event:
            seeds.add(str(event["seed"]))
        number = event.get("logical_round")
        issue = None
        if event.get("status") != "complete":
            counts["request_errors"] += 1
            error = event.get("native_interpreter_error") or {}
            issue = "request error"
            if error:
                issue += f" (exit {error.get('exit_code')})"
                number = error.get("logical_round")
        elif event.get("shell_control") and number is None:
            counts["controls"] += 1
            continue
        elif type(number) is not int or not 0 <= number < len(expected):
            counts["extra"] += 1
            issue = "extra response"
        else:
            if number in first_seen:
                counts["duplicates"] += 1
                issue = "duplicate"
            else:
                first_seen[number] = position
            if (
                event.get("script_sha256") != script
                or event.get("logical_sha256") != expected[number]
                or event.get("origin_sha256") != event.get("forwarded_sha256")
            ):
                counts["wrong"] += 1
                issue = issue or "different response"
            logical.append(event)
        if issue and not first:
            first_position = position
            first = (number if type(number) is int else len(logical), issue)
    # Compare first arrivals with the source restricted to observed turns.
    # A missing turn or a retry cannot move every later turn out of order.
    for turn, expected_turn in zip(first_seen, sorted(first_seen)):
        if turn != expected_turn:
            counts["out_of_order"] += 1
            if first_position is None or first_seen[turn] <= first_position:
                first_position = first_seen[turn]
                first = (turn, "out of order")
    missing = sorted(set(range(len(expected))) - first_seen.keys())
    counts["missing"] = len(missing)
    counts["responses"] = len(logical)
    if missing and (not first or first[0] > missing[0]):
        first = (missing[0], "missing response")
    return counts, first, logical, sorted(modes - {""}), sorted(seeds)


def plan_for(seal, folder, src):
    plan = seal.read(folder / "logical-plans.json")[src["task"]]
    require(
        plan["sha256"] == src["script"]
        and plan["round_sha256"] == src["rounds"]
        and plan["rounds"] == src["actions"],
        "Adapter plan differs from the enrolled source",
    )
    for step in plan.get("recorded_sessions", {}).values():
        pos = step["ordinal"], step["operation"]
        if "original_sha256" in step:
            require(
                pos in src["outputs"]
                and step["original_sha256"] == hashlib.sha256(src["outputs"][pos]).hexdigest(),
                "Original output not in source",
            )
    return plan


def lines(seal, path):
    seal.verify(path)
    with path.open("rb") as stream:
        yield from map(json.loads, stream)


def observations(src, lane, wire, provider, native):
    c, first, steps, modes, seeds = trace(src["rounds"], wire, src["script"])
    if native:
        provider = provider_rounds(provider)
    if len(steps) != len(provider):
        c["provider_count_difference"] += abs(len(steps) - len(provider))
        first = first or (min(len(steps), len(provider)), "provider count")
    for i, (event, peer) in enumerate(zip(steps, provider)):
        if (
            (native and type(peer.get("logical_round")) is not int)
            or event["logical_round"] != peer.get("logical_round" if native else "sequence")
            or event.get("logical_sha256") != peer.get("logical_sha256")
            or event.get("script_sha256") != peer.get("script_sha256")
            or native
            and event.get("forwarded_sha256") != peer.get("wire_sha256")
        ):
            c["provider_disagreements"] += 1
            first = first or (i, "provider response")
    return {"lane": lane, "counters": c, "first": first, "delay": modes, "seeds": seeds}


def issue(row, turn, field, description, count=1):
    row["counters"][field] += count
    if row["first"] is None or turn < row["first"][0]:
        row["first"] = (turn, description)


def compare_output(row, key, item, plan, src):
    step = plan.get("recorded_sessions", {}).get(key)
    if not step:
        return
    pos = step["ordinal"], step["operation"]
    if (
        item["ordinal"] != pos[0]
        or item["operation"] != pos[1]
        or item["script"] != src["script"]
        or item["session"] != step["session"]
        or item["wait_ms"] != step["wait_ms"]
    ):
        issue(row, pos[0], "conflicts", "session identity or wait")
        return
    # The outer shell returns a structured receipt, not the subprocess bytes.
    payload = zlib.decompress(base64.b64decode(item["output_zlib_base64"], validate=True))
    digest = hashlib.sha256(payload).hexdigest()
    require(digest == item["output_sha256"] and len(payload) == item["output_bytes"], "Invalid output receipt")
    row["counters"]["early_exit"] += int(bool(item.get("early_exit")))
    if pos in src["outputs"]:
        row["counters"]["output_checks"] += 1
        if src["outputs"][pos] != payload:
            issue(row, pos[0], "output_differences", "observed output bytes differ")
        row.setdefault("session_bytes", {})[pos] = payload


def streams(row, plan, src):
    """Distinguish process output crossing a poll boundary from changed bytes."""
    parts = defaultdict(list)
    for step in plan.get("recorded_sessions", {}).values():
        parts[step["session"]].append((step["ordinal"], step["operation"]))
    actual = row.pop("session_bytes", {})
    for keys in parts.values():
        if not all(k in actual and k in src["outputs"] for k in keys):
            row["counters"]["partial_streams"] += 1
            continue
        row["counters"]["checked_streams"] += 1
        ordered = sorted(keys)
        if b"".join(actual[k] for k in ordered) != b"".join(src["outputs"][k] for k in ordered):
            row["counters"]["different_streams"] += 1
        elif any(actual[k] != src["outputs"][k] for k in ordered):
            row["counters"]["shifted_streams"] += 1


CALL = re.compile(r"file_([0-9a-f]{32})_(\d+)_(\d+)")


def feedback(seal, folder, messages, *, pages=None):
    """Associate tool results with physical requests even when histories repeat."""
    path = folder / "tool-results.jsonl"
    results = defaultdict(dict)
    if not path.exists():
        return results
    calls = seal.read(folder / "model/calls.json")["calls"]
    by_request = defaultdict(list)
    for message, events in messages.items():
        for e in events:
            if e.get("request_sha256"):
                by_request[e["session"], e["request_sha256"]].append(
                    (e["start_ns"], message, e.get("logical_round"))
                )
    wanted = shell_controls.page_ids(messages) if pages is not None else set()
    for record in lines(seal, path):
        if wanted:
            shell_controls.remember_page(record, wanted, pages)
        match = CALL.fullmatch(record.get("call") or "")
        if not match:
            continue
        message = "message_" + match[1]
        key = int(match[2]), int(match[3])
        data = record["result"]
        request = calls[record["request"]]
        candidates = by_request[request["session"], request["wire_request_sha256"]]
        parent = max((v for v in candidates if v[0] <= request["start_ns"]), key=lambda v: v[0], default=None)
        value = results[message].setdefault(key, {"content": data, "turns": set(), "conflict": False})
        if value["content"] != data:
            value["conflict"] = True
        if parent and parent[1] == message and parent[2] is not None:
            value["turns"].add(parent[2])
    return results


def expired_read(control, rejected, records):
    """A rejected provider request can carry the real, unsuccessful wait_* result."""
    if not (control and control["state"] == "running" and rejected.get("status") == "error"
            and rejected.get("stage") == "fixed gateway" and rejected.get("transport_error") is False
            and rejected.get("forwarded_frames") == 0 and "logical_round" not in rejected
            and rejected.get("reason") == "shell job ended in state timed_out"):
        return False
    record = records.get(control["id"])
    if record is None:
        return False
    job = json.loads(record["result"])
    # The error text alone cannot identify the command. Require a contiguous,
    # complete terminal page from the activity we actually asked to read.
    if (record["call"] != control["id"] or job["state"] != "timed_out" or job["exit_code"] is not None
            or job["activity"] != control["activity"] or job["output"] != control["output"]
            or job["version"] < control["version"] or job["total_bytes"] < control["total_bytes"]
            or job["offset"] != control["next_offset"] or job["next_offset"] != job["total_bytes"]
            or job["stream"] != "stdout+stderr" or job["truncated"] is not False):
        raise ValueError("inconsistent timed-out shell page")
    if "bytes" in job and not isinstance(job["bytes"], list):
        raise ValueError("invalid timed-out shell byte array")
    data = bytes(job["bytes"]) if "bytes" in job else job["text"].encode()
    if len(data) != job["next_offset"] - job["offset"]:
        raise ValueError("invalid timed-out shell output length")
    return True


def guest_controls(row, wire, message, plan, records):
    """Reconcile physical reads with activity pages, including incomplete captures."""
    counts = row["counters"]
    if not counts["controls"]:
        return
    turn = 0
    previous = current = None

    def ordered():
        nonlocal turn, previous, current
        for call in sorted(wire, key=lambda event: event["start_ns"]):
            previous, current = current, call
            if call.get("shell_control") and call.get("script_sha256") != plan["sha256"]:
                raise ValueError("shell control belongs to another script")
            yield call
            if type(call.get("logical_round")) is int:
                turn = call["logical_round"]

    try:
        _, proof = shell_controls.logical_calls(ordered(), message, plan, records)
    except shell_controls.MissingTerminal as exc:
        counts["linked_controls"] += exc.linked
        reason = str(exc)
        if current and current.get("status") == "error":
            reason = "request rejected before shell terminal was verified"
            try:
                control = previous and previous.get("shell_control")
                if exc.count == 1 and expired_read(control, current, records):
                    # Do not count the rejected HTTP as a response or permit
                    # a successful delivery. Only the activity has closed.
                    counts["linked_controls"] += exc.open_reads
                    issue(row, exc.turn, "terminal_timeouts", "shell job timed out")
                    return
            except (AttributeError, KeyError, TypeError, ValueError, OverflowError):
                issue(row, exc.turn, "control_conflicts", "invalid timed-out shell receipt")
        counts["open_controls"] += exc.open_reads
        issue(row, exc.turn, "missing_terminals", reason, exc.count)
    except KeyError:
        issue(row, turn, "control_conflicts", "missing shell control receipt or field")
    except ValueError as exc:
        issue(row, turn, "control_conflicts", str(exc))
    else:
        counts["linked_controls"] += proof["count"]


def guest(seal, folder, src, width):
    plan = plan_for(seal, folder, src)
    capture = seal.read(folder / "capture.json")
    require(capture["bundle_sha256"] == src["bundle"], "Wrong guest input bundle")
    ids = {r["id"]: r for r in capture["rows"]}
    require(len(ids) == len(capture["rows"]) and set(ids) <= set(range(width)), "Invalid guest lane index")
    events, provider = defaultdict(list), defaultdict(list)
    # An expired session can lack a final message in the export. Only bind a
    # partial transcript when provider and transport agree on its lane.
    lanes = {}
    for item in lines(seal, folder / "provider.jsonl"):
        if item.get("logical_sha256"):
            require(lanes.setdefault(item["index"], item["message"]) == item["message"], "Ambiguous provider lane")
            provider[item.get("message")].append(item)
    for event in lines(seal, folder / "delay.jsonl"):
        message = event.get("message") or lanes.get(event.get("session"))
        if message and event.get("session") in lanes:
            require(message == lanes[event["session"]], "Different provider and transport lanes")
        events[message].append(event)
    # Read physical wait_* pages and logical results from the same sealed file.
    records = {}
    returns = feedback(seal, folder, events, pages=records)
    commands = [[action[0] for action in turn] for turn in plan["guest"]]
    expected = {(i, j) for i, turn in enumerate(commands) for j in range(len(turn))}
    rows = []
    for lane in range(width):
        delivery = ids.get(lane, {})
        message = delivery.get("message") or lanes.get(lane)
        require(not message or lanes.get(lane, message) == message, "Different delivery and provider lanes")
        sent = provider.pop(message, []) if message else []
        wire = events.pop(message, []) if message else []
        row = observations(src, lane, wire, sent, False)
        guest_controls(row, wire, message, plan, records)
        c = row["counters"]
        c["delivered"] = int(bool(delivery.get("file")))
        c["planned_tools"] = len(expected)
        for i, event in enumerate(sent):
            tools = event.get("tools", [])
            c["observed_tools"] += len(tools)
            # Each physical offer, including a retry, names its source turn.
            turn = event.get("sequence")
            if type(turn) is not int or not 0 <= turn < len(commands):
                issue(row, i, "wrong_action_rounds", "invalid adapter turn")
            elif tools != commands[turn]:
                issue(row, turn, "wrong_action_rounds", "adapter action order")
        actual = returns.pop(message, {})
        c["result_ids"] = len(actual)
        for i, j in sorted(expected - actual.keys()):
            issue(row, i, "no_result_receipt", "tool result not observed")
        for (i, j), receipt in sorted(actual.items()):
            if (i, j) not in expected:
                issue(row, i, "extra_results", "unplanned tool result")
            if receipt["conflict"]:
                issue(row, i, "conflicts", "conflicting tool history")
            if not receipt["turns"]:
                c["unlinked_results"] += 1
            elif min(receipt["turns"]) != i + 1:
                issue(row, i, "result_order", "result not in following logical request")
            key = f"{i}/{j}"
            if key in plan.get("recorded_sessions", {}):
                try:
                    text = json.loads(receipt["content"]).get("text")
                except (ValueError, AttributeError):
                    text = None
                try:
                    observer = json.loads(text[5:]) if isinstance(text, str) and text.startswith("Q593 ") else None
                except ValueError:
                    observer = None
                if observer is not None:
                    compare_output(row, key, observer, plan, src)
                else:
                    c["output_unavailable"] += 1
        streams(row, plan, src)
        rows.append(row)
    return rows, sum(map(len, events.values())), sum(map(len, provider.values())), sum(map(len, returns.values()))


def native_actions(row, plan, batch, peer, wire):
    """Check the CLI wrapper for each action and the causal chain of live reads."""
    tools = peer.get("tools", [])
    count = row["counters"]
    count["planned_tools"] = expected = len(plan["linux"])
    count["observed_tools"] = len(tools)
    count["native_tool_errors"] = len(peer.get("errors", []))
    # The plan's signed operations are grouped into one invocation per turn.
    # A tool name is evidence of the wrapper, not the subprocess output.
    for turn in range(max(expected, len(tools))):
        if turn >= len(tools):
            issue(row, turn, "missing_actions", "native action missing")
            continue
        if turn >= expected:
            issue(row, turn, "extra_actions", "extra native action")
            continue
        namespace, tool = tools[turn]
        if plan.get("terminal_session") is not None:
            allowed = {"exec_command" if turn == 0 else "write_stdin"}
        elif batch["interpreter"] == "resident":
            allowed = {"mcp__session__python"}
        elif batch["cli"] == "codex":
            allowed = {"shell_command", "shell"} if plan.get("codex_sync_shell") else {"exec_command"}
        else:
            allowed = {"Bash", "bash"}
        name = f"{namespace}__{tool}" if namespace else tool
        if name not in allowed:
            issue(row, turn, "wrong_action_rounds", "different native action")

    controls = peer.get("shell_controls", [])
    observed = []
    preceding = None
    ordered = sorted(wire, key=lambda e: e["start_ns"])
    for event in ordered:
        if event["status"] != "complete":
            continue
        control = event.get("shell_control")
        if control is None:
            preceding = event.get("logical_round")
        elif control.get("kind") == "replay_end":
            if not plan.get("final_tool_reply") or control["after_round"] != preceding:
                issue(row, preceding or 0, "result_order", "unexpected transport closeout")
        else:
            observed.append(control)
            if preceding is None or control["round"] != preceding:
                issue(
                    row,
                    control["round"],
                    "result_order",
                    "control outside its logical turn",
                )
    if observed != controls:
        i = next(
            (i for i, pair in enumerate(zip(observed, controls)) if pair[0] != pair[1]),
            min(len(observed), len(controls)),
        )
        turn = min(stream[i]["round"] for stream in (controls, observed) if i < len(stream))
        issue(row, turn, "control_conflicts", "provider and wire controls differ")
    terminals = peer.get("shell_terminals", [])
    if controls or terminals or peer.get("polls"):
        try:
            # A failed process can still close a read chain. The adapter
            # records its terminal before rejecting the next model request.
            failed = None
            if terminals and controls and observed == controls and len(ordered) >= 2:
                end = terminals[-1]
                code = end["exit_code"]
                reason = f"native adapter process exited {code}"
                if (type(code) is int and code != 0 and peer.get("errors") == [reason]
                        and ordered[-1]["status"] == "error" and ordered[-1].get("reason") == reason
                        and ordered[-2].get("shell_control") == controls[-1]
                        and ordered[-2]["start_ns"] < ordered[-1]["start_ns"]
                        and end["round"] == preceding == controls[-1]["round"]):
                    failed = end
            verify_controls(dict(peer, pending_tool_polls=peer.get("polls", 0)), plan,
                            failed_terminal=failed)
        except ValueError as exc:
            # The verifier checks a whole history. Locate the first broken
            # chain without attributing it to an earlier successful read.
            for turn in sorted({x["round"] for x in controls + terminals}):
                prefix = [x for x in controls if x["round"] <= turn]
                ends = [x for x in terminals if x["round"] <= turn]
                try:
                    verify_controls(
                        {
                            "pending_tool_polls": len(prefix),
                            "shell_controls": prefix,
                            "shell_terminals": ends,
                        },
                        plan,
                    )
                except ValueError as error:
                    issue(row, turn, "control_conflicts", str(error))
                    break
            else:
                issue(row, preceding or 0, "control_conflicts", str(exc))
        else:
            if observed == controls and not count["result_order"]:
                count["linked_controls"] = len(controls)
                if failed is not None:
                    issue(row, failed["round"], "native_tool_errors", reason, count=0)


def linux(seal, folder, src, width):
    plan = plan_for(seal, folder, src)
    for cell in sorted((folder / "round-1/guest/cells").glob("*")):
        if not (cell / "delay.jsonl").is_file():
            continue
        events = defaultdict(list)
        for event in lines(seal, cell / "delay.jsonl"):
            events[event.get("session")].append(event)
        provider = seal.read(cell / "provider.json")
        batch = seal.read(cell / "raw" / (cell.name + ".json"))
        by_lane = {r["session"]: r for r in batch["sessions"]}
        require(
            len(provider) <= width
            and len(batch["sessions"]) == len(by_lane)
            and set(by_lane) <= set(range(width)),
            "Invalid native lane index",
        )
        rows = []
        for lane in range(width):
            actual = by_lane.get(lane, {})
            peer = provider[lane] if lane < len(provider) else {}
            wire = events.pop(lane, [])
            row = observations(src, lane, wire, peer.get("file_rounds", []), True)
            native_actions(row, plan, batch, peer, wire)
            c = row["counters"]
            c["delivered"] = int(bool((actual.get("original_check") or {}).get("sha256")))
            # Per-turn CLI tools wrap sequential commands. Only observations with
            # a signed session coordinate expose an independent output digest.
            found = set()
            for raw in actual.get("recorded_session_files", {}).values():
                item = json.loads(raw)
                i = item["ordinal"]
                key = f"{i}/{item['operation']}"
                step = plan.get("recorded_sessions", {}).get(key)
                if key in found or not step:
                    issue(row, i, "conflicts", "session identity or wait")
                    continue
                found.add(key)
                compare_output(row, key, item, plan, src)
            c["result_ids"] = len(found)
            for key in sorted(plan.get("recorded_sessions", {}).keys() - found):
                issue(row, int(key.split("/")[0]), "no_result_receipt", "session observation missing")
            streams(row, plan, src)
            rows.append(row)
        yield cell.name, (rows, sum(map(len, events.values())), 0, 0)


def audit(cell, seal_sha256, sources):
    """Yield arm, enrolled source, lane counts and any unattributed physical evidence."""
    cell = Path(cell)
    seal = Seal(cell, seal_sha256)
    if cell.parent.name == "E1":
        task, mode, width, _, _ = cell.name.rsplit("-", 4)
        src = sources[task, mode]
        folder = seal.root / "pair/data"
        if "pair/data/gateway/capture.json" in seal.files:
            yield "gateway", src, guest(seal, folder / "gateway", src, int(width))
        if "pair/data/linux/logical-plans.json" in seal.files:
            for arm, results in linux(seal, folder / "linux", src, int(width)):
                yield arm, src, results
    elif cell.parent.name == "E6" and cell.name.startswith("native-"):
        task = cell.name.removeprefix("native-").rsplit("-", 1)[0]
        for side in ("A", "B"):
            src = sources[task, side]
            yield side, src, guest(seal, seal.root / side / "data", src, 128)
    elif cell.parent.name == "E6" and cell.name.startswith("model-io-"):
        task, width, _ = cell.name.removeprefix("model-io-").rsplit("-", 2)
        src = sources[task, "A"]
        for side in ("off", "on"):
            yield side, src, guest(seal, seal.root / side / "data", src, int(width))
    else:
        raise ValueError("Expected a paired terminal replay")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cell", type=Path)
    parser.add_argument("--inputs", type=Path, required=True)
    parser.add_argument("--roster", type=Path, required=True)
    parser.add_argument("--seal-sha256", required=True)
    args = parser.parse_args()
    with args.inputs.open(newline="") as table:
        inputs = {(r["task"], r["mode"]): r for r in csv.DictReader(table)}

    class Sources(dict):
        def __missing__(self, key):
            value = self[key] = source(args.roster, inputs[key])
            return value

    seen = []
    for arm, src, (lanes, wire, replies, results) in audit(args.cell, args.seal_sha256, Sources()):
        seen.append(arm)
        print(
            json.dumps(
                {
                    "arm": arm,
                    "source": src["source"],
                    "bundle": src["bundle"],
                    "script": src["script"],
                    "window": [0, len(src["rounds"])],
                    "concurrency": len(lanes),
                    "unassigned": {"requests": wire, "replies": replies, "results": results},
                    "lanes": lanes,
                }
            )
        )
    expected = 9 if args.cell.parent.name == "E1" else 2
    if len(seen) != expected:
        raise SystemExit(f"Only {len(seen)} of {expected} registered arms have receipts")


if __name__ == "__main__":
    main()
