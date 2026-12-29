"""Reassemble guest observations. Never infer command execution from delivery alone."""
import base64
from collections import defaultdict
from hashlib import sha256
import json
from pathlib import Path
import re
import sys
import zlib

from cases import require, unique

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


FLOW = {"work.compute", "work.run_file"}
WORKSPACE = {"work.declare_delivery", "file_write"}
NATIVE = FLOW | WORKSPACE | {"native_run"}
ORIGINAL = FLOW | WORKSPACE | {"shell_run"}


def fallback_marker(data):
    return any(data.get(k) for k in ("host_compute", "host_fallback", "fallback"))


def fallback_tool(name):
    # shell_output is a transport for either job type. pages() binds it to its job.
    return isinstance(name, str) and name.startswith(("linux.", "shell_run", "shell_cancel", "host."))


class CommandUnavailable(ValueError):
    """The guest could not execute a command. Separate from a checker rejection."""


def require_group(settings):
    from joint.cpu_groups import E1_CPU_GROUPS, TERMINAL_GROUPS
    group = settings["group"]
    require(group in E1_CPU_GROUPS[settings["width"]] and settings["cpus"] == TERMINAL_GROUPS[group],
            "wrong CPU group or topology")


def retry_free(data):
    """Check the same execution markers at each independent evidence boundary."""
    attempt = data.get("attempt", 1)
    require(type(attempt) is int and attempt == 1 and not fallback_marker(data) and not any(data.get(k) for k in (
        "retry", "retries", "retry_count", "reassignments", "observer_error", "observer_reconnects",
        "observer_disconnects", "timing_unavailable", "diagnostic_early_stop", "fixed_divergence_files",
        "simulated", "tool_effects")),
        "retry, simulation, fallback or incomplete observation")


def registered_exit(plan, key):
    preview = plan.get("shell_previews", {}).get(key, {})
    code = plan.get("shell_exit_codes", {}).get(key, preview.get("exit_code", 0))
    require(type(code) is int and 0 <= code <= 255, "invalid registered exit code")
    return code


def check_completion(end, plan, key):
    _completion(end, plan, key, None)


def _completion(end, plan, key, expected_exit):
    """Tool transport success and the observed process exit are independent."""
    state, code, error = end.get("state"), end.get("exit_code"), end.get("error_class")
    require(end["success"] is True, "failed tool completion")
    if end["tool"] not in ("native_run", "shell_run", "shell_output"):
        require(error is None and state not in ("failed", "timed_out"), "failed tool completion")
        return
    if code in (126, 127) and code != expected_exit:
        raise CommandUnavailable("command unavailable or not executable")
    step = plan.get("recorded_sessions", {}).get(key)
    if state == "running":
        require("exit_code" in end and code is None and error is None, "invalid running observation")
    elif state == "cancelled":
        require(step and step["action"] == "interrupt" and end["tool"] == "native_run"
                and error == "cancelled" and type(code) is int, "unexpected cancellation")
    else:
        require(state == "completed" and type(code) is int and 0 <= code <= 255
                and error == ("process_exit" if code else None), "invalid serial process outcome")
        # Session observations have their own state machine in session_page().
        if not step:
            require(code == registered_exit(plan, key), f"unexpected foreground exit at {key}")


def argument_shape(args):
    return [["text", len(value.encode())] if isinstance(value, str) else ["u64"] for value in args]


def audit(row, plan, calls, native, wanted):
    return _audit(row, plan, calls, native, wanted, None)


def _audit(row, plan, calls, native, wanted, expected, *, with_pages=False):
    """Bind serial pairs and gateway IDs together in the registered order."""
    log = row["mechanisms"]["tool_audit"]
    retry_free(log)
    require(log["serial_complete"] is True and len(log["inputs"]) == 1, "incomplete or retried worker")
    events = []
    for event in log["inputs"][0]:
        retry_free(event)
        if event["kind"] != "request":
            events.append(event)
    controls = defaultdict(list)
    for call in calls:
        if control := call.get("shell_control"):
            controls[control["round"]].append(control)
    allowed = NATIVE if native else ORIGINAL
    planned = []
    names = []
    for i, group in enumerate(plan["guest"]):
        for j, (tool, _) in enumerate(group):
            require(tool in allowed, "unexpected execution route")
            planned.append((f"file_{row['message'][8:]}_{i}_{j}", i, j, 0, tool))
            names.append(tool)
        for c in controls.pop(i, []):
            planned.append((c["id"], i, c["index"], c["number"]+1, "shell_output"))
    require(not controls and planned and len(events) == 2*len(planned), "serial retry or missing completion")
    # The original guest only serializes transport acknowledgements. Only the
    # page reader also has the independently hashed process result for each ID.
    compact = with_pages and not native and expected is None and any(
        e["kind"] == "tool" and e["tool"] in ("shell_run", "shell_output") and "state" not in e
        for e in events)
    labels = {}
    if expected is not None:
        sequence = []
        for sample in calls:
            sequence.append("request")
            count = 1 if sample.get("shell_control") else len(plan["guest"][sample["logical_round"]])
            sequence.extend(["tool-call", "tool"] * count)
        require([e["kind"] for e in log["inputs"][0]] == sequence, "serial request order")
    for pos, (name, i, j, page, tool) in enumerate(planned):
        start, end = events[2*pos:2*pos+2]
        require(start["kind"] == "tool-call" and end["kind"] == "tool"
                and start["tool"] == end["tool"] == tool and start.get("tool_id") == end.get("tool_id"),
                "serial order or route mismatch")
        key = f"{i}/{j}"
        outer = None
        if compact:
            require(set(start) == {"kind", "tool", "tool_id"}
                    and set(end) == {"kind", "tool", "tool_id", "success"}
                    and end["success"] is True, "partial or failed transport receipt")
        if compact or expected is not None:
            require(type(start["tool_id"]) is int and type(end["tool_id"]) is int
                    and start["tool_id"] == labels.setdefault(tool, len(labels)+1), "wrong serial tool ID")
        if expected is not None:
            if not page:
                require(start["arguments"] == argument_shape(plan["guest"][i][j][1]),
                        "serial arguments differ")
            if tool in ("native_run", "shell_output"):
                require(type(end["truncated"]) is bool, "missing serial page state")
                outer = expected[key]["events"][-1]["status"]
        if not compact:
            _completion(end, plan, key, outer)
        require(name not in wanted, "reused gateway call ID")
        wanted[name] = row["id"], i, j, page, end
    return names


def payload(job):
    raw = bytes(job["bytes"]) if "bytes" in job else job["text"].encode()
    require(raw.decode("utf8", "replace") == job["text"] and job["stream"] == "stdout+stderr"
            and all(type(job[k]) is int and job[k] >= 0 for k in ("offset", "next_offset", "total_bytes", "version"))
            and job["offset"] + len(raw) == job["next_offset"] <= job["total_bytes"]
            and job["truncated"] is (job["next_offset"] < job["total_bytes"]), "invalid or altered page")
    return raw


def identity(job, native):
    prefix, out = ("native-job_", "native-output_") if native else ("activity_", "environment-region_")
    require(re.fullmatch(prefix+"[0-9a-f]{32}", job["activity"]) and
            re.fullmatch(out+"[0-9a-f]{32}", job["output"]), "foreign job or host result")
    if native:
        require(job["activity"][len(prefix):] == job["output"][len(out):], "native output identity")


def call_tree(events, *, child=False):
    return _tree(events, child=child, expected=None)


def _tree(events, *, child=False, expected):
    """Validate one stack. Event IDs are local to this worker."""
    stack, opened = [], set()
    waited = False
    if expected is not None:
        # A bound tree includes every enter AND return, even when an outer
        # shell propagated an unavailable status. Keep JSON booleans distinct.
        require(not child and json.dumps(events, sort_keys=True) == json.dumps(expected, sort_keys=True),
                "dispatch differs from prebound tree")
    for e in events:
        retry_free(e)
        ident = e.get("id")
        require(e.get("kind") in ("enter", "return") and type(ident) is int and ident >= 0,
                "missing native execution stage")
        if e["kind"] == "enter":
            require((stack or not opened) and ident not in opened
                    and (e["parent"] is None if not stack else
                         type(e["parent"]) is int and e["parent"] == stack[-1]["id"]),
                    "orphan or repeated dispatch")
            require(e["route"] in ("core", "data", "language", "build", "program", "workspace")
                    and e["tool"] and not e["tool"].startswith(("linux.", "shell_", "host."))
                    and "attempt" in e and (e["implemented"] is True or expected is not None)
                    and e["interface"] in ("bytes", "program", "workspace"),
                    "old interface, fallback or missing tool")
            if child and not stack:
                require(e["tool"] == "child" and e["route"] == "workspace", "invalid child root")
            stack.append(e)
            opened.add(ident)
        else:
            status = e.get("status")
            require(stack and stack[-1]["id"] == ident and type(status) is int and 0 <= status <= 255,
                    "unmatched dispatch return")
            if status in (126, 127) and expected is None:
                raise CommandUnavailable("unsupported command in dispatch")
            start = stack.pop()
            require(all(e[k] == start[k] for k in ("tool", "interface", "route") if k in e)
                    and e.get("implemented", True) is True, "dispatch changed before return")
            if stack and start["tool"] == "wait" and start["route"] == "core":
                waited = True
    require(not stack and len(opened) >= (2 if child else 1), "missing dispatch or child completion")
    return len(opened), events[-1]["status"], waited


def child_calls(parent, group, coord, waited):
    retry_free(group)
    root = parent["events"][0]
    require("control_number" not in parent and root["tool"] == "bash" and root["route"] == "core",
            f"wrong child parent at {coord}")
    pids = group.get("pids")
    require(isinstance(pids, list) and pids and all(type(pid) is int and pid > 0 for pid in pids),
            f"invalid child PID list at {coord}")
    require(parent.get("child_pids", pids) == pids, f"child PID mismatch at {coord}")
    declared = set(pids)
    require(len(declared) == len(pids), f"duplicate child PID at {coord}")
    seen = set()
    count = 0
    for child in group["children"]:
        retry_free(child)
        pid = child.get("pid")
        require(type(pid) is int and pid in declared and child.get("activity", group["activity"]) == group["activity"],
                f"unbound child at {coord} PID {pid}")
        require(pid not in seen, f"duplicate child at {coord} PID {pid}")
        seen.add(pid)
        require(child.get("detached", False) is False, f"detached child at {coord} PID {pid}")
        require(child.get("complete") is True, f"unfinished child at {coord} PID {pid}")
        count += call_tree(child["events"], child=True)[0]
    if seen != declared:
        raise ValueError(f"missing child receipt at {coord} PID {min(declared - seen)}")
    require(group.get("complete") is True, f"incomplete child group at {coord}")
    require(waited, f"no completed wait at {coord}")
    return count


def raw_workers(records):
    """Diagnose saved native-dispatch records before guest.mjs folds duplicates.

    A diagnostic has no registered source or delivery binding. Never promote
    these counts to execution coverage or substitute them for missing groups.
    """
    parents, workers = {}, defaultdict(list)
    for record in records:
        ticket = record["activity"]
        require(record["kind"] == "native-dispatch" and ticket, "invalid worker record")
        if "child_pid" in record:
            require("control_number" not in record, "control attributed to child")
            workers[ticket].append(dict(record, pid=record["child_pid"]))
        elif "control_number" not in record:
            retry_free(record)
            require(ticket not in parents, "duplicate parent ticket")
            parents[ticket] = record
    require(workers.keys() <= parents.keys(), "unbound child ticket")
    results = {}
    for ticket, parent in parents.items():
        if "child_pids" not in parent:
            require(ticket not in workers, "unbound child ticket")
            continue
        count, status, waited = call_tree(parent["events"])
        group = dict(activity=ticket, complete=parent["complete"], pids=parent["child_pids"],
                     children=workers[ticket])
        count += child_calls(parent, group, ticket, waited)
        results[ticket] = dict(events=count, pids=group["pids"], exit_code=status)
    require(results, "no child tickets in diagnostic")
    return results


def coordinate(record):
    pair = record.get("coordinate")
    require(isinstance(pair, list) and len(pair) == 2 and all(type(n) is int and n >= 0 for n in pair),
            "invalid dispatch coordinate")
    return tuple(pair)


def dispatch(row, plan, jobs):
    return _dispatch(row, plan, jobs, None)


def _dispatch(row, plan, jobs, expected):
    """Bind ordered foreground tickets and independent (ticket, PID) stacks."""
    calls = [(i, j, args) for i, group in enumerate(plan["guest"]) for j, (tool, args) in enumerate(group)
             if tool == "native_run" and f"{i}/{j}" not in plan.get("pre_spawn_rejections", {})]
    audit_log = row["mechanisms"]["tool_audit"]
    detail = audit_log.get("native_dispatch")
    groups = audit_log.get("native_children", [])
    require(isinstance(groups, list), "invalid child groups")
    if expected is not None:
        require(detail and not groups and set(expected) == {f"{i}/{j}" for i,j,_ in calls},
                "missing or unscheduled worker tree")
    if not calls:
        require(not groups and (detail is None or detail == {"complete": True, "jobs": []}),
                "unscheduled dispatch")
        return dict(state="no-command", events=0)
    if detail is None:
        require(not groups, "missing parent dispatch")
        return dict(state="unverified", events=0)
    retry_free(detail)
    # guest.mjs deliberately clears the linear flag for concurrent workers.
    # Only complete per-parent groups can account for that case.
    require(audit_log.get("serial_complete", not groups) is True and detail.get("complete") is (not groups),
            "incomplete dispatch evidence")
    require(len(detail["jobs"]) == len(calls), "duplicate or extra parent dispatch"
            if len(detail["jobs"]) > len(calls) else "missing parent dispatch")
    by_parent = {}
    for group in groups:
        coord = coordinate(group)
        require(coord not in by_parent, f"duplicate child group at {coord}")
        require(coord in jobs and group.get("activity") == jobs[coord], f"wrong child parent at {coord}")
        by_parent[coord] = group
    count = 0
    tickets = {}
    for (i, j, args), trace in zip(calls, detail["jobs"], strict=True):
        retry_free(trace)
        coord = i, j
        ticket = trace["activity"]
        require(coordinate(trace) == coord and ticket and ticket == jobs.get(coord)
                and trace["command_sha256"] == sha256(args[0].encode()).hexdigest(),
                "wrong dispatch activity, command or coordinate")
        require(trace.get("complete", True) is True and trace.get("detached", False) is False,
                f"incomplete parent dispatch at {coord}")
        key = f"{i}/{j}"
        step = plan.get("recorded_sessions", {}).get(key)
        control = step and step["action"] != "open"
        events = trace["events"]
        tree = None if expected is None else expected[key]["events"]
        entered, status, waited = _tree(events, expected=tree)
        count += entered
        if control:
            # A successful control returns zero even when the worker exited nonzero.
            require(ticket in tickets, "unbound terminal control")
            session, number, root_exit = tickets[ticket]
            op, _, label = args[2].partition(":")
            require(session == step["session"] and label == str(session)
                    and type(trace.get("control_number")) is int and trace["control_number"] == number + 1
                    and type(trace.get("control_pending")) is bool and entered == 1 and status == 0
                    and events[0]["tool"] == "terminal." + op and events[0]["route"] == "workspace",
                    f"wrong control dispatch at {coord}")
            state, code = trace["process_state"], trace["process_exit"]
            check_session_outcome(step, state, code)
            require(code is None or code == root_exit, f"wrong terminal process exit at {coord}")
            tickets[ticket] = session, number + 1, root_exit
        else:
            require("control_number" not in trace and ticket not in tickets, "duplicate or invalid parent ticket")
            tickets[ticket] = step["session"] if step else None, 0, status
            if not step:
                require(status == registered_exit(plan, key), f"wrong root exit at {key}")
        group = by_parent.pop(coord, None)
        if group is not None:
            count += child_calls(trace, group, coord, waited)
        else:
            require("child_pids" not in trace and not (groups and waited), f"missing child group at {coord}")
    require(not by_parent, "orphan child parent")
    if expected is not None:
        return dict(state="matched-tree", entries=count)
    return dict(state="observed", events=count)


def check_session_outcome(step, state, code, *, native=True, interrupted=False):
    expected = step["expected"]
    ended = "completed" if native else "exited"
    if step["action"] == "interrupt":
        require(state == "cancelled" if native else interrupted is True, "Ctrl-C lost")
    elif expected == "running":
        require(state == "running" or (step["readonly_tail"] and state == ended), "terminal ended early")
    else:
        require(state == ended, "terminal not complete")
    require(code is None if state == "running" else type(code) is int, "invalid session exit")
    if expected not in (None, "running"):
        require(code == int(expected), "incorrect terminal exit")


def session_page(step, job, data, previous, native):
    """The comparator wraps a process observation. The native job is the process."""
    if not native:
        require(job["state"] == "completed" and job["exit_code"] == 0 and data.startswith(b"Q593 "),
                "missing comparison process receipt")
        receipt = json.loads(data[5:], object_pairs_hook=unique)
        require(all(receipt[k] == step[k] for k in ("session", "ordinal", "operation", "wait_ms")),
                "wrong terminal observation")
        data = zlib.decompress(base64.b64decode(receipt["output_zlib_base64"], validate=True))
        require(len(data) == receipt["output_bytes"] and sha256(data).hexdigest() == receipt["output_sha256"]
                and receipt["next_offset"] == receipt["offset"]+len(data), "comparison page digest")
        job = receipt
    key = step["session"]
    last = previous.get(key)
    require((step["action"] == "open") == (last is None) and
            job["offset"] == (0 if last is None else last["next_offset"]), "session continuity")
    if native and last:
        require(job["activity"] == last["activity"] and job["version"] >= last["version"],
                "session replaced")
    previous[key] = job
    check_session_outcome(step, job["state"], job["exit_code"], native=native,
                          interrupted=job.get("interrupted"))
    return job["exit_code"], data


def pages(root, rows, plan, native, records):
    return _pages(root, rows, plan, native, records, expected=None)


def _pages(root, rows, plan, native, records, *, expected, differences=None):
    from q1.shell_controls import logical_calls, page_ids, remember_page
    trace = defaultdict(list)
    for event in records(root/"delay.jsonl"):
        trace[event["message"]].append(event)
    require(set(trace) == {r["message"] for r in rows} and len(rows) == len(trace), "lane identities")
    physical, ids = {}, page_ids(trace)
    wanted, replies, samples, observations_by_lane = {}, {}, {}, {}
    for lane, row in enumerate(rows):
        message = row["message"]
        calls = sorted(trace[message], key=lambda e: e["start_ns"])
        observations_by_lane[lane] = _audit(row, plan, calls, native, wanted, expected, with_pages=True)
        samples[lane] = calls
    seen, pieces = {}, defaultdict(dict)
    for item in records(root/"tool-results.jsonl"):
        retry_free(item)
        name = item["call"]
        require(name in wanted, "unregistered result or extra execution")
        remember_page(item, ids, physical)
        lane, i, j, number, completion = wanted[name]
        tool = completion["tool"]
        body = item["result"].encode()
        h = sha256(body).hexdigest()
        require(len(body) == item["result_bytes"] and h == item["result_sha256"], "altered tool return")
        # fixed_gateway.collect numbers requests by start time but visits
        # worker journals in filesystem order. History can therefore expose
        # request 13 before 8. Execution order comes from audit() above.
        request = item["request"]
        require(type(request) is int and request >= 0, "invalid request number")
        if name in seen:
            old, requests = seen[name]
            require(old == h and request not in requests, "conflicting or repeated result within request")
            requests.add(request)
        else:
            seen[name] = h, {request}
            require(not body.startswith(b"tool error:"), "worker rejected tool")
            if expected is not None and tool == "work.declare_delivery":
                require(json.loads(body, object_pairs_hook=unique) == [], "unexpected delivery acknowledgement")
            if tool in ("shell_run", "native_run", "shell_output", "file_write"):
                job = json.loads(body, object_pairs_hook=unique)
                retry_free(job)
                if expected is not None:
                    require(job.get("error_class", completion.get("error_class")) == completion.get("error_class")
                            and job.get("success", True) is True, "contradictory gateway outcome")
                if not native and tool in ("shell_run", "shell_output") and "state" not in completion:
                    # An absent error_class in the old wire format is not a
                    # claim of exit 0. Require the actual state and typed code.
                    code = job["exit_code"]
                    require(job.get("success", True) is True and type(job["truncated"]) is bool
                            and ("error_class" not in job or
                                 job["error_class"] == ("process_exit" if code else None)),
                            "failed or contradictory process receipt")
                    if job["state"] == "running":
                        require(code is None, "exit on running job")
                    else:
                        require(job["state"] == "completed" and type(code) is int,
                                "invalid comparison process outcome")
                        if code not in (126, 127):
                            require(code == registered_exit(plan, f"{i}/{j}"), "wrong comparison exit")
                if job.get("exit_code") in (126, 127) and (
                        expected is None or job["exit_code"] != completion.get("exit_code")):
                    raise CommandUnavailable("command unavailable or not executable")
                require(all(type(completion[k]) is type(job[k]) and completion[k] == job[k]
                            for k in ("state", "exit_code", "truncated")
                            if k in completion), "serial and gateway results disagree")
                if tool == "file_write":
                    require(job["state"] == "completed" and job["exit_code"] == 0, "workspace write failed")
                else:
                    pieces[lane, i, j][number] = job
    require(seen.keys() == wanted.keys(), "missing tool stage or reply")
    for lane, row in enumerate(rows):
        logical, _ = logical_calls(samples[lane], row["message"], plan, physical)
        require([e["logical_round"] for e in logical] == list(range(len(plan["rounds"]))),
                "missing, reordered or repeated logical turn")
        samples[lane] = logical
    terminals, activities, jobs = defaultdict(dict), set(), defaultdict(dict)
    for coord, pages_by_number in sorted(pieces.items()):
        lane, i, j = coord
        key = f"{i}/{j}"
        step = plan.get("recorded_sessions", {}).get(key)
        data = bytearray()
        for n in range(len(pages_by_number)):
            job = pages_by_number[n]
            identity(job, native)
            if n == 0:
                first = job
                jobs[lane][i, j] = job["activity"]
                if not (native and step and step["action"] != "open"):
                    require(job["activity"] not in activities, "reused activity")
                    activities.add(job["activity"])
            require(job["activity"] == first["activity"] and job["output"] == first["output"],
                    "changed activity between pages")
            if not (native and step):
                require(job["offset"] == len(data), "noncontiguous response")
            data.extend(payload(job))
        require(not job["truncated"], "missing terminal page")
        code = job["exit_code"]
        if step:
            code, data = session_page(step, job, bytes(data), terminals[lane], native)
        else:
            require(job["state"] == "completed", "incomplete foreground job")
        if key in plan.get("pre_spawn_rejections", {}):
            require(data.startswith(b"Q594 ") and json.loads(data[5:]) ==
                    dict(state="rejected_before_spawn", ordinal=i,
                         rejection_sha256=plan["pre_spawn_rejections"][key]), "missing denial receipt")
        if key in plan.get("image_observations", {}):
            image = json.loads(data)
            require(all(image[k] == v for k, v in plan["image_observations"][key].items())
                    and image["width"] > 0 and image["height"] > 0, "image observation changed")
        replies[coord] = code, len(data), sha256(data).hexdigest()
        if differences is not None and replies[coord][2] != expected[key]["output_sha256"]:
            differences[f"{lane}:{key}"] = first["activity"], bytes(data)
    inner = [_dispatch(row, plan, jobs[lane], expected) for lane, row in enumerate(rows)] if native else []
    return replies, samples, observations_by_lane, inner, sum(len(calls) for calls in trace.values())
