"""Fail closed on missing, reordered, substituted or truncated evidence."""
import base64
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import shlex

from cases import require, unique
from guard import inspect_argv
from receipts import FLOW, NATIVE, fallback_marker, fallback_tool, pages, require_group, retry_free


CATEGORIES = ("stream", "library", "mixed", "fallback", "workspace", "unidentified")


def digest(path):
    h = sha256()
    with path.open("rb") as stream:
        for part in iter(lambda: stream.read(1 << 20), b""):
            h.update(part)
    return h.hexdigest()


def read(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique)


def records(path):
    with path.open() as data:
        for line in data:
            yield json.loads(line, object_pairs_hook=unique)


def category(names):
    names = set(names)
    if any(map(fallback_tool, names)):
        return "fallback"
    if not names or names - NATIVE:
        return "unidentified"
    if "native_run" in names:
        return "mixed" if names & FLOW else "library"
    return "stream" if names & FLOW else "workspace"


def execution_records(data):
    """Inspect partial receipts only for positive evidence of a forbidden route."""
    yield data
    for row in data.get("rows", []):
        yield row
        audit = (row.get("mechanisms") or {}).get("tool_audit") or {}
        yield audit
        for group in audit.get("inputs", []):
            yield from group
        detail = audit.get("native_dispatch") or {}
        yield detail
        for job in detail.get("jobs", []):
            yield job
            yield from job.get("events", [])
        for group in audit.get("native_children", []):
            yield group
            for child in group.get("children", []):
                yield child
                yield from child.get("events", [])


def failure_route(directory):
    """Preserve an observed or attempted fallback even if it prevented a grade."""
    for name in ("capture.json", "trial.json", "native-launch.json", "logical-plans.json"):
        try:
            data = read(directory / name)
            if name == "logical-plans.json":
                if any(fallback_tool(t) for plan in data.values() for calls in plan["guest"] for t, _ in calls):
                    return "fallback"
            elif data.get("toolbox_sha256") or any(
                    fallback_marker(e) or fallback_tool(e.get("tool")) or e.get("route") in ("host", "linux")
                    for e in execution_records(data)):
                return "fallback"
        except (OSError, ValueError, KeyError, AttributeError, TypeError):
            continue
    return "unidentified"


def validate_plan(plan, script, pack, cwd, outputs=None):
    require(plan.get("execution") == "native-tools", "missing native execution marker")
    require(plan["sha256"] == script["script_sha256"] and
            len(script["rounds"]) == len(plan["guest"]) == len(plan["rounds"]), "script identity")
    sessions = []
    results = {entry["call_id"]: entry.get("output") for turn in script["rounds"]
               for entry in turn.get("tool_results", []) if "call_id" in entry}
    require(len(plan["round_sha256"]) == len(plan["guest"]), "logical round count")
    special = set()
    for i, (turn, calls) in enumerate(zip(script["rounds"], plan["guest"])):
        require(turn["ordinal"] == i and turn["logical_sha256"] == plan["round_sha256"][i],
                f"round {i}: logical identity")
        step = pack.get("native_steps", {}).get(str(i), {})
        if outputs is not None:
            declarations = [args for name, args in calls if name == "work.declare_delivery"]
            expected = sum(op["tool"] == "declare_delivery" for op in turn["operations"])
            require(len(declarations) == (expected or int(i == 0)) and
                    all(len(args) == 2 and json.loads(args[1]) == list(outputs) for args in declarations),
                    f"round {i}: changed delivery declaration")
        ops = [op for op in turn["operations"] if op["tool"] not in ("message", "complete", "declare_delivery")]
        actual = [(j, name, args) for j, (name, args) in enumerate(calls) if name != "work.declare_delivery"]
        require(len(ops) == len(actual), f"round {i}: dropped or extra operation")
        for op, (j, name, args) in zip(ops, actual):
            key = f"{i}/{j}"
            session = plan.get("recorded_sessions", {}).get(key)
            image = plan.get("image_observations", {}).get(key)
            denial = plan.get("pre_spawn_rejections", {}).get(key)
            if name == "native_run":
                require(len(args) == 5 and all(type(n) is int and n > 0 for n in args[3:]),
                        "invalid native invocation")
            if session or image or denial:
                require(name == "native_run" and sum(bool(v) for v in (session, image, denial)) == 1,
                        "ambiguous adapter")
                special.add(key)
            require(name in NATIVE, f"round {i}: disallowed execution route")
            fields = op["arguments"]
            result = results.get(op.get("call_id"))
            rejected = (isinstance(result, str) and result.startswith("exec_command failed: CreateProcess")
                        and "Rejected(" in result)
            require(bool(denial) == rejected, "pre-spawn denial removed or invented")
            if denial:
                token = sha256(result.encode()).hexdigest()
                expected = dict(state="rejected_before_spawn", ordinal=i, rejection_sha256=token)
                require(op["tool"] == "exec_command" and token == denial and args[1:3] == [cwd, "once"]
                        and shlex.split(args[0]) == ["printf", "%s\\n", "Q594 " + json.dumps(expected, sort_keys=True)],
                        "denied command reached executable plan")
            elif session:
                action = session["action"]
                opening = action == "open"
                require(session["ordinal"] == i and turn["operations"][session["operation"]] == op
                        and op["tool"] == ("exec_command" if opening else "write_stdin")
                        and action in ("open", "poll", "interrupt"), "session operation drift")
                if not opening:
                    require(int(fields["session_id"]) == session["session"], "different terminal")
                if action == "poll" and session.get("expected") not in ("running", None):
                    action = "join"
                require(args == [fields["cmd"] if opening else fields.get("chars", ""), cwd,
                                 f"{action}:{session['session']}", session["wait_ms"], plan["job_lifetime_ms"]],
                        "session input, timeout or action changed")
            elif image:
                require(op["tool"] == "view_image" and args[1:3] == [cwd, "once"] and
                        args[0] == shlex.join(["/native/bin/view_image", "--metadata", "--", fields["path"]])
                        and image["sha256"] == sha256(base64.b64decode(result[0]["image_url"].split(",")[1],
                                                                      validate=True)).hexdigest(),
                        "image identity changed")
            elif op["tool"] == "write_file":
                require(name == "file_write" and args == [fields["path"], fields["text"]],
                        f"round {i}: substituted write")
            elif op["tool"] != "exec_command":
                raise ValueError(f"round {i}: unsupported interactive or image operation")
            elif step.get("kind") == "compute":
                if "io" in step:
                    from q1.replay_bundle import compute_io
                    route = compute_io(step, pack["task"], script["script_sha256"])
                    exports = [[source["shell"], target] for source, target in
                               zip(step["io"]["outputs"], route["outputs"], strict=True)
                               if isinstance(source, dict) and "shell" in source]
                    if exports:
                        route["shell"] = exports
                    require(json.loads(args[2], object_pairs_hook=unique) == route, "changed stream I/O")
                else:
                    require(args[2] == step["output"] and (outputs is None or args[2] in outputs),
                            "changed stream destination")
                require(name == "work.run_file" and len(args) == 4 and args[:2] == [step["name"], step["program"]]
                        and args[-1] == step["capacity"] and step["logical_sha256"] == turn["logical_sha256"],
                        f"round {i}: substituted stream")
            else:
                require(name == "native_run" and len(args) == 5 and
                        args[:2] == [fields["cmd"], fields.get("workdir") or cwd] and
                        all(type(v) is int and v > 0 for v in args[3:]),
                        f"round {i}: command, directory or deadline changed")
                sessions.append(args[2])
    require(special == {key for tag in ("recorded_sessions", "image_observations", "pre_spawn_rejections")
                        for key in plan.get(tag, {})}, "orphan adapter binding")
    expected = ["once"] * len(sessions)
    if pack["provider_source"] == "reference_solution" and len(sessions) > 1:
        expected = ["start", *(["resume"] * (len(sessions)-2)), "end"]
    require(sessions == expected, "session state lost between calls")


def delays(samples, plan, delay, seed):
    result = {}
    for lane, logical in samples.items():
        for i, event in enumerate(logical):
            require(event["status"] == "complete" and event["script_sha256"] == plan["sha256"]
                    and event["logical_sha256"] == plan["round_sha256"][i] and event["mode"] == delay
                    and event["seed"] == seed, "delay, seed or sequence")
            result[lane, i] = (event["logical_sha256"], event["draw"], event["target_ns"][-1])
    return result


class CheckerUnavailable(ValueError):
    """No answer verdict because the checker sandbox did not start."""


class CheckerRejected(ValueError):
    """A genuine submission failed the original first check."""


def submitted(event, row, task, lane):
    file = event["file"]
    raw = base64.b64decode(file["base64"], validate=True)
    require(event["id"] == lane and row["task"] == task
            and row["file"] == {k: v for k, v in file.items() if k != "base64"}
            and len(raw) == file["bytes"] and sha256(raw).hexdigest() == file["sha256"] == row["answer_sha256"],
            "submitted bytes or lane identity changed")
    return raw


def deliveries(root, task, rows):
    from q1.row_archive import read_rows
    require(Path(task).name == task and task not in ("", ".", ".."), "invalid registered task")
    hashes = []
    for lane, (event, row) in enumerate(zip(read_rows(root/"gateway-outputs.json"), rows, strict=True)):
        file = event["file"]
        raw = submitted(event, row, task, lane)
        directory = root/"answers"/f"{lane:04d}-{task}"
        path = directory/"check.json"
        grade = read(path)
        output = grade["output"]
        require(task == grade["task"]
                and Path(row["check_record"]).parts[-3:] == path.parts[-3:]
                and Path(output).name == output and output not in ("", ".", "..")
                and file["path"] == "app/"+output and file["bytes"] == grade["bytes"]
                and file["sha256"] == grade["sha256"]
                and (directory/output).read_bytes() == raw, "submitted bytes, lane or checker identity changed")
        require(row["passed"] is grade["first"]["passed"], "checker verdict changed")
        if grade["first"].get("checker_error"):
            raise CheckerUnavailable("original checker unavailable")
        if grade["first"]["passed"] is False:
            raise CheckerRejected("original checker rejected the delivered answer")
        require(grade["first"]["passed"] is True and grade["recheck"] is None, "missing or retried first grade")
        hashes.append(digest(path))
    return hashes


def native_launch(boot, cpus, memory_mib, kernel):
    observed = inspect_argv(boot["argv"], True, cpus, memory_mib)
    require(all(boot[k] == v for k, v in observed.items())
            and boot["native"] is True and boot["kvm"] is True and boot["elf_sha256"] == kernel
            and boot["guard_sha256"] == digest(Path(__file__).with_name("guard.py"))
            and boot["argv"].count("-kernel") == 1 and len(boot["multiboot_sha256"]) == 64,
            "kernel or emulator proof mismatch")


def no_toolbox(*stages):
    require(not any(data.get(k) for data in stages for k in
                    ("tool_volume", "tool_volume_sha256", "linux", "toolbox", "toolbox_sha256", "external_tools")),
            "Linux toolbox or disk present")


def review(root, native, settings):
    trial = read(root / "trial.json")
    capture = read(root / "capture.json")
    launch_file = "native-launch.json" if native else "launch.json"
    boot = read(root / launch_file)
    usage = read(root / "process/usage.json")
    plans = read(root / "logical-plans.json")
    require(len(plans) == 1, "expected one plan")
    (task, plan), = plans.items()
    rows = trial["rows"]
    for data in (capture, trial, boot):
        retry_free(data)
    arm = "native" if native else "original"
    require(settings["original"] != settings["native"], "same image used for comparison")
    from registration import fingerprint
    require(fingerprint(plan) == settings["plans"][arm], "plan differs from registered operations")
    require(capture["collection_status"] == "recorded" and trial["replay_status"] == "matched"
            and len(capture["rows"]) == len(rows), "missing capture or replay stage")
    for before, after in zip(capture["rows"], rows, strict=True):
        retry_free(before)
        retry_free(after)
        require(all(before[k] == after[k] for k in ("id", "task", "message", "file", "answer_sha256", "mechanisms")),
                "lane changed after collection")
    for field in ("cpu_topology", "guest_memory_mib", "toolbox_sha256"):
        require(capture[field] == trial[field], "collection environment changed")
    require(capture["status"] == "collected"
            and capture["replay_status"] == "matched", "checker or replay failed")
    require(len(rows) == settings["width"] and [r["id"] for r in rows] == list(range(len(rows))),
            "missing or duplicate session")
    for field in ("outputs_sha256", "delay_sha256", "elf_sha256", "bundle_sha256", "script_sha256"):
        require(capture[field] == trial[field], f"{field} changed after capture")
    require(digest(root / "gateway-outputs.json") == trial["outputs_sha256"]
            and digest(root / "delay.jsonl") == trial["delay_sha256"]
            and trial["bundle_sha256"] == settings["bundle_sha256"]
            and trial["script_sha256"] == settings["script_sha256"] == plan["sha256"]
            and trial["elf_sha256"] == settings["native" if native else "original"], "artifact identity")
    require(trial["cpu_topology"] == dict(allowed_host_cpus=settings["cpus"], guest_vcpus=len(settings["cpus"]))
            and trial["guest_memory_mib"] == settings["memory_mib"], "guest topology mismatch")
    require(boot["cpus"] == settings["cpus"] and boot["memory_mib"] == settings["memory_mib"]
            and boot["native"] is native and boot["kvm"] is True, "QEMU evidence")
    if native:
        native_launch(boot, settings["cpus"], settings["memory_mib"], settings["native"])
        launch_sha = digest(root / launch_file)
        require(all(value.get("execution") == "native-tools" and not value.get("native_evidence_error")
                    and value["launch_sha256"] == launch_sha
                    for value in (trial, capture)), "missing or failed native launch stage")
        require(plan["execution"] == "native-tools" and not trial["toolbox_sha256"], "native route missing")
        no_toolbox(capture, trial, boot)
    else:
        require(plan.get("execution") != "native-tools", "missing original arm")
    reply, samples, observations, inner, actual = pages(root, rows, plan, native, records)
    expected = settings["width"] * len(plan["rounds"])
    controls = actual - expected
    for data in (capture, trial):
        require(data["expected_http"] == expected and data["control_requests"] == controls and
                data["actual_http"] == actual, "extra or missing gateway request")
    if "checker_image_sha256" in settings:
        resource = read(root / "offline-grading-resource.json")
        require(resource["checker_image_sha256"] == settings["checker_image_sha256"]
                and resource["acquired_ns"] <= resource["qemu_started_ns"]
                <= resource["qemu_ended_ns"] <= resource["ended_ns"], "wrong or incomplete grading VM")
        guest_exit = (root / "offline-guest-exit").read_text().strip()
        require(guest_exit in ("0", "1"), "grading VM did not produce a verdict")
    grades = deliveries(root, task, rows)
    if "checker_image_sha256" in settings:
        require(guest_exit == "0", "grading VM did not succeed")
    require(trial["status"] == "complete", "checker or replay failed")
    calls, kinds = Counter(), Counter()
    for lane, row in enumerate(rows):
        require(row.get("session_status", "complete") == "complete"
                and not any(row.get(k) for k in ("gateway_error", "fixed_divergence", "delivery_error", "script_error")),
                "missing delivery or failed original checker")
        names = observations[lane]
        calls.update(names)
        kinds[category(names)] += 1
    require(all(type(usage[k]) is int and usage[k] >= 0 for k in
                ("user_ns", "system_ns", "wall_ns", "peak_rss_bytes")), "invalid resource receipt")
    metrics = dict(cpu_ns=usage["user_ns"]+usage["system_ns"], wall_ns=usage["wall_ns"],
                   peak_rss_bytes=usage["peak_rss_bytes"])
    require(all(metrics.values()), "missing QEMU measurement")
    return (dict(**metrics, task=task, bundle_sha256=settings["bundle_sha256"],
                 script_sha256=settings["script_sha256"], rounds=plan["round_sha256"],
                 outputs=[row["file"]["path"] for row in rows],
                 calls=calls, lanes={k: kinds[k] for k in CATEGORIES},
                 native_launch=trial.get("launch_sha256"),
                 unverified_dispatch_lanes=sum(d["state"] == "unverified" for d in inner),
                 observed_dispatches=sum(d["events"] for d in inner),
                 plan_sha256=digest(root / "logical-plans.json"), replies_sha256=digest(root / "tool-results.jsonl"),
                 grades=grades, stages={f: digest(root/f) for f in (launch_file, "capture.json", "trial.json",
                         "gateway-outputs.json", "delay.jsonl", "process/usage.json")},
                 flows=[f"{i}/{j}" for i, group in enumerate(plan["guest"])
                        for j, call in enumerate(group) if call[0] == "work.run_file"],
                 denials=sorted(plan.get("pre_spawn_rejections", {})), controls=controls),
            [r["answer_sha256"] for r in rows], reply,
            delays(samples, plan, settings["delay"], settings["seed"]))


def compare(original, native, script):
    left, delivered, replies_a, delays_a = original
    right, output, replies_b, delays_b = native
    # Each arm has already supplied every delivered byte, its checker input,
    # and a passing original first verdict. Exact-content requirements belong
    # to that checker. Preserve the stricter differential as a separate result.
    width = len(delivered)
    require(width and width == len(output) == len(left["grades"]) == len(right["grades"]),
            "missing delivery or grade")
    require(left["task"] == right["task"] and left["bundle_sha256"] == right["bundle_sha256"]
            and left["outputs"] == right["outputs"]
            and left["script_sha256"] == right["script_sha256"]
            and left["rounds"] == right["rounds"] == [r["logical_sha256"] for r in script["rounds"]]
            and ("script_sha256" not in script or script["script_sha256"] == left["script_sha256"]),
            "different workload")
    require(len(delays_a) == width * len(script["rounds"]) > 0, "missing logical turns")
    require(delays_a == delays_b, "logical rounds, delay targets or draws differ")
    equal = sum(x == y for x, y in zip(delivered, output))
    pairs = 0
    different = 0
    require(left["flows"] == right["flows"], "changed computation coordinates")
    for i, turn in enumerate(script["rounds"]):
        ops = turn["operations"]
        j = int(i == 0 and not any(op["tool"] == "declare_delivery" for op in ops))
        for op in ops:
            tool = op["tool"]
            if tool in ("message", "complete"):
                continue
            if tool in ("exec_command", "write_stdin") and f"{i}/{j}" not in left["flows"]:
                for lane in range(len(delivered)):
                    coord = lane, i, j
                    require(coord in replies_a and coord in replies_b, f"{coord}: missing command receipt")
                    require(replies_a[coord][0] == replies_b[coord][0], f"{coord}: different command status")
                    different += replies_a[coord][1:] != replies_b[coord][1:]
                    if f"{i}/{j}" not in right["denials"]:
                        pairs += 1
            j += 1
    return dict(original=left, native=right, command_pairs=pairs,
                comparison="original-first-v1", byte_equal=equal, byte_different=width-equal,
                command_output_different=different, legacy_match=equal == width and not different)


def review_pair(root, settings, script):
    require_group(settings)
    left = review(root/"original", False, settings)
    right = review(root/"native", True, settings)
    require(settings["order"] in (["original", "native"], ["native", "original"]), "missing arm order")
    expected = [(phase, arm, stage) for phase in ("collect", "grade")
                for arm in settings["order"] for stage in ("start", "end")]
    events = list(records(root/"stages.jsonl"))
    for event in events:
        retry_free(event)
    require([(e["phase"], e["arm"], e["stage"]) for e in events] == expected
            and all(e["rc"] == 0 for e in events if e["stage"] == "end"),
            "missing, failed, reordered or retried stage")
    return compare(left, right, script)
