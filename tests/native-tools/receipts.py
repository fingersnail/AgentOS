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


def audit(row, plan, calls, native, wanted):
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
    for pos, (name, i, j, page, tool) in enumerate(planned):
        start, end = events[2*pos:2*pos+2]
        require(start["kind"] == "tool-call" and end["kind"] == "tool"
                and start["tool"] == end["tool"] == tool and start.get("tool_id") == end.get("tool_id"),
                "serial order or route mismatch")
        require(end["success"] is True and not end.get("error_class")
                and end.get("state") not in ("failed", "timed_out"), "failed tool completion")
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


def dispatch(row, plan, jobs):
    """An outer job may include many child commands. Never expand it from the static AST."""
    calls = [(i, j, args) for i, group in enumerate(plan["guest"]) for j, (tool, args) in enumerate(group)
             if tool == "native_run" and f"{i}/{j}" not in plan.get("pre_spawn_rejections", {})]
    detail = row["mechanisms"]["tool_audit"].get("native_dispatch")
    if not calls:
        require(detail is None or detail == {"complete": True, "jobs": []}, "unscheduled dispatch")
        return dict(state="no-command", events=0)
    if detail is None:
        return dict(state="unverified", events=0)
    retry_free(detail)
    require(detail["complete"] is True and len(detail["jobs"]) == len(calls), "incomplete dispatch evidence")
    count = 0
    for (i, j, args), trace in zip(calls, detail["jobs"], strict=True):
        retry_free(trace)
        require(trace["coordinate"] == [i, j] and trace["activity"] == jobs[i, j]
                and trace["command_sha256"] == sha256(args[0].encode()).hexdigest(),
                "wrong dispatch activity, command or coordinate")
        stack = []
        opened = set()
        for e in trace["events"]:
            retry_free(e)
            require(e["kind"] in ("enter", "return") and type(e["id"]) is int,
                    "missing native execution stage")
            if e["kind"] == "enter":
                require((stack or not opened) and e["id"] not in opened
                        and e["parent"] == (stack[-1]["id"] if stack else None),
                        "orphan or repeated dispatch")
                require(e["route"] in ("core", "data", "language", "build", "program", "workspace")
                        and e["tool"] and not e["tool"].startswith(("linux.", "shell_", "host."))
                        and "attempt" in e and e["implemented"] is True
                        and e["interface"] in ("bytes", "program", "workspace"),
                        "old interface, fallback or missing tool")
                stack.append(e)
                opened.add(e["id"])
                count += 1
            else:
                require(stack and stack[-1]["id"] == e["id"] and type(e["status"]) is int
                        and 0 <= e["status"] <= 255 and e["status"] not in (126, 127),
                        "unmatched or unsupported child result")
                start = stack.pop()
                require(all(e[k] == start[k] for k in ("tool", "interface", "route") if k in e)
                        and e.get("implemented", True) is True, "dispatch changed before return")
        require(not stack and opened, "missing dispatch or child completion")
    return dict(state="observed", events=count)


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
    expected = step["expected"]
    if step["action"] == "interrupt":
        require(job["state"] == "cancelled" if native else job["interrupted"] is True, "Ctrl-C lost")
    elif expected == "running":
        require(job["state"] == "running" or (step["readonly_tail"] and
                job["state"] in ("completed", "exited")), "terminal ended early")
    else:
        require(job["state"] == ("completed" if native else "exited"), "terminal not complete")
    if expected not in (None, "running"):
        require(job["exit_code"] == int(expected), "incorrect terminal exit")
    return job["exit_code"], data


def pages(root, rows, plan, native, records):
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
        observations_by_lane[lane] = audit(row, plan, calls, native, wanted)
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
            if tool in ("shell_run", "native_run", "shell_output", "file_write"):
                job = json.loads(body, object_pairs_hook=unique)
                retry_free(job)
                if job.get("exit_code") in (126, 127):
                    raise CommandUnavailable("command unavailable or not executable")
                require(all(completion[k] == job[k] for k in ("state", "exit_code", "truncated")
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
            expected = plan.get("shell_exit_codes", {}).get(key, plan.get("shell_previews", {}).get(key, {}).get("exit_code", 0))
            require(job["state"] == "completed" and type(code) is int and code == expected,
                    "unexpected exit or incomplete job")
        if key in plan.get("pre_spawn_rejections", {}):
            require(data.startswith(b"Q594 ") and json.loads(data[5:]) ==
                    dict(state="rejected_before_spawn", ordinal=i,
                         rejection_sha256=plan["pre_spawn_rejections"][key]), "missing denial receipt")
        if key in plan.get("image_observations", {}):
            image = json.loads(data)
            require(all(image[k] == v for k, v in plan["image_observations"][key].items())
                    and image["width"] > 0 and image["height"] > 0, "image observation changed")
        replies[coord] = code, len(data), sha256(data).hexdigest()
    inner = [dispatch(row, plan, jobs[lane]) for lane, row in enumerate(rows)] if native else []
    return replies, samples, observations_by_lane, inner, sum(len(calls) for calls in trace.values())
