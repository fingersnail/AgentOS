"""Launch an accounted QEMU replay and join actual model observations to the input."""
import json
import os
from collections import defaultdict
from pathlib import Path
import subprocess
import tempfile
import time

from .proxy import Recorder, serving
from .trace_model import CLI_INPUT_CAP, PLACEHOLDER_TOKENS, TraceModel
from .workloads import qemu_account


def publication_call(call):
    if call.get("usage_source")=="placeholder":
        return dict(call,input_tokens=None,output_tokens=None)
    if call.get("usage_source") == "cli_input_capped":
        return dict(call, **call["publication_usage"])
    return call


def usage_matches(call,expected):
    pair = call.get("input_tokens"),call.get("output_tokens")
    if call.get("usage_source") == "cli_input_capped":
        route = call.get("cli_usage_route")
        cap = CLI_INPUT_CAP.get(route)
        if cap is None or call.get("route", route) != route or None in expected or expected[0] <= cap:
            return False
        published = dict(zip(("input_tokens", "output_tokens"), expected))
        wire = dict(published, input_tokens=cap)
        # Recorder rows contain the decoded wire counts. The provider's
        # in-process observations retain the original D31 counts.
        return (call.get("cli_input_token_cap") == cap and call.get("publication_usage") == published
                and call.get("wire_usage") == wire and pair == ((cap, expected[1]) if "status" in call else expected))
    if call.get("usage_source")=="placeholder":
        wire = call["wire_usage"]
        source = call["publication_usage"]
        return (None in expected and (source["input_tokens"],source["output_tokens"])==expected
                and (wire["input_tokens"],wire["output_tokens"])==(PLACEHOLDER_TOKENS,)*2
                and ("status" not in call or pair==(PLACEHOLDER_TOKENS,)*2))
    return pair==expected


def token_totals(expected, verified):
    missing = sum(None in v for v in expected.values())
    return dict(verified_usage=len(verified),missing_usage=missing,recorded_usage_expected=len(expected)-missing,
                missing_usage_fraction=missing/len(expected) if expected else None,
                verified_input_tokens=sum(expected[k][0] for k in verified) if verified else None,
                verified_output_tokens=sum(expected[k][1] for k in verified) if verified else None)


def model_score(trace, calls, summary=None):
    expected = {(c["instance"],t["turn_id"],p["segment_id"]):(p.get("input_tokens"),p.get("output_tokens"))
                for c in trace["copies"] for t in trace["groups"][c["template"]]["turns"]
                for p in t["phases"] if p["kind"]=="model"}
    if summary is not None:
        planned_turns = sum(len(trace["groups"][c["template"]]["turns"]) for c in trace["copies"])
        return guest_model_score(expected, calls, summary, planned_turns)
    def wire_key(row):
        return (row.get("lane"), row.get("session"), row.get("route"), row.get("request_sha256"))

    def delivery(row):
        return (row.get("instance"), row.get("turn_id"), row.get("segment_id"),
                row.get("extra"), row.get("sha256"), row.get("trace_request_sha256"))

    delivered = {wire_key(row): delivery(row) for row in calls
                 if row.get("status") == "complete" and row.get("trace_retry") is False
                 and row.get("trace_request_sha256") and row["trace_request_sha256"] == row.get("request_sha256")}
    seen, matching, repeated = set(),set(),set()
    wrong,duplicates,controls,retries = 0,0,0,0
    for r in calls:
        original = delivered.get(wire_key(r))
        if original and (r.get("status") == "error" or
                         (r.get("trace_retry") and r.get("status") == "complete" and delivery(r) == original)):
            retries += 1
            continue
        if r.get("trace_retry"):
            wrong += 1
            continue
        if "extra" not in r or r.get("status","complete")!="complete":
            wrong += 1
            continue
        if r["extra"]:
            controls += 1
            continue
        key = r["instance"],r["turn_id"],r["segment_id"]
        if key in seen:
            duplicates += 1
            repeated.add(key)
        if key not in expected or not usage_matches(r,expected[key]):
            wrong += 1
        elif None not in expected[key]:
            matching.add(key)
        seen.add(key)
    return dict(expected=len(expected), missing=len(expected.keys()-seen), duplicate=duplicates,
                wrong=wrong,control_calls=controls,retries=retries,**token_totals(expected,matching-repeated))


def guest_model_score(expected, calls, summary, planned_turns):
    """Align wire ordinals within a turn to the guest's logical request/attempt sequence."""
    phases, wires, exceptions = defaultdict(list), defaultdict(list), defaultdict(list)
    unmatched, excluded, errors, unobserved = [], [], [], []
    for key in expected:
        phases[key[:2]].append(key)
    for i, call in enumerate(calls):
        wires[call.get("instance"),call.get("turn_id")].append((i,call))
    for event in summary.get("exceptional_attempts", []):
        seg = event.get("segment") or {}
        key = tuple(seg.get(name) for name in ("instance","turn_id","segment_id"))
        if key not in expected:
            unmatched.append(event)
        else:
            exceptions[key].append(event)
    wrong,missing,duplicates,verified = len(unmatched),0,0,set()
    complete = summary.get("completed_turns") == planned_turns and summary.get("failed_turns") == 0
    if ("completed_turns" in summary or "failed_turns" in summary) and not complete:
        wrong += 1
        errors.append(dict(planned_turns=planned_turns, completed_turns=summary.get("completed_turns"),
                           failed_turns=summary.get("failed_turns")))
    for turn in phases.keys() | wires.keys():
        logical = []
        shifted = False
        actual = wires[turn]
        # The provider labels requests by arrival order. Only a complete, matching
        # wire plan for this turn rules out a lost or displaced logical segment.
        wire_matches_plan = (any(key in exceptions for key in phases[turn])
            and len(actual) == len(phases[turn])
            and all(call.get("status") == "complete" and call.get("segment_id") == key[2]
                    and usage_matches(call, expected[key])
                    for key, (_, call) in zip(phases[turn], actual)))
        for key in phases[turn]:
            events = sorted(exceptions.get(key, ()),key=lambda e:e["attempt"])
            if events:
                closed_retry = (events[0].get("request") and
                    all(e.get("request") == events[0]["request"] and e["attempt"] == n and e["retry"] == (n > 1)
                        for n, e in enumerate(events, 1)) and
                    all(e["outcome"] == "model.retry" for e in events[:-1]) and
                    events[-1]["outcome"] == "model.completed")
                if not closed_retry:
                    wrong += 1
                # A failed peer does not turn a partial write into a provider
                # call. For incomplete runs require explicit unsent receipts
                # for the entire retry prefix and an exact per-turn wire plan.
                elif (wire_matches_plan and len(events) > 1
                      and (complete or all(e.get("request_sent") is False for e in events[:-1]))):
                    unobserved.extend(events[:-1])
                    logical.append((key, events[-1], True))
                    continue
                shifted = True
                logical.extend((key,e,True) for e in events)
            else:
                logical.append((key,None,shifted))
        missing += max(0,len(logical)-len(actual))
        duplicates += max(0,len(actual)-len(logical))
        for (key,event,ambiguous),(ordinal,call) in zip(logical,actual):
            if ambiguous:
                excluded.append(dict(ordinal=ordinal, instance=turn[0], turn_id=turn[1], planned_segment=key[2],
                    wire_segment=call.get("segment_id"), wire_status=call.get("status"),
                    reason="transport attempt" if event else "provider ordinal shifted after retry",
                    attempt=event))
                if event and event["outcome"]=="model.failed":
                    wrong += 1
                if event and event.get("request_sent") is False:
                    wrong += 1
                    errors.append(dict(ordinal=ordinal, reason="provider observed a request marked unsent"))
                continue
            tokens = call.get("input_tokens"),call.get("output_tokens")
            if call.get("status")!="complete" or call.get("segment_id")!=key[2] or not usage_matches(call,expected[key]):
                wrong += 1
                errors.append(dict(ordinal=ordinal,planned=key,wire_segment=call.get("segment_id"),
                                   planned_tokens=expected[key],observed_tokens=tokens,status=call.get("status")))
            elif None not in expected[key]:
                verified.add(key)
        for ordinal,call in actual[len(logical):]:
            excluded.append(dict(ordinal=ordinal,reason="unmatched wire request",turn=turn,
                                 wire_segment=call.get("segment_id")))
    events = summary.get("exceptional_attempts",[])
    accounted_attempts = len(calls) + len(unobserved)
    # TCP can accept a prefix and then time out. Only the transport's completed
    # write notification increments the guest wire counter. Historical receipts
    # without that notification keep their original full-send requirement.
    incomplete_writes = sum(e.get("request_sent") is False for e in unobserved)
    wire_requests = accounted_attempts - incomplete_writes
    for field,observed in (("model_attempts",accounted_attempts),("wire_model_requests",wire_requests),
                           ("retries",sum(bool(e["retry"]) for e in events))):
        if summary.get(field)!=observed:
            wrong += 1
            errors.append(dict(counter=field, guest=summary.get(field), observed=observed))
    return dict(expected=len(expected), planned_turns=planned_turns, missing=missing, duplicate=duplicates, wrong=wrong,
                **token_totals(expected,verified),
                wire_calls=len(calls), guest_attempts=summary.get("model_attempts"),
                accounted_wire_requests=wire_requests, unobserved_incomplete_writes=incomplete_writes,
                retries=summary.get("retries"), unobserved_retries=len(unobserved),
                unobserved_retry_attempts=unobserved, exceptional_attempts=events,
                excluded=excluded, unassigned_attempts=unmatched, differences=errors)


def guest_trace(path, directory, timeout, switches=None, kernel=None):
    trace = json.loads(path.read_bytes())
    from q1.model_limit import trace_limit
    switches = dict(switches or {})
    if "MODEL_IN_FLIGHT" not in switches:
        switches["MODEL_IN_FLIGHT"] = trace_limit(trace)
    switches.setdefault("TRACE_REPLAY_TIMEOUT_MS", str(max(1, int(timeout * 1000))))
    model = TraceModel(trace)
    directory.mkdir(parents=True,exist_ok=True)
    started = time.monotonic_ns()
    with serving(Recorder(directory/"model",model)) as recorder, tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        env,_ = qemu_account(root,directory)
        spec = root/"spec.json"
        options = dict(trace=str(path.resolve()),out=str(directory.resolve()),timeout_s=timeout,
            config=str(recorder.guest_config(root,switches)),env=env,kernel=str(kernel.resolve()) if kernel else None,
            agents=trace["actual_agents"])
        if runner := os.environ.get("AGENT_OS_TEST_QEMU_RUNNER"):
            options["runner"] = runner
        spec.write_text(json.dumps(options))
        proc = subprocess.run(["node",str(Path(__file__).with_name("trace-guest.mjs")),str(spec)],
                              capture_output=True,text=True,timeout=timeout+20)
    elapsed = time.monotonic_ns()-started
    summary_path = directory/"guest-summary.json"
    summary = json.loads(summary_path.read_bytes()) if summary_path.exists() else None
    score = model_score(trace,recorder.calls,summary)
    (directory/"model-check.json").write_text(json.dumps(score))
    (directory/"model-observations.json").write_text(json.dumps(model.observed))
    status = "PENDING" if proc.returncode==77 else "FAIL" if proc.returncode or any(score[k] for k in ("missing","duplicate","wrong")) else "PASS"
    reason = proc.stderr.strip()[-1800:] or ("recorded model attempts differ from plan; see model-check.json" if status=="FAIL" else "")
    if proc.returncode == 124 or (proc.returncode and any(token in reason.lower() for token in
                                      ("timed out", "timeoutexpired", "timeout after", "deadline exceeded"))):
        status = "TIMEOUT"
    return dict(status=status,reason=reason,elapsed_ns=elapsed,model=score,
                actual_agents=trace["actual_agents"], model_in_flight=switches["MODEL_IN_FLIGHT"])
