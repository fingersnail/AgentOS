"""Replay single-text-output reference tasks through the named-worker gateway."""

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
from tempfile import TemporaryDirectory

from benchmarks.artifacts import digest_file
from benchmarks.core import ROOT
from .file_plan import canonical
from .reference_shell import bash_heredoc
from .fixed_gateway import fixed_endpoint
from .model_limit import fixed_model_policy
from .replay_bundle import compute_io, validate
from .session_clocks import BATCH_SECONDS
from .terminalbench import CACHE
from .bundle_task import checked_task, participant
from .workloads import guest_batch


def encode(task, pack, blobs, shell_wait_ms=30000, job_lifetime_ms=None, *, separate_shell_deadlines=False, native_tools=False):
    from .recorded_tools import ordinary_terminal_command, shell_deadlines
    from .task_protocol import declaration
    if separate_shell_deadlines and (type(job_lifetime_ms) is not int or job_lifetime_ms <= 0):
        raise ValueError("explicit shell deadlines require a positive job lifetime")
    workdir = declaration(pack.get("task"))["workdir"]
    plan = json.loads((blobs / pack["script"]).read_bytes())
    outputs = task.delivery_paths
    rounds = plan["rounds"]
    spec = participant(pack, blobs, job_lifetime_ms=job_lifetime_ms, terminal_images=separate_shell_deadlines,
                       native_tools=native_tools)
    session = plan.get("terminal_session")
    if session is not None:
        interval = session["yield_time_ms"]
        if type(interval) is not int or not 0 < interval <= shell_wait_ms:
            raise ValueError("interactive yield must fit the registered foreground wait")
        shell_wait_ms = interval
    compute = any(s["kind"] == "compute" for s in spec["native_steps"].values())
    delivery = "mixed" if any("io" in step for step in spec["native_steps"].values()) else ("compute" if compute else "ordinary")
    guest = []
    shell_previews = {}
    shell_exit_codes = {}
    terminal_observations = []
    timed_shells = []
    recorded_sessions = {}
    image_observations = {}
    pre_spawn = {}
    native_shells = []
    for i, ops in enumerate(spec["adapter_rounds"]):
        native = spec["native_steps"].get(str(i), {})
        calls = []
        for op in ops:
            if op["tool"] == "declare_delivery":
                calls.append(
                    [
                        "work.declare_delivery",
                        [delivery, json.dumps(outputs, separators=(",", ":"))],
                    ]
                )
            elif op["tool"] == "write_file":
                calls.append(
                    ["file_write", [op["arguments"]["path"], op["arguments"]["text"]]]
                )
            elif native_tools and "recorded_session" in op:
                step = op["recorded_session"]
                action = step["action"]
                if action == "open":
                    text = op["arguments"]["cmd"]
                else:
                    text = op["arguments"].get("chars", "")
                    if action == "poll" and step.get("expected") not in ("running", None):
                        action = "join"
                if not job_lifetime_ms or action not in ("open", "poll", "join", "interrupt"):
                    raise ValueError("native terminal requires a registered action and lifetime")
                recorded_sessions[f"{i}/{len(calls)}"] = step
                calls.append(["native_run", [text, workdir, f"{action}:{step['session']}",
                                             step["wait_ms"], job_lifetime_ms]])
            elif native_tools and op["tool"] == "view_image":
                import shlex
                key = f"{i}/{len(calls)}"
                image_observations[key] = op["image"]
                terminal_observations.append(key)
                source = shlex.join(["/native/bin/view_image", "--metadata", "--", op["arguments"]["path"]])
                wait, lifetime = shell_deadlines(op, shell_wait_ms, job_lifetime_ms, separate_shell_deadlines)
                calls.append(["native_run", [source, workdir, "once", wait, lifetime]])
            elif op["tool"] == "exec_command" and native.get("kind") == "compute":
                if "io" in native:
                    io = compute_io(native, pack["task"], plan["script_sha256"])
                    if native_tools:
                        exports = [[out["shell"], path] for out, path in
                                   zip(native["io"]["outputs"], io["outputs"], strict=True)
                                   if isinstance(out, dict) and "shell" in out]
                        if exports:
                            io["shell"] = exports
                    route = json.dumps(io, separators=(",", ":"))
                else:
                    route = native["output"]
                    if route not in outputs:
                        raise ValueError("native output is outside the declared files")
                calls.append(["work.run_file", [native["name"], native["program"], route, native["capacity"]]])
            elif op["tool"] == "exec_command":
                if native_tools and "pre_spawn" in op:
                    pre_spawn[f"{i}/{len(calls)}"] = op["pre_spawn"]
                if "recorded_session" in op:
                    recorded_sessions[f"{i}/{len(calls)}"] = op["recorded_session"]
                # Reference Bash proceeds after this foreground invocation returns. If the
                # tool yields early, read the same activity through its existing deadline.
                if op.get("terminal_observation") or (separate_shell_deadlines and pack["provider_source"] == "reference_solution"):
                    terminal_observations.append(f"{i}/{len(calls)}")
                command = op["arguments"]["cmd"]
                if "recorded_exit" in op:
                    command = op["recorded_exit"]["command"]
                    shell_exit_codes[f"{i}/{len(calls)}"] = op["recorded_exit"]["code"]
                if "shell_preview" in op:
                    preview = op["shell_preview"]
                    if "listing" in preview:
                        from .recorded_listing import gateway_listing_command, registered_listing
                        if not registered_listing(task.name, plan["script_sha256"], i, len(calls), op["arguments"], preview):
                            raise ValueError("unregistered log listing")
                        if not native_tools:
                            command = gateway_listing_command(command, preview)
                    shell_previews[f"{i}/{len(calls)}"] = preview
                # Each replay environment owns its /tmp. Match the native shell
                # even when the guest has no passwd database. Commands and
                # tool volumes can still export their own HOME afterwards.
                if separate_shell_deadlines and ordinary_terminal_command(op):
                    timed_shells.append(f"{i}/{len(calls)}")
                wait, lifetime = shell_deadlines(op, shell_wait_ms, job_lifetime_ms, separate_shell_deadlines)
                if native_tools:
                    directory = op["arguments"].get("workdir", workdir)
                    args = [command, directory, "once", wait, lifetime]
                    native_shells.append(args)
                    calls.append(["native_run", args])
                else:
                    source = ("export HOME=/tmp PATH=/opt/d70/bin:/usr/bin:/bin PYTHONHOME=/usr PYTHONDONTWRITEBYTECODE=1\n"
                              f"cd {workdir} || exit 1\n" + bash_heredoc(command))
                    calls.append(["shell_run", [source, wait, lifetime, True]])
            elif op["tool"] != "complete":
                raise ValueError(f"unknown reference operation {op['tool']}")
        guest.append(calls)
    if pack["provider_source"] == "reference_solution" and len(native_shells) > 1:
        for args in native_shells:
            args[2] = "resume"
        native_shells[0][2], native_shells[-1][2] = "start", "end"
    return dict(
        version="file-interface-v2",
        **({"execution": "native-tools"} if native_tools else {}),
        **({"image_observations": image_observations} if image_observations else {}),
        **({"pre_spawn_rejections": pre_spawn} if pre_spawn else {}),
        task=task.name,
        guest=guest,
        **({"final_tool_reply": True} if spec["file_plan"].get("final_tool_reply") else {}),
        **({"recorded_sessions": recorded_sessions, "job_lifetime_ms": job_lifetime_ms} if recorded_sessions else {}),
        **({"terminal_observations": terminal_observations} if terminal_observations else {}),
        **({"timed_shells": timed_shells, "terminal_job_lifetime_ms": job_lifetime_ms} if timed_shells else {}),
        **({"shell_previews": shell_previews} if shell_previews else {}),
        **({"shell_exit_codes": shell_exit_codes} if shell_exit_codes else {}),
        rounds=spec["file_plan"]["rounds"],
        sha256=plan["script_sha256"],
        logical_bytes=[r["logical_bytes"] for r in rounds],
        round_sha256=[r["logical_sha256"] for r in rounds],
        **({"recorded_ns": pack["recorded_ns"]} if "recorded_ns" in pack else {}),
        **({"interactive_yield_ms": shell_wait_ms} if session is not None else {}),
    )


def interactive_waits(root, interval, returns):
    trace = [json.loads(line) for line in (root / "delay.jsonl").read_bytes().splitlines()]
    windows = {(r.get("message"), r.get("logical_round")): r for r in trace}
    by_wire = defaultdict(list)
    for row in trace:
        by_wire[(row["session"], row["request_sha256"])].append(row)
    requests = json.loads((root / "model/calls.json").read_bytes())["calls"]
    rows = []
    for call, (ordinal, job) in returns.items():
        tag, move, _ = call.rsplit("_", 2)
        message = tag.replace("file_", "message_", 1)
        move = int(move)
        issued = windows.get((message, move), {})
        request = requests[ordinal]
        candidates = by_wire[(request["session"], request["wire_request_sha256"])]
        following = max((r for r in candidates if r["start_ns"] <= request["start_ns"]),
                        key=lambda r: r["start_ns"], default={})
        elapsed = None
        if issued.get("end_ns") is not None and following.get("start_ns") is not None:
            elapsed = following["start_ns"] - issued["end_ns"]
        state = job.get("state")
        reason = "process_exit" if state == "completed" else "yield" if state == "running" else state
        row = dict(move=move, message=message, observed_request=ordinal, yield_time_ms=interval,
                   return_reason=reason, waited_ns=elapsed, clock="provider_round_trip", exit_code=job.get("exit_code"))
        marker = re.search(r"(?m)^Q544 (\{[^\r\n]+\})\s*$", job.get("text") or "")
        if marker:
            row["guest_observation"] = json.loads(marker.group(1))
        rows.append(row)
    return rows


def observation_gap(rows, error=None):
    if error and any(row.get("gateway_error") for row in rows):
        return f"gateway observation interrupted: {error}"
    if any(row.get("observer_disconnects", 0) > row.get("observer_reconnects", 0) for row in rows):
        return "gateway observation ended before reconnection"
    if any(row.get("observer_reconnects") for row in rows):
        return "gateway observer reconnected"
    return None


def audit(root, rows, plan, requests, *, phase_profile=False):
    for row in rows:
        if not row.get("passed"):
            raise ValueError(f"session {row['id']}: original checker or delivery failed")
    return audit_capture(root, rows, plan, requests, phase_profile=phase_profile)


def registered_work(root, rows, plan, requests):
    """Check real deliveries and the ordered registered turns, including shell continuations."""
    for row in rows:
        lane = row["id"]
        for issue in ("script_error", "fixed_divergence", "gateway_error", "delivery_error"):
            if row.get(issue):
                raise ValueError(f"session {lane}: {issue}")
        status = row.get("session_status", "complete")
        if status not in ("complete", "timing_unavailable"):
            raise ValueError(f"session {lane}: {status}")
        if not row.get("message") or not row.get("answer_sha256") or not row.get("file"):
            raise ValueError(f"session {lane}: missing worker message or file delivery")
    expected = len(rows) * len(plan["rounds"])
    trace = defaultdict(list)
    for line in (root / "delay.jsonl").read_bytes().splitlines():
        call = json.loads(line)
        trace[call.get("message")].append(call)
    from .shell_controls import logical_calls, observations
    evidence = observations(root, trace)
    controls = {}
    sessions = []
    for row in rows:
        calls = sorted(trace.pop(row["message"], []), key=lambda c: c["start_ns"])
        for call in calls:
            if call.get("status") != "complete":
                reason = "shell job ended in state timed_out"
                if call.get("reason") != reason:
                    reason = "unsuccessful gateway request"
                raise ValueError(f"session {row['id']}: {reason}")
        calls, controls[str(row["id"])] = logical_calls(calls, row.get("message"), plan, evidence)
        if len(calls) != len(plan["rounds"]):
            raise ValueError(
                f"session {row['id']} received {len(calls)} replies, expected {len(plan['rounds'])}"
            )
        for i, call in enumerate(calls):
            if (
                call["status"],
                call["script_sha256"],
                call["logical_round"],
                call["logical_sha256"],
                call["logical_tokens"],
            ) != (
                "complete",
                plan["sha256"],
                i,
                plan["round_sha256"][i],
                max(1, (plan["logical_bytes"][i] + 3) // 4),
            ):
                raise ValueError(
                    f"session {row['id']} round {i}: mismatched logical reply"
                )
        sessions.append(calls)
        if row["file"]["sha256"] != row["answer_sha256"]:
            raise ValueError(
                f"session {row['id']}: delivery digest differs"
            )
    count = sum(c["count"] for c in controls.values())
    if requests != expected + count or trace:
        raise ValueError(
            f"observed {requests} requests for {expected} registered replies"
        )
    verified = dict(
        logical_responses=expected, control_requests=count, shell_control_lanes=controls,
        artifact_sha256=[r["answer_sha256"] for r in rows],
        status="complete",
    )
    return verified, sessions


def audit_capture(root, rows, plan, requests, *, phase_profile=False):
    """Verify the recorded work and delivery without depending on offline grading."""
    verified, sessions = registered_work(root, rows, plan, requests)
    floors = []
    intervals = []
    for calls in sessions:
        floor = 0
        for i, call in enumerate(calls):
            if call.get("mode") == "recorded":
                from .recorded_timing import verify
                verify(call, plan["recorded_ns"][i])
            floor += call["target_ns"][-1]
            if phase_profile:
                intervals.append((call["start_ns"], call["end_ns"]))
        floors.append(floor)
    if gap := observation_gap(rows):
        return dict(**verified, timing_unavailable=gap)
    wall = max(r["end_ns"] for r in rows) - min(r["start_ns"] for r in rows)
    floor = max(floors)
    if wall <= 0 or wall < floor:
        raise ValueError("invalid workload window or logical model floor")
    if phase_profile:
        start, end = min(r["start_ns"] for r in rows), max(r["end_ns"] for r in rows)
        if not intervals or any(not start <= begin <= stop <= end for begin, stop in intervals):
            raise ValueError("logical model timestamps fall outside the observed gateway window")
        intervals.sort()
        first, last = intervals[0]
        longest_idle = 0
        for begin, stop in intervals[1:]:
            longest_idle = max(longest_idle, begin - last)
            last = max(last, stop)
        verified["gateway_phases_ns"] = dict(entry=first-start, first_to_last_model=last-first,
                                             tail=end-last, longest_between_model_calls=longest_idle)
    return dict(**verified, wall_ns=wall, floor_ns=floor, outside_model_ns=wall - floor)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bundle", type=Path, required=True)
    p.add_argument("--sha256", required=True)
    p.add_argument("--cache", type=Path, default=CACHE)
    p.add_argument("--tool-volume", type=Path)
    p.add_argument("--native-tools", action="store_true",
                   help="use an opt-in native-tools kernel, with no guest Linux toolbox or launcher")
    p.add_argument("--boot-toolbox-receipt", type=Path,
                   help="reuse the two boot files identified by an archived gateway toolbox.json")
    p.add_argument("--native-isolation", action="store_true",
                   help="require audited native KVM capture with the pinned kernel and no tool disks")
    p.add_argument("--full-tool-results", action="store_true",
                   help="retain complete tool replies, their UTF-8 byte lengths and digests")
    p.add_argument("--untimed-directory-times", action="store_true",
                   help="request directory listing times only for an isolated, untimed single-lane audit")
    p.add_argument("--serial-tool-audit", action="store_true",
                   help="retain ordered guest tool-call and completion events for each replay lane")
    p.add_argument("--kernel", type=Path, required=True)
    p.add_argument("--width", type=int, choices=(1, 16, 128), required=True)
    p.add_argument("--match-host-cpus", action="store_true",
                   help="fit the eight-vCPU guest to the available CPUs for a functional replay")
    p.add_argument("--guest-memory-mib", type=int, default=4096,
                   help="RAM in MiB for this guest (the original gateway uses 4096)")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--timeout", type=int)
    p.add_argument("--separate-shell-deadlines", action="store_true",
                   help="register independent foreground wait and job lifetime for ordinary recorded terminal commands")
    p.add_argument("--stop-on-fixed-divergence", action="store_true",
                   help="seal a diagnostic lane after its verified original tool result is irreconcilable")
    p.add_argument("--recover-observer", action=argparse.BooleanOptionalAction, default=True,
                   help="recover submitted work from gateway history after transport loss (default: enabled)")
    p.add_argument("--record-session-times", action="store_true", help="record prompt-to-final times without a per-session cutoff")
    p.add_argument("--session-timeout", type=int, help="limit each submitted session through its final reply, in seconds")
    p.add_argument("--shell-wait-ms", type=int,
                   help="time to wait for a foreground tool result within the session budget")
    p.add_argument("--delay", choices=("none", "uniform", "recorded"), default="none")
    p.add_argument("--mechanism-counts", action="store_true", help="capture the registered environment/stream counters")
    p.add_argument("--model-io", type=int, choices=(0, 1), help="E6 same-ELF model I/O arm")
    phase = p.add_mutually_exclusive_group()
    phase.add_argument("--collect-only", action="store_true")
    phase.add_argument("--grade-only", action="store_true")
    args = p.parse_args()
    if args.untimed_directory_times and not (args.native_isolation and args.width == 1):
        p.error("directory time evidence requires single-lane native isolation")
    if args.native_isolation:
        if not (args.native_tools and args.collect_only) or args.boot_toolbox_receipt or os.environ.get("AGENT_OS_TOOL_VOLUME"):
            p.error("isolated native capture requires --native-tools and --collect-only without a boot toolbox or mounted volume")
        args.full_tool_results = args.serial_tool_audit = True
    if not 32 <= args.guest_memory_mib <= 32768:
        p.error("--guest-memory-mib must fit the launcher's range of 32 to 32768 MiB")
    pack = validate(args.bundle, args.sha256)
    if "replay_budget" in pack:
        budget = pack["replay_budget"]
        wait = 1000 * budget["foreground_wait_s"]
        if args.timeout not in (None, budget["total_s"]) or args.shell_wait_ms not in (None, wait):
            p.error("gateway options differ from the registered task budget")
        args.timeout, args.shell_wait_ms = budget["total_s"], wait
    elif args.timeout is None:
        args.timeout = BATCH_SECONDS if args.model_io is not None else 180
    if args.session_timeout is not None and not 0 < args.session_timeout <= args.timeout:
        p.error("--session-timeout must be positive and fit the batch timeout")
    if args.shell_wait_ms is not None and not 0 < args.shell_wait_ms <= args.timeout * 1000:
        p.error("--shell-wait-ms must be positive and fit the session timeout")
    replay_script = os.environ.get("AGENT_OS_D77_SCRIPT_SHA256", "") if args.collect_only else ""
    with checked_task(args.bundle, args.sha256, args.tool_volume, args.cache, replay_script_sha256=replay_script) as (task, _):
        if args.grade_only:
            return grade_capture(args, task)
        return replay(args, pack, task)


def archived_toolbox(receipt):
    files = json.loads(receipt.read_bytes())
    if set(files) != {"linux-tools.json", "linux-tools.pack"}:
        raise ValueError("archived boot toolbox must identify both boot files")
    for name, item in files.items():
        path = (receipt.parent / item["path"]).resolve(strict=True)
        if digest_file(path) != item["sha256"]:
            raise ValueError(f"archived boot file changed: {name}")
        item["path"] = str(path)
    return files


def gateway_material(root, bundle, pack, volume, receipt=None):
    from m8.peers import gateway_toolbox
    from .offline_install import extend_toolbox, install_volume
    if receipt is None:
        gateway_toolbox(root)
        toolbox = json.loads((root / "toolbox.json").read_bytes())
    else:
        toolbox = archived_toolbox(receipt)
        (root / "toolbox.json").write_bytes(canonical(toolbox))
    mirror = pack.get("install_mirror") or {}
    recording_mount = False
    if volume and pack["provider_source"] == "recorded":
        script = json.loads((bundle / "blobs" / pack["script"]).read_bytes())
        recording_mount = any(
            re.search(r"/m7/volume(?![\w.-])", op["arguments"]["cmd"])
            for row in script["rounds"] for op in row["operations"] if op["tool"] == "exec_command"
        )
    if mirror or recording_mount:
        installed = root / "install-tools.img"
        install_volume(volume, installed, mirror, pack["task"],
                       lambda name, resource: bundle / "blobs" / resource["sha256"], recording_mount=recording_mount)
        volume = installed
        if recording_mount:
            (root / "recording-mount.json").write_bytes(canonical(dict(
                path="/m7/volume", read_only=True, source_sha256=pack["tool_volume_sha256"],
                mounted_image_sha256=digest_file(installed))))
    if receipt is not None:
        return toolbox, volume
    return extend_toolbox(root, toolbox, bundle, pack, mirror_on_volume=bool(mirror)), volume


def tool_result_record(ordinal, message, full):
    content = message["content"]
    record = dict(request=ordinal, call=message.get("tool_call_id"), result=content if full else content[:2048])
    if full:
        encoded = content.encode("utf-8")
        record.update(result_bytes=len(encoded), result_sha256=hashlib.sha256(encoded).hexdigest())
        try:
            value = json.loads(content)
        except ValueError:
            record["json_valid"] = False
        else:
            record["json_valid"] = True
            if isinstance(value, dict):
                record["json_keys"] = sorted(value)
                if isinstance(value.get("text"), str):
                    text = value["text"].encode("utf-8")
                    record.update(text_bytes=len(text), text_sha256=hashlib.sha256(text).hexdigest())
    return record


def write_request_shapes(root, shapes, calls):
    """Join already captured evidence after replay. An HTTP ordinal alone has no delegation."""
    errors = []
    causes = {}
    try:
        handoffs = json.loads((root / "handoff-causes.json").read_bytes())
        if not isinstance(handoffs, list):
            raise ValueError("expected an array of handoffs")
        for handoff in handoffs:
            key = (handoff["message"], handoff["input"])
            cause = handoff["cause"]
            causes[key] = cause if causes.get(key, cause) == cause else "unknown"
    except (OSError, ValueError, KeyError, TypeError) as exc:
        causes.clear()
        errors.append(f"handoff-causes.json: {exc}")

    # The listener supplies the same begin_ns for the tape and provider observation.
    # Neither journal's append order is an identity under concurrent connections.
    requests = {}
    for call in calls:
        stamp = call.get("start_ns")
        if stamp is not None:
            requests[stamp] = None if stamp in requests else call["ordinal"]
    seen = set()
    try:
        with (root / "provider.jsonl").open() as stream:
            for number, line in enumerate(stream, 1):
                event = json.loads(line)
                if not isinstance(event, dict):
                    raise ValueError(f"line {number}: expected an observation")
                ordinal = requests.get(event.get("begin_ns"))
                if ordinal not in shapes:
                    continue
                shape = shapes[ordinal]
                if ordinal in seen:
                    shape.update(delivery_reason="unknown", reassignment_cause="unknown")
                    continue
                seen.add(ordinal)
                proof = event.get("fixed_divergence") or {}
                if not isinstance(proof, dict):
                    raise ValueError(f"line {number}: invalid divergence")
                if proof.get("state") == "missing_delivery" and proof.get("delivery_reason") in (
                    "missing_ordinary_path", "undeclared_delivery", "missing_computed_file", "missing_computation",
                ):
                    shape["delivery_reason"] = proof["delivery_reason"]
                subject = proof or event
                shape["reassignment_cause"] = causes.get((subject.get("message"), subject.get("input")), "unknown")
    except (OSError, ValueError, KeyError, TypeError) as exc:
        # An unread suffix could contain a second observation for the same request.
        for ordinal in seen:
            shapes[ordinal].update(delivery_reason="unknown", reassignment_cause="unknown")
        errors.append(f"provider.jsonl: {exc}")

    try:
        with (root / "request-shapes.jsonl").open("x") as stream:
            for call in calls:
                if shape := shapes.get(call["ordinal"]):
                    stream.write(json.dumps(shape) + "\n")
    except OSError as exc:
        errors.append(f"request-shapes.jsonl: {exc}")
    return errors


def replay(args, pack, task):
    host_cpus = sorted(os.sched_getaffinity(0))
    guest_vcpus = min(8, len(host_cpus)) if getattr(args, "match_host_cpus", False) else 8
    guest_memory_mib = getattr(args, "guest_memory_mib", 4096)
    lifetime_ms = 1000 * (getattr(args, "session_timeout", None) or args.timeout)
    native_tools = getattr(args, "native_tools", False)
    serial_audit = getattr(args, "serial_tool_audit", False)
    plan = encode(task, pack, args.bundle / "blobs", getattr(args, "shell_wait_ms", None) or 30000, lifetime_ms,
                  separate_shell_deadlines=getattr(args, "separate_shell_deadlines", False), native_tools=native_tools)
    root = args.out.resolve()
    root.mkdir(parents=True, exist_ok=False)
    if native_tools:
        toolbox, volume = {}, None  # The pinned checker volume stays outside the guest.
    else:
        toolbox, volume = gateway_material(root, args.bundle, pack, args.tool_volume,
                                           getattr(args, "boot_toolbox_receipt", None))
    file = root / "logical-plans.json"
    file.write_bytes(canonical({task.name: plan}))
    from .clock_fields import rule_for
    if rule := rule_for(task.name, plan["sha256"]):
        (root / "clock-rule.json").write_bytes(canonical(rule))

    interval = plan.get("interactive_yield_ms")
    shapes = {} if os.environ.get("Q1_REQUEST_SHAPES") == "1" else None
    seen = set()
    returns = {}
    observer_errors = []

    def observe(ordinal, body):
        messages = body["messages"]
        if shapes is not None:
            last = messages[-1] if messages else {}
            content = str(last.get("content", ""))
            shapes[ordinal] = dict(request=ordinal, message_count=len(messages), last_role=last.get("role"),
                                   last_content_sha256=hashlib.sha256(content.encode("utf-8", "surrogatepass")).hexdigest(),
                                   roles=[m.get("role") for m in messages[-4:]], tool_result=last.get("tool_call_id"),
                                   delivery_reason="unknown", reassignment_cause="unknown")
        with (root / "tool-results.jsonl").open("a") as log:
            for message in messages:
                if message.get("role") == "tool":
                    if interval is not None:
                        # The gateway includes earlier tool results in subsequent model requests.
                        call = message["tool_call_id"]
                        if call in seen:
                            continue
                        seen.add(call)
                        coord = re.fullmatch(r"file_[0-9a-f]{32}_(\d+)_(\d+)", call)
                        if not coord and not call.startswith("wait_"):
                            continue
                        turn, index = map(int, coord.groups()) if coord else (-1, -1)
                        if (0 <= turn < len(plan["guest"]) and 0 <= index < len(plan["guest"][turn])
                                and plan["guest"][turn][index][0] in ("shell_run", "native_run")):
                            try:
                                job = json.loads(message["content"])
                            except (TypeError, json.JSONDecodeError):
                                job = None
                            returns[call] = (ordinal, job if isinstance(job, dict) else {"state": "invalid_tool_result"})
                    coord = re.fullmatch(r"file_[0-9a-f]{32}_(\d+)_(\d+)", message["tool_call_id"])
                    full = (getattr(args, "full_tool_results", False) or message["tool_call_id"].startswith("wait_")
                            or (coord and "/".join(coord.groups()) in plan.get("terminal_observations", ())))
                    record = tool_result_record(ordinal, message, full)
                    log.write(json.dumps(record) + "\n")

    stop_on_tool_divergence = getattr(args, "stop_on_fixed_divergence", False)
    divergence_dir = root / "fixed-divergences"
    divergence_dir.mkdir()
    with TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        with fixed_endpoint(
            root,
            tmp,
            args.delay,
            17,
            None,
            args.timeout,
            on_request=observe,
            file_plans=file, divergence_dir=divergence_dir, stop_on_tool_divergence=stop_on_tool_divergence, width=args.width,
        ) as (port, rec):
            switches, model_in_flight = fixed_model_policy(args.width, {"GATEWAY_WORKERS": args.width},
                                                         timeout=args.timeout)
            if plan.get("timed_shells"):
                switches["CLI_MAX_JOB_LIFETIME_MS"] = plan["terminal_job_lifetime_ms"]
            if serial_audit or getattr(args, "model_io", None) is not None or getattr(args, "mechanism_counts", False):
                switches["GATEWAY_TRACE"] = 1
            if serial_audit and getattr(args, "native_isolation", False):
                switches["GATEWAY_TOOL_AUDIT"] = 1
                if getattr(args, "untimed_directory_times", False):
                    switches["GATEWAY_DIRECTORY_TIMES"] = 1
            if getattr(args, "model_io", None) is not None:
                switches["agentos.model_io"] = args.model_io
            cfg = rec.guest_config(tmp, switches, None, port)
            environment = {"AGENT_OS_TOOL_VOLUME": str(volume.resolve())} if volume else {}
            if getattr(args, "recover_observer", True):
                environment["Q1_RECOVER_OBSERVER"] = "1"
            if getattr(args, "record_session_times", False) or getattr(args, "session_timeout", None) is not None:
                (root / "session-clock.log").touch(exist_ok=False)
                environment["Q1_SESSION_CLOCK"] = str(root / "session-clock.log")
            environment.update(Q1_FIXED_DIVERGENCES=str(divergence_dir), Q1_FIXED_SCRIPT=plan["sha256"])
            if getattr(args, "native_isolation", False):
                from .native_launch import launch_spec
                environment["Q1_NATIVE_LAUNCH"] = launch_spec(root, args.kernel, host_cpus, guest_memory_mib)
            if serial_audit:
                environment["Q1_TOOL_AUDIT"] = "1"
            if interval is not None:
                environment["Q1_TOOL_AUDIT_FILE"] = str(root / "interactive-tool-audit.jsonl")
            rows = guest_batch(
                [task] * args.width,
                0,
                cfg,
                timeout_s=args.timeout,
                env=environment or None,
                account_dir=root / "process",
                kernel=args.kernel.resolve(),
                guest_vcpus=guest_vcpus,
                guest_memory_mib=guest_memory_mib,
                public_outputs=root / "gateway-outputs.json",
                fixed=True,
                on_batch_error=observer_errors.append,
                drain_url=f"http://127.0.0.1:{port}/drain",
                file_delivery=True,
                collect_only=args.collect_only,
                boot_files={name: entry["path"] for name, entry in toolbox.items()},
            )
    if getattr(args, "native_isolation", False):
        proof = json.loads((root / "native-launch.json").read_bytes())
        if not proof["native"] or proof["elf_sha256"] != digest_file(args.kernel):
            raise ValueError("missing native launch evidence")
    if interval is not None:
        (root / "interactive-waits.json").write_bytes(canonical(interactive_waits(root, interval, returns)))
    expected = args.width * len(plan["rounds"])
    result = dict(
        provider_source=pack["provider_source"],
        bundle_sha256=args.sha256,
        script_sha256=plan["sha256"],
        expected_http=expected,
        actual_http=len(rec.calls),
        model_in_flight=model_in_flight,
        model_timeout_ms=int(switches["MODEL_TIMEOUT_MS"]),
        http_limits={k: int(switches[k]) for k in ("HTTP_LISTEN_BACKLOG", "HTTP_MAX_CONNECTIONS", "HTTP_MAX_WEBSOCKETS")},
        cpu_topology=dict(allowed_host_cpus=host_cpus, guest_vcpus=guest_vcpus),
        guest_memory_mib=guest_memory_mib,
        elf_sha256=digest_file(args.kernel),
        toolbox_sha256={name: entry["sha256"] for name, entry in toolbox.items()},
        gateway_sha256=digest_file(ROOT / "tests/q1/file-decision.mjs"),
        bundle_adapter_sha256={name: digest_file(ROOT / "tests/q1" / name) for name in
                              ("bundle_gateway.py", "bundle_task.py", "reference_shell.py", "offline_install.py",
                               "file-decision.mjs", "guest.mjs", "row-archive.mjs", "row_archive.py", "workloads.py", "boot_snapshot.py", "workspace_archive.py", "recorded_timing.py",
                               "recorded_tools.py", "recorded_session.py", "recorded_rows.py", "recorded_preview.py", "recorded_listing.py", "listing-preview.mjs",
                               "shell_controls.py", "shell-continuation.mjs", "fixed-listener.mjs", "fixed-divergence.mjs", "fixed_gateway.py")},
        status="failed",
        rows=rows,
    )
    with (root / "delay.jsonl").open() as stream:
        physical = [r for line in stream if (r := json.loads(line)).get("shell_control")]
    result.update(control_requests=len(physical),
                  control_request_bytes=sum(r.get("request_bytes", 0) for r in physical),
                  control_response_bytes=sum(r.get("response_bytes", 0) for r in physical),
                  control_encoder_cpu_us=sum(r.get("encoder_cpu_us", 0) for r in physical))
    if stop_on_tool_divergence or any(divergence_dir.glob("*.json")):
        result["fixed_divergence_files"] = {f.name: digest_file(f) for f in sorted(divergence_dir.glob("*.json"))}
        result["diagnostic_early_stop"] = any(row.get("fixed_divergence") for row in rows)
    if getattr(args, "recover_observer", True):
        result["observer_recovery_enabled"] = True
    if shapes is not None:
        if errors := write_request_shapes(root, shapes, rec.calls):
            result["request_shape_errors"] = errors
    if observer_errors:
        result["observer_error"] = observer_errors[0]
    if gap := observation_gap(rows, result.get("observer_error")):
        result["timing_unavailable"] = gap
    if getattr(args, "record_session_times", False) or getattr(args, "session_timeout", None) is not None:
        from .session_clocks import session_durations
        clock = root / "session-clock.log"
        session_durations(clock, rows, args.session_timeout)
        result["time_limits"] = dict(batch_s=args.timeout, session_s=args.session_timeout,
                                     clock_sha256=digest_file(clock))
    if getattr(args, "model_io", None) is not None:
        result["model_io"] = args.model_io
        if any((r.get("effective") or {}).get("agentos.model_io") != args.model_io for r in rows):
            (root / "switch-mismatch.json").write_bytes(canonical(result))
            raise ValueError("gateway did not report the requested agentos.model_io state")
    if getattr(args, "native_isolation", False):
        from .native_launch import verify_events
        for row in rows:
            audit = (row.get("mechanisms") or {}).get("tool_audit") or {}
            detail = audit.get("native_dispatch")
            if detail and plan.get("pre_spawn_rejections"):
                # Denial adapters emit a receipt without executing the denied command.
                # Retain their dispatches separately, never count them as tool coverage.
                rejected = plan["pre_spawn_rejections"]
                jobs = detail["jobs"]
                def denied(job):
                    return "/".join(map(str, job["coordinate"])) in rejected
                audit["denial_dispatch"] = [j for j in jobs if denied(j)]
                detail["jobs"] = [j for j in jobs if not denied(j)]
        result.update(execution="native-tools", launch_sha256=digest_file(root / "native-launch.json"))
        try:
            verify_events(plan, rows, physical)
        except (KeyError, IndexError, TypeError, ValueError) as error:
            result["native_evidence_error"] = str(error)
    if args.collect_only:
        return write_capture(root, result, args.width)
    return finish(root, result, plan, args.width)


def write_capture(root, result, width):
    errors = []
    if "native_evidence_error" in result:
        errors.append(result["native_evidence_error"])
    if "observer_error" in result:
        errors.append(f"gateway observation interrupted ({result['observer_error']})")
    if len(result["rows"]) != width:
        errors.append(f"received {len(result['rows'])} session rows for width {width}")
    # A clocked final reply can itself report a failed delegation. Keep the
    # fact that observations landed separate from completion of the script.
    result["collection_status"] = "interrupted" if errors else "recorded"
    expected = result["expected_http"]
    controls = result["control_requests"]
    if result["actual_http"] != expected + controls:
        errors.append(f"received {result['actual_http']} HTTP requests for {expected} registered replies "
                      f"and {controls} shell control requests")
    if len(result["rows"]) == width:
        try:
            plans = json.loads((root / "logical-plans.json").read_bytes())
            if not isinstance(plans, dict) or len(plans) != 1:
                raise ValueError("expected one registered gateway task")
            (task, plan), = plans.items()
            if (plan["sha256"] != result["script_sha256"] or not plan["rounds"]
                    or expected != width * len(plan["rounds"])):
                raise ValueError("capture does not match the registered script")
            if any(row["id"] != lane or row["task"] != task for lane, row in enumerate(result["rows"])):
                raise ValueError("gateway session identity differs from submitted task")
            registered_work(root, result["rows"], plan, result["actual_http"])
        except (KeyError, IndexError, TypeError, ValueError, OSError) as exc:
            errors.append(f"registered replay incomplete ({exc})")
    result["replay_status"] = "incomplete" if errors else "matched"
    result["status"] = "failed" if errors else "collected"
    if errors:
        result["reason"] = ". ".join(errors)
    result["outputs_sha256"] = digest_file(root / "gateway-outputs.json")
    result["delay_sha256"] = digest_file(root / "delay.jsonl")
    (root / "capture.json").write_bytes(canonical(result))
    if errors:
        print(result["reason"], flush=True)
    return int(bool(errors))


def grade_capture(args, task):
    from .deferred import grade_files
    root = args.out.resolve()
    from .native_launch import read_capture
    name, plan, result = read_capture(root, native=getattr(args, "native_tools", False))
    if name != task.name:
        raise ValueError("gateway task changed before grading")
    if (result["bundle_sha256"] != args.sha256 or result["script_sha256"] != plan["sha256"]
            or result["elf_sha256"] != digest_file(args.kernel)
            or result["delay_sha256"] != digest_file(root / "delay.jsonl")):
        raise ValueError("gateway capture registration changed before grading")
    if getattr(args, "record_session_times", False) or getattr(args, "session_timeout", None) is not None or "time_limits" in result:
        expected = dict(batch_s=args.timeout, session_s=args.session_timeout,
                        clock_sha256=digest_file(root / "session-clock.log"))
        if result.get("time_limits") != expected:
            raise ValueError("gateway session clock differs from capture")
    if "fixed_divergence_files" in result:
        actual = {f.name: digest_file(f) for f in (root / "fixed-divergences").glob("*.json")}
        if result["fixed_divergence_files"] != actual:
            raise ValueError("first-divergence evidence changed after collection")
    task.workspace_metadata = "workspace_archive.py" in result.get("bundle_adapter_sha256", {})
    result["rows"] = grade_files(root, [task] * args.width, result["rows"], result["outputs_sha256"])
    return finish(root, result, plan, args.width)


def finish(root, result, plan, width):
    rows = result["rows"]
    result["status"] = "failed"
    observer_error = result.get("observer_error")
    if gap := observation_gap(rows, observer_error):
        result["timing_unavailable"] = gap
    try:
        if len(rows) != width:
            raise ValueError(f"received {len(rows)} session rows for width {width}")
        if "time_limits" in result:
            failed = [row for row in rows if row["session_status"] != "complete"]
            for row in failed:
                row.setdefault("original_checker_passed", row.get("passed"))
                row["passed"] = False
            if failed and not observer_error:
                parts = []
                diverged = sum(row["session_status"] == "fixed_divergence" for row in failed)
                if diverged:
                    parts.append(f"{diverged} session(s) stopped at a fixed replay divergence")
                limit = result["time_limits"]["session_s"]
                timed_out = sum(row["session_status"] == "timeout" and limit is not None for row in failed)
                if timed_out:
                    parts.append(f"{timed_out} session(s) exceeded {limit} s")
                missing = len(failed) - timed_out - diverged
                if missing:
                    parts.append(f"{missing} session(s) lack a timed final reply")
                raise ValueError("; ".join(parts))
        if observer_error:
            raise ValueError(observer_error)
        result.update(audit(root, rows, plan, result["actual_http"]))
    except (KeyError, TypeError, ValueError) as exc:
        result["reason"] = str(exc)
    (root / "trial.json").write_bytes(canonical(result))
    print(result["status"], result["actual_http"], "/", result["expected_http"], flush=True)
    return int(result["status"] != "complete")


if __name__ == "__main__":
    raise SystemExit(main())
