"""Reconcile fixed-provider arrivals with the delay proxy's delivery receipts."""
import argparse
from collections import Counter, defaultdict
import json
from q1.row_archive import read_rows
from pathlib import Path
import re

from q1.describe_polls import describe_polls
from q1.provider_trace import read_provider_trace
from q1_trace import write


FIXED_TASK_PLANS = {
    "log-summary": {"worker_tool_calls": 13, "max_final_replies": 2},
    "regex-log": {"worker_tool_calls": 12, "max_final_replies": 6},
    "cancel-async-tasks": {"worker_tool_calls": 18, "max_final_replies": 9},
    "processing-pipeline": {"worker_tool_calls": 34, "max_final_replies": 9},
}


# Each entry is one worker response. A list groups independent calls sharing it.
BOUND_TOOL_STEPS = {
    "log-summary": ["work.buffer", "work.compute", "file_write", "file_read"],
    "regex-log": ["file_write", "shell_run", "file_read"],
    "cancel-async-tasks": ["file_write", "shell_run", "file_read"],
    "processing-pipeline": [["file_write"] * 7, "shell_run", ["file_edit"] * 2,
                            "shell_run", ["file_read"] * 4],
}


def gateway_plans(arrivals, plans):
    versions = {r.get("worker_plan") for r in arrivals if r.get("role") == "worker"}
    if not versions or versions == {None}:
        return plans
    if versions == {"file-interface-v1"}:
        steps = BOUND_TOOL_STEPS | {"log-summary": ["work.buffer", "work.run_file", "file_read"]}
    elif versions == {"bound-tools-v1"}:
        steps = BOUND_TOOL_STEPS
    else:
        raise ValueError("mixed or unknown fixed worker plans")
    return {task: {"worker_tool_calls": len(steps[task]), "max_final_replies": 1,
                   "steps": steps[task]} for task in plans}


def json_lines(path):
    with path.open() as stream:
        return [json.loads(line) for line in stream if line.strip()]


def provider_step(row):
    # Delivery timestamps differ across observations of the same logical step.
    return json.dumps({k: v for k, v in row.items() if k not in ("begin_ns", "end_ns")},
                      sort_keys=True, separators=(",", ":"))


def describe_retries(arrivals):
    steps = set()
    for row in arrivals:
        if "error" in row:
            raise ValueError(f"fixed provider rejected a request: {row['error']}")
        if "describe_retry" in row:
            n = row["describe_retry"]
            if (row.get("task") != "log-summary" or row.get("tool") != "stream.describe"
                    or type(n) is not int or not 1 <= n <= 8):
                raise ValueError(f"invalid describe retry: {row}")
            # A transport retry can deliver the same describe step twice.
            steps.add(provider_step(row))
    return len(steps)


def transport_failure(row):
    return (row.get("transport_error") is True and type(row.get("forwarded_frames")) is int
            and row["forwarded_frames"] == 0 and row.get("stage") in ("upstream request", "upstream response")
            and type(row.get("session")) is int and bool(row.get("reason")))


def wire_counts(directory, arrivals):
    if arrivals and all("request_sha256" in row for row in arrivals):
        return Counter((row.get("index", row.get("session")), row["request_sha256"]) for row in arrivals)
    # The recorder receives the proxy's bytes before it normalizes model,
    # temperature and JSON for replay. Its tape's request_sha256 is normalized.
    tapes = list(directory.glob("model/calls.json")) + list(directory.glob("sessions/*/calls.json"))
    counts = Counter()
    for tape in tapes:
        for row in json.loads(tape.read_bytes())["calls"]:
            if "wire_request_sha256" not in row or "session" not in row:
                raise ValueError(f"recorder has no raw request hash or session in {tape}")
            counts[row["session"], row["wire_request_sha256"]] += 1
    return counts


def provider_delivery(complete, arrivals):
    session = complete["session"]
    start, finish = complete.get("start_ns"), complete.get("release_start_ns", complete.get("end_ns"))
    if not all(type(t) is int for t in (start, finish)):
        raise ValueError(f"cannot place delivery for session {session} on the provider clock")
    local = [(i, row) for i, row in enumerate(arrivals, 1) if row.get("index") == session]
    after = [(i, row) for i, row in local if start <= row["begin_ns"] <= finish]
    if len(after) != 1:
        raise ValueError(f"missing or ambiguous provider arrival for session {session}")
    last, replay = after[0]
    identity = {k: v for k, v in replay.items() if k not in ("begin_ns", "end_ns")}
    if not {"message", "task", "role", "tool"} <= identity.keys():
        raise ValueError(f"missing provider request content for session {session}")
    return last, identity, local


def delay_attempts(directory):
    attempts = json_lines(directory / "delay.jsonl")
    complete, errors = [], []
    for line, row in enumerate(attempts, 1):
        if row["status"] == "incomplete_request":
            continue
        if row["status"] == "complete":
            targets, observed = row["target_ns"], row["observed_ns"]
            if (row["origin_sha256"] == row["forwarded_sha256"] and targets
                    and len(observed) == len(targets) and all(a >= t for a, t in zip(observed, targets))):
                complete.append((line, row))
                continue
        if row["status"] == "error" and transport_failure(row):
            errors.append((line, row))
            continue
        raise ValueError(f"delay audit failed for session {row.get('session')}, call {row.get('ordinal')}: "
                         f"{row.get('stage', 'delivery')}, {row.get('forwarded_frames')} frames, "
                         f"{row.get('reason', 'response hash or release time')}")
    return complete, errors


def retry_proofs(directory, complete, errors, arrivals):
    if not errors:
        return [], Counter()
    if len(errors) > 2:
        raise ValueError(f"more than two transport retries in this trial ({len(errors)})")
    for line, row in complete + errors:
        digest = row.get("request_sha256")
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError(f"invalid request SHA-256 at delay line {line}")
    wire = wire_counts(directory, arrivals)
    steps, retries = Counter(), []
    for line, error in errors:
        session, digest = error["session"], error["request_sha256"]
        match = next(((i, r) for i, r in complete if i > line and r["session"] == session
                      and r["start_ns"] >= error["error_ns"] and r["request_sha256"] == digest
                      and ("ordinal" not in error or r.get("ordinal") == error["ordinal"])), None)
        if match is None:
            raise ValueError(f"no matching later complete request for session {session}, delay line {line}")
        success, delivery = match
        if "draw" in error and error["draw"] != delivery.get("draw"):
            raise ValueError(f"retry changed the sample draw for session {session}")
        proof = {"request_sha256": digest}
        if arrivals and "role" in arrivals[0] and "request_sha256" not in arrivals[0]:
            _, identity, local = provider_delivery(delivery, arrivals)
            proof.update(provider_request=identity,
                         provider_lines=[i for i, r in local if provider_step(r) == provider_step(identity)])
        if "provider_request" in proof:
            steps[provider_step(proof["provider_request"])] += 1
        retries.append(dict(session=session, stage=error["stage"], reason=error["reason"],
                            delay_line=line, complete_line=success, **proof))

    counts = Counter(map(provider_step, arrivals))
    for key, n in steps.items():
        if counts[key] != 1 + n:
            raise ValueError(f"request {key}: expected {1+n} provider arrivals, found {counts[key]}")
    expected = Counter((r["session"], r["request_sha256"]) for _, r in complete + errors)
    if wire != expected:
        raise ValueError("provider request hashes differ from the delay attempts")
    return retries, wire


def fixed_gateway_counts(arrivals, expected_messages, task_plans, guest_outputs, *, polls=None):
    """Validate fixed-gateway calls per guest message and report final replies."""
    task_plans = gateway_plans(arrivals, task_plans)
    expected_messages = Counter(expected_messages)
    outputs = {}
    for row in guest_outputs:
        index = row.get("id")
        if type(index) is not int or index in outputs:
            raise ValueError("guest gateway output has a missing or duplicate message id")
        received = isinstance(row["reply"], str) if "reply" in row else row.get("reply_received") is True
        if not received or row.get("gateway_error"):
            raise ValueError(f"guest gateway message {index} has no successful reply")
        outputs[index] = row.get("message")
    if len(outputs) != sum(expected_messages.values()):
        raise ValueError("guest gateway received-message count differs from the task plan")

    groups = defaultdict(list)
    for row in arrivals:
        task, index, message = row.get("task"), row.get("index"), row.get("message")
        if task not in task_plans:
            raise ValueError(f"provider arrival has an unknown task {task!r}")
        if type(index) is not int or not isinstance(message, str) or not message:
            raise ValueError("provider arrival is missing its guest message identity")
        groups[(task, index)].append(row)
    actual_messages = Counter(task for task, _ in groups)
    if actual_messages != expected_messages:
        raise ValueError(f"guest worker message counts differ from plan: expected {dict(expected_messages)}, "
                         f"observed {dict(actual_messages)}")
    indices = [index for _, index in groups]
    if len(set(indices)) != len(indices) or set(indices) != set(outputs):
        raise ValueError("provider worker messages do not match the guest gateway message ids")

    if polls is None:
        polls = describe_polls(arrivals)
    poll_counts = Counter((p["index"], p["message"]) for p in polls)
    final_counts = defaultdict(Counter)
    omitted = 0
    for (task, index), rows in groups.items():
        identities = {row["message"] for row in rows}
        if len(identities) != 1 or outputs[index] not in identities:
            raise ValueError(f"provider message identity differs from guest output {index}")
        roles = defaultdict(list)
        for row in rows:
            roles[row.get("role")].append(row)
        unknown_roles = set(roles) - {"steward", "router", "worker"}
        if unknown_roles:
            raise ValueError(f"guest message {index} has unexpected provider roles {sorted(unknown_roles)}")
        for role in ("steward", "router"):
            if len(roles[role]) != 1 or roles[role][0].get("tool") is not None:
                raise ValueError(f"guest message {index} requires exactly one {role} call")

        worker = roles["worker"]
        plan = task_plans[task]
        tool_positions = [i for i, row in enumerate(worker) if row.get("tool") is not None]
        if "steps" in plan:
            observed = [worker[i].get("tools", worker[i]["tool"]) for i in tool_positions]
            if observed != plan["steps"] or any("tools" in worker[i] and worker[i]["tools"][0] != worker[i]["tool"]
                                                for i in tool_positions):
                raise ValueError(f"guest message {index} worker tool groups differ from plan")
        # Both error retries and successful nonterminal polls follow real tool
        # results. The fixed plan contains one logical describe for this loop.
        planned_tools = len(tool_positions) - describe_retries(worker) - poll_counts[index, outputs[index]]
        if planned_tools != plan["worker_tool_calls"]:
            raise ValueError(f"guest message {index} worker tool calls: expected "
                             f"{plan['worker_tool_calls']}, observed {planned_tools}")
        last_tool = tool_positions[-1] if tool_positions else -1
        if any(row.get("tool") is None for row in worker[:last_tool + 1]):
            raise ValueError(f"guest message {index} has a final reply before its last tool result")
        finals = worker[last_tool + 1:]
        final_count = len(finals)
        if not 1 <= final_count <= plan["max_final_replies"]:
            raise ValueError(f"guest message {index} final replies: expected 1.."
                             f"{plan['max_final_replies']}, observed {final_count}")
        final_counts[task][final_count] += 1
        omitted += plan["max_final_replies"] - final_count

    distribution = {
        task: {str(count): messages for count, messages in sorted(final_counts[task].items())}
        for task in sorted(task_plans)
    }
    return dict(received_messages=len(groups), received_messages_by_task=dict(sorted(actual_messages.items())),
                final_reply_distribution=distribution, final_replies_omitted_from_plan=omitted)


def audit_calls(directory, planned, *, recorded=None, task_plans=None, expected_messages=None,
                guest_outputs=None):
    complete, errors = delay_attempts(directory)
    trace = directory / "provider.jsonl"
    arrivals = read_provider_trace(trace) if trace.is_file() else []
    describes = describe_retries(arrivals)
    retries, wire = retry_proofs(directory, complete, errors, arrivals)
    # A proven zero-frame transport replay contributes one physical request,
    # but only its delivered decision contributes to the worker's tool history.
    logical = arrivals
    if retries and arrivals:
        extra = Counter(provider_step(r["provider_request"]) if "provider_request" in r
                        else (r["session"], r["request_sha256"]) for r in retries)
        logical = []
        for row in arrivals:
            step = provider_step(row)
            key = step if step in extra else (row.get("index", row.get("session")), row.get("request_sha256"))
            if extra[key]:
                extra[key] -= 1
            else:
                logical.append(row)
    polls = describe_polls(logical, directory, complete)

    actual = planned if recorded is None else recorded
    if trace.is_file():
        actual = len(arrivals)
        if wire and sum(wire.values()) != actual:
            raise ValueError("provider and raw request recorder arrival counts differ")
        sessions = Counter(row.get("index", row.get("session")) for row in arrivals)
        delivered = Counter(r["session"] for _, r in complete)
        failed = Counter(r["session"] for _, r in errors)
        if delivered - sessions or sessions - (delivered + failed):
            raise ValueError("provider and delay arrival counts differ by session")
    elif wire:
        actual = sum(wire.values())
    if recorded is not None and actual != recorded:
        raise ValueError(f"fixed provider recorded {actual} calls, recorder observed {recorded}")
    if planned <= 0:
        raise ValueError("fixed-provider plan must contain calls")
    task_report = None
    if task_plans is not None:
        if expected_messages is None or guest_outputs is None:
            raise ValueError("fixed-gateway audit needs expected messages and guest outputs")
        task_plans = gateway_plans(logical, task_plans)
        plan_calls = sum(count * (2 + task_plans[task]["worker_tool_calls"]
                                  + task_plans[task]["max_final_replies"])
                         for task, count in Counter(expected_messages).items())
        if plan_calls != planned:
            raise ValueError(f"fixed-gateway task plan sums to {plan_calls}, expected {planned}")
        task_report = fixed_gateway_counts(logical, expected_messages, task_plans, guest_outputs, polls=polls)
        expected_actual = planned + describes + len(polls) + len(retries) - task_report["final_replies_omitted_from_plan"]
        if actual != expected_actual:
            raise ValueError(f"fixed provider recorded {actual} calls, expected {expected_actual} after "
                             f"{task_report['final_replies_omitted_from_plan']} omitted final replies")
    else:
        if not len(complete) <= actual <= len(complete) + len(errors):
            raise ValueError(f"fixed provider recorded {actual} calls, delay proxy observed "
                             f"{len(complete)} complete, {len(errors)} transport errors")
        if actual != planned + describes + len(polls) + len(retries):
            raise ValueError(f"fixed provider recorded {actual} calls, expected {planned} planned + "
                             f"{describes} describe retries + {len(polls)} describe polls + {len(retries)} transport retries")
    report = dict(status="PASS", planned_calls=planned, provider_calls=actual, complete_calls=len(complete),
                  describe_retries=describes, transport_retries=len(retries), retries=retries)
    if task_report is not None:
        report.update(task_report)
    if polls:
        report.update(describe_polls=len(polls), describe_poll_evidence=polls)
    return [row for _, row in complete], report


def timed_calls(directory, expected, *, recorded=None, task_plans=None, expected_messages=None,
                guest_outputs=None, save_reports=True, linux_counts=None):
    linux = None
    if directory.parent.name == "cells":
        from q1.linux_wire import counts
        linux = counts(directory)
        if linux is not None:
            # Preserve the independent counters even if the detailed audit
            # rejects the first delivery. Never load a stale report on disk.
            if linux_counts is not None:
                linux_counts.update(linux)
            expected = linux["planned"] + linux["verified_control_requests"]
            recorded = linux["actual"] if recorded is None else recorded
            if linux["actual"] is None:
                raise ValueError("registered Linux workload has no physical HTTP trace")
            if save_reports:
                write(directory / "linux-wire-counts.json", linux)
    calls, report = audit_calls(directory, expected, recorded=recorded, task_plans=task_plans,
                                expected_messages=expected_messages, guest_outputs=guest_outputs)
    if linux is not None:
        report.update(planned_logical_calls=linux["planned"], shell_control_requests=linux["verified_control_requests"])
    if save_reports:
        write(directory / "delay-audit.json", report)
    return calls


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path)
    parser.add_argument("--planned", type=int, required=True)
    parser.add_argument("--fixed-gateway", action="store_true",
                        help="audit fixed Q1 calls per guest message and report final-reply counts")
    args = parser.parse_args()
    try:
        fixed = {}
        if args.fixed_gateway:
            arrivals = read_provider_trace(args.trial / "provider.jsonl")
            messages = {(row["task"], row["index"]) for row in arrivals}
            expected_messages = Counter(task for task, _ in messages)
            guest_outputs = read_rows(args.trial / "gateway-outputs.json")
            fixed = dict(task_plans=FIXED_TASK_PLANS, expected_messages=expected_messages,
                         guest_outputs=guest_outputs)
        _, report = audit_calls(args.trial, args.planned, **fixed)
    except (OSError, KeyError, TypeError, ValueError) as exc:
        parser.exit(1, f"delay audit failed: {exc}\n")
    print(json.dumps(report, ensure_ascii=False, indent=2))
