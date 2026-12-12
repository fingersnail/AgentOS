"""Replay Q1 turns with the stock Linux clients against the same trace provider as the guest."""
from collections import defaultdict
from contextlib import nullcontext
from graphlib import TopologicalSorter
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile

from .q1_cli import command, final_text, namespace
from .q1_relay import outside
from .trace_entry import build_entry
from q1.proxy import Recorder, serving
from q1.trace import check_wakes
from q1.trace_model import TraceModel, model_slots, native_tool_timeout_ms
from q1.trace_run import model_score
from q1_trace import write


def releases(plan):
    """Match actual message deliveries and reached event steps to turn subscriptions."""
    messages, steps = {}, defaultdict(list)
    result = []
    for copy in plan["copies"]:
        scope = copy["instance"]
        group = plan["groups"][copy["template"]]
        for turn in group["turns"]:
            if turn.get("trigger_step_id"):
                steps[scope, turn["trigger_step_id"]].append(turn["turn_id"])
            elif turn.get("trigger_message_id"):
                key = scope, turn["trigger_message_id"]
                if key in messages:
                    raise ValueError(f"duplicate message subscription {key}")
                messages[key] = turn["turn_id"]
            else:
                result.append([copy["offset_ms"] + turn["at_ms"], scope, turn["turn_id"],
                               turn["agent_id"], None, None, None])
    for copy in plan["copies"]:
        scope = copy["instance"]
        offset = copy["offset_ms"]
        group = plan["groups"][copy["template"]]
        for msg in group["messages"]:
            turn = messages.get((scope, msg["message_id"]))
            if turn:
                result.append([offset + msg["at_ms"], scope, turn, msg["receiver_agent_id"],
                               msg["message_id"], None, msg.get("sender_turn_id")])
        by_event = defaultdict(dict)
        for step in group["steps"]:
            by_event[step["event_id"]][step["step_id"]] = step
        for event in group["events"]:
            event_steps = by_event[event["event_id"]]
            # Only the recorded branches run. As on the guest, a join waits for all recorded inputs.
            graph = TopologicalSorter()
            for key in event_steps:
                graph.add(key)
            for edge in group["route_plan"][event["event_id"]]:
                graph.add(edge["to_step_id"], edge["from_step_id"])
            for step_id in graph.static_order():
                step = event_steps[step_id]
                for turn in steps[scope, step_id]:
                    result.append([offset + event["at_ms"], scope, turn, step["node"],
                                   step.get("woken_message_id"), step_id, event.get("cause_turn_id")])
    return sorted(result, key=lambda row: row[0])


def run(cli, plan, directory, timeout):
    here = Path(__file__).resolve().parent
    counted = cli == "dsh" or os.environ.get("E3_CLI_CGROUP") == "1"
    model = TraceModel(plan, cli_sessions=True)
    turns = set(model.turns)
    arrivals = releases(plan)
    keys = [(scope, turn) for _, scope, turn, *_ in arrivals]
    if len(keys) != len(turns) or set(keys) != turns:
        raise ValueError("arrival records do not deliver exactly one input for each planned turn")
    with tempfile.TemporaryDirectory(prefix="q1-linux-trace-") as tmp, serving(Recorder(directory/"model", model, count_http=counted)) as proxy:
        tmp = Path(tmp)
        sockets, work = tmp/"sockets", tmp/"work"
        sockets.mkdir()
        work.mkdir()
        endpoint = f"http://127.0.0.1:{proxy.port}/v1"
        if cli == "dsh":
            from campaigns.t0387.adapter import command as dsh_command
            mounts, argv, env = dsh_command(endpoint)
        else:
            mounts, argv, env = command(cli, model.model, endpoint)
        if cli in ("claude", "dsh"):
            timeout_ms = max(map(native_tool_timeout_ms, model.effects.values()), default=120000)
            cap_ms = str(max(600000, timeout_ms))
            if cli == "dsh":
                env["Q1_DSH_BASH_MAX_MS"] = cap_ms
            else:
                env.update(BASH_DEFAULT_TIMEOUT_MS=str(timeout_ms), BASH_MAX_TIMEOUT_MS=cap_ms,
                           CLAUDE_CODE_DISABLE_BACKGROUND_TASKS="1")
        # Keep each identity's native CLI session and cwd across its serial turns.
        argv = [arg for arg in argv if arg not in ("--ephemeral", "--no-session-persistence")]
        config = tmp/"plan.json"
        boundaries = []
        for key in keys:
            slots = model_slots(model.turns[key], native=True)
            boundaries.append([p.get("at_ms") for p in slots[1:]] + [None])
        write(config, dict(cli=cli, argv=argv, arrivals=arrivals, boundaries=boundaries,
                           effects=[model.effects[key] for key in keys]))
        args = namespace(work, sockets, directory, mounts, trace_lanes=True)
        entry = here/"trace-entry"
        if not entry.is_file():
            entry = build_entry(tmp/"trace-entry")
        args.extend(["--ro-bind", str(config), "/driver/plan.json",
                     "--ro-bind", str(entry), "/driver/trace-entry",
                     "--ro-bind", str(here/"trace_cli_worker.py"), "/driver/trace.py",
                     "--ro-bind", str(here/"trace_cli_effect.py"), "/opt/q1/q1_effect.py"])
        for k, v in env.items():
            args.extend(["--setenv", k, v])
        measurement = nullcontext()
        account = ["/driver/account.py", "/measure/usage.json"]
        if counted:
            from campaigns.t0387.accounting import meter
            measurement = meter(sockets, directory)
            args.extend(["--ro-bind", str(here.parent/"campaigns/t0385/coverage.py"), "/driver/coverage.py"])
            account = ["/driver/coverage.py", "--account"]
        args.extend(["python3", "-B", "/driver/relay.py", "--trace-lanes", str(proxy.port),
                     "python3", "-B", *account,
                     "python3", "-B", "/driver/trace.py"])
        with measurement, outside(sockets, [proxy.port]), (directory/"linux.log").open("w") as log:
            proc = subprocess.Popen(args, stdout=log, stderr=log, start_new_session=True)
            try:
                code = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
                raise
            if code:
                raise RuntimeError(f"{cli} trace worker exited {code}: {(directory/'linux.log').read_text()[-600:]}")
    result = json.loads((directory/"linux-summary.json").read_bytes())
    rows = [json.loads(line) for line in (directory/"wakes.jsonl").read_text().splitlines()]
    for index in range(len(rows)):
        reply = final_text(cli, (directory/f"turn-{index}"/"stdout").read_text()).strip()
        if reply != "OK":
            raise ValueError(f"{cli} turn {index}: expected 'OK', received {reply[:160]!r}")
    finishes = {}
    for line in (directory/"finished.jsonl").read_text().splitlines():
        entry = json.loads(line)
        key = entry["instance"], entry["turn_id"]
        if key in finishes:
            raise ValueError(f"{cli}: duplicate completion {key}")
        finishes[key] = entry
    for row in rows:
        key = row["instance"], row["turn_id"]
        end = finishes.pop(key, None)
        if not end or end["delivered"] != row["published_ns"] or end["finished"] < row["step_ns"]:
            raise ValueError(f"{cli}: inconsistent completion for {key}")
        row["turn_elapsed_ns"] = end["finished"] - end["delivered"]
    if finishes or result["completed_turns"] != len(rows):
        raise ValueError(f"{cli}: wake and completion counts differ")
    wake = check_wakes(plan, rows)
    calls = model_score(plan, proxy.calls)
    write(directory/"wake-check.json", wake)
    write(directory/"model-check.json", calls)
    failed = any(wake[k] for k in ("missed", "wrong", "unexpected", "duplicate")) or any(
        calls[k] for k in ("missing", "duplicate", "wrong"))
    return dict(status="FAIL" if failed else "PASS",
                reason="see wake-check.json and model-check.json" if failed else "",
                model=calls, cli=cli, **result), rows
