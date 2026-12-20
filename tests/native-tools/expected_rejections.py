"""Independent, offline proof of recorded native lookup failures. See REJECTIONS.md."""
from hashlib import sha256
from pathlib import Path

from cases import require
from evidence import delays, digest, native_launch, no_toolbox, read, records, submitted
import receipts
from registration import fingerprint, plans
from rejection_plan import (check_delivery, checked_sha, compile_job, delivery, history, image_digest, inputs,
                            observation, prepare_control, sealed_bundle)
from q1.session_clocks import BATCH_SECONDS


ORIGINAL = ("capture.json", "logical-plans.json", "tool-results.jsonl", "delay.jsonl", "gateway-outputs.json")
CONTROL = ("observed.json", "observed.json.trace")


def bind(bundle, *, bundle_sha256, script_sha256, candidate, path, positive_outputs, routes=None):
    """Before dispatch, compile and externally pin the returned private JSON with fingerprint()."""
    for key in ("agentos_sha", "wagent_sha"):
        checked_sha(candidate[key], 40)
    for key in ("elf_sha256", "multiboot_sha256"):
        checked_sha(candidate[key])
    require(type(candidate["width"]) is int and candidate["width"] in (1, 16, 128)
            and candidate["cpus"] and len(set(candidate["cpus"])) == len(candidate["cpus"])
            and all(type(c) is int and c >= 0 for c in candidate["cpus"])
            and type(candidate["memory_mib"]) is int and candidate["memory_mib"] > 0
            and type(candidate["seed"]) is int and candidate["delay"] in ("none", "uniform"),
            "invalid candidate settings")
    require(all(p.startswith("/") and ".." not in p.split("/") and str(Path(p)) == p for p in path.split(":")),
            "unknown original search path")
    routes = routes or {}
    require(set(routes.values()) <= {"core", "language", "build", "data"}, "invalid native route")
    pack, script = sealed_bundle(bundle, bundle_sha256, script_sha256)
    blobs = bundle/"blobs"
    # Model-I/O batches use the gateway's own default, unlike standalone pairs.
    plan = plans(pack, blobs, default_seconds=BATCH_SECONDS)["native"]
    sent = inputs(pack, script_sha256, bundle_sha256, path)
    results = history(script)
    modes = dict(pack["layout"]["files"])
    jobs, controls = {}, {}
    for i, (turn, group) in enumerate(zip(script["rounds"], plan["guest"], strict=True)):
        ops = [op for op in turn["operations"] if op["tool"] not in ("message", "complete", "declare_delivery")]
        calls = [(j, call) for j, call in enumerate(group) if call[0] != "work.declare_delivery"]
        for op, (j, (tool, args)) in zip(ops, calls, strict=True):
            key = f"{i}/{j}"
            require(tool == "native_run" and args[2] == "once" and op["tool"] in ("exec_command", "view_image")
                    and key not in plan.get("pre_spawn_rejections", {}), "unbound operation")
            outer = receipts.registered_exit(plan, key)
            original = results[op["call_id"]]
            output = None if key in plan.get("image_observations", {}) else observation(original, outer)
            events, denial, direct = compile_job(pack, blobs, args[0], outer, output, routes, modes)
            output_sha = image_digest(original) if output is None else sha256(output.encode()).hexdigest()
            if denial:
                require(key in positive_outputs and positive_outputs[key] != output_sha,
                        "missing or indistinguishable positive oracle")
                controls[key] = prepare_control(denial, direct[denial["id"]], pack, blobs, args, sent, routes,
                                                positive_outputs[key])
            jobs[key] = dict(call_sha256=fingerprint(op["call_id"]), history_sha256=fingerprint(original),
                             output_sha256=output_sha, events=events, rejection=denial)
    require(controls and positive_outputs.keys() == controls.keys(), "missing or extra historical negative")
    plan_sha = fingerprint(plan)
    return dict(candidate=dict(candidate), bundle_sha256=bundle_sha256, script_sha256=script_sha256,
                batch_s=pack.get("replay_budget", {}).get("total_s", BATCH_SECONDS),
                task=pack["task"], plan_sha256=plan_sha, delivery=delivery(pack, script, plan, modes, blobs),
                input_sha256=fingerprint(dict(sent, plan_sha256=plan_sha)), jobs=jobs, controls=controls)


def _arm(bound, pin, role, arm, used):
    """Cross-check the collector's independent launch/input seal against actual artifacts."""
    folder, seal = arm
    root = Path(folder).resolve(strict=True)
    candidate = bound["candidate"]
    original = role == "original"
    spec = bound if original else bound["controls"][role]
    receipts.retry_free(seal)
    require(seal["role"] == role and seal["binding_sha256"] == pin and seal["input_sha256"] == spec["input_sha256"]
            and all(seal[k] == candidate[k] for k in ("agentos_sha", "wagent_sha"))
            and type(seal["timed"]) is bool and (original or not seal["timed"]),
            "wrong role, input, timing or candidate")
    require(isinstance(seal["run_id"], str) and seal["run_id"] and seal["run_id"] not in used["runs"]
            and not any(root.is_relative_to(p) or p.is_relative_to(root) for p in used["roots"]),
            "overlapping control and original")
    used["roots"].add(root)
    used["runs"].add(seal["run_id"])
    forbidden = CONTROL if original else (*ORIGINAL, "trial.json", "answers")
    require(not any((root/f).exists() for f in forbidden), "mixed capture roles")
    files = ORIGINAL if original else CONTROL
    for name in (*files, "native-launch.json"):
        path = root/name
        require(path.is_file() and not path.is_symlink() and digest(path) == seal["stages"][name],
                "unsealed or altered " + name)
        stat = path.stat()
        node = stat.st_dev, stat.st_ino
        require(node not in used["files"], "shared evidence file")
        used["files"].add(node)
    boot = read(root/"native-launch.json")
    receipts.retry_free(boot)
    native_launch(boot, candidate["cpus"], candidate["memory_mib"], candidate["elf_sha256"])
    require(boot["multiboot_sha256"] == candidate["multiboot_sha256"], "different boot image")
    no_toolbox(boot, seal)
    return root


def _control(root, spec, tickets):
    """One independent native_run, including its raw serial call, tree and completion."""
    result, = read(root/"observed.json")
    receipts.retry_free(result)
    require(result["tool"] == "native_run" and type(result["turn"]) is type(result["call"]) is int
            and result["turn"] == result["call"] == 0, "positive tool or coordinate substituted")
    job = result["result"]
    receipts.retry_free(job)
    receipts.identity(job, True)
    require(job["activity"] not in tickets and job["state"] == "completed" and not job.get("error_class")
            and type(job["exit_code"]) is int and job["exit_code"] == job["offset"] == 0
            and job["truncated"] is False and sha256(receipts.payload(job)).hexdigest() == spec["output_sha256"],
            "positive result mismatched or reused")
    tickets.add(job["activity"])
    stream = []
    for e in records(root/"observed.json.trace"):
        receipts.retry_free(e)
        if e["kind"] in ("tool-call", "tool", "native-dispatch"):
            stream.append(e)
        else:
            require(e["kind"] in ("model", "model-usage", "timing", "mechanisms", "inspection", "handoff",
                                  "reply", "task-mechanisms") and "tool" not in e, "extra control event")
    start, tree, end = stream
    require(start["kind"] == "tool-call" and tree["kind"] == "native-dispatch" and end["kind"] == "tool"
            and start["tool"] == end["tool"] == "native_run"
            and start["input"] and start["input"] == end["input"]
            and start["message"] and start["message"] == end["message"]
            and start["arguments"] == receipts.argument_shape(spec["args"])
            and end["state"] == "completed" and end["truncated"] is False and end["exit_code"] == 0
            and end.get("native_activity", job["activity"]) == job["activity"]
            and end.get("native_coordinate", [0, 0]) == [0, 0]
            and tree["complete"] is True and tree["activity"] == job["activity"]
            and tree["command_sha256"] == sha256(spec["args"][0].encode()).hexdigest()
            and not any(k in tree for k in ("control_number", "child_pid", "child_pids", "detached")),
            "incomplete or substituted positive call")
    receipts.check_completion(end, {}, "")
    receipts.call_tree(tree["events"])
    require(fingerprint(tree["events"]) == fingerprint(spec["events"]), "positive subtree changed")
    return job["activity"]


def _original(root, bound, differences=None):
    candidate = bound["candidate"]
    cap = read(root/"capture.json")
    receipts.retry_free(cap)
    no_toolbox(cap)
    (task, plan), = read(root/"logical-plans.json").items()
    rows = cap["rows"]
    require(task == bound["task"] and fingerprint(plan) == bound["plan_sha256"]
            and plan["execution"] == cap["execution"] == "native-tools"
            and cap["status"] == "collected" and cap["collection_status"] == "recorded"
            and cap["replay_status"] == "matched" and not cap.get("native_evidence_error")
            and cap["time_limits"]["batch_s"] == bound["batch_s"] and cap["time_limits"]["session_s"] is None
            and cap["model_timeout_ms"] == bound["batch_s"] * 1000
            and not cap["toolbox_sha256"]
            and cap["bundle_sha256"] == bound["bundle_sha256"] and cap["script_sha256"] == bound["script_sha256"]
            and cap["elf_sha256"] == candidate["elf_sha256"] and cap["guest_memory_mib"] == candidate["memory_mib"]
            and cap["cpu_topology"] == dict(allowed_host_cpus=candidate["cpus"], guest_vcpus=len(candidate["cpus"]))
            and cap["launch_sha256"] == digest(root/"native-launch.json")
            and cap["delay_sha256"] == digest(root/"delay.jsonl")
            and cap["outputs_sha256"] == digest(root/"gateway-outputs.json"), "capture identity or route")
    require(len(rows) == candidate["width"] and [r["id"] for r in rows] == list(range(len(rows)))
            and all(type(r["id"]) is int for r in rows) and len({r["file"]["input"] for r in rows}) == len(rows),
            "missing or duplicate lane")
    replies, samples, _, inner, actual = receipts._pages(root, rows, plan, True, records,
                                                       expected=bound["jobs"], differences=differences)
    expected = len(rows)*len(plan["rounds"])
    require(actual == cap["actual_http"] and cap["expected_http"] == expected
            and actual == expected + cap["control_requests"] and all(i["state"] == "matched-tree" for i in inner),
            "missing dispatch or unexpected request")
    delays(samples, plan, candidate["delay"], candidate["seed"])
    tickets, details, mismatches = set(), [], []
    executed = propagated = 0
    for lane, (row, event) in enumerate(zip(rows, read(root/"gateway-outputs.json"), strict=True)):
        receipts.retry_free(row)
        receipts.retry_free(event)
        raw = submitted(event, row, task, lane)
        check_delivery(raw, event["file"], bound["delivery"])
        require(row["session_status"] == "complete"
                and not any(row.get(k) for k in ("gateway_error", "fixed_divergence", "delivery_error", "script_error"))
                and event["message"] == row["message"] and event["reply"] == row["reply"]
                and row["file"]["input"] and row["file"]["input"] == row["mechanisms"]["input"],
                "changed or incomplete delivery")
        for job in row["mechanisms"]["tool_audit"]["native_dispatch"]["jobs"]:
            i, j = job["coordinate"]
            key = f"{i}/{j}"
            spec = bound["jobs"][key]
            tickets.add(job["activity"])
            status, _, output = replies[lane, i, j]
            require(status == spec["events"][-1]["status"], f"historical exit differs at {key}")
            if output != spec["output_sha256"]:
                mismatches.append(dict(lane=lane, coordinate=key, expected=spec["output_sha256"], actual=output))
            # The shared parser compared the entire ordered stack. Only the
            # implemented entries are executions. A propagated shell is neither.
            executed += sum(e["kind"] == "enter" and e["implemented"] for e in job["events"])
            propagated += int(not job["events"][0]["implemented"])
            if spec["rejection"]:
                details.append(dict(spec["rejection"], lane=lane, coordinate=key, activity=job["activity"],
                                    call_sha256=spec["call_sha256"], history_sha256=spec["history_sha256"],
                                    command_sha256=job["command_sha256"], output_sha256=output))
    require(len(details) == len(rows)*len(bound["controls"]) and
            sum(i["entries"] for i in inner) == executed + propagated + len(details), "unaccounted invocation")
    return tickets, executed, propagated, details, mismatches


def verify(bound, *, pin, bundle, original, controls):
    """Consume closed artifacts only. Never change a strict, score or timing verdict."""
    return _review(bound, pin=pin, bundle=bundle, original=original, controls=controls)[0]


def _review(bound, *, pin, bundle, original, controls, collect=False):
    # Only release divergent payloads once every independent control passed.
    differences = {} if collect else None
    result = dict(state="blocked", binding_sha256=pin, executed=0, rejected=0, propagated=0,
                  unverified=None, details=[], performance_eligible=False)
    try:
        require(fingerprint(bound) == checked_sha(pin), "pre-run binding changed")
        result.update(candidate=bound["candidate"], bundle_sha256=bound["bundle_sha256"],
                      script_sha256=bound["script_sha256"])
        result["expected"] = [dict(job["rejection"], coordinate=key, call_sha256=job["call_sha256"])
                              for key, job in bound["jobs"].items() if job["rejection"]]
        result["unverified"] = bound["candidate"]["width"] * sum(
            e["kind"] == "enter" for job in bound["jobs"].values() for e in job["events"])
        # Read after both runs. A control must not have touched the source.
        sealed_bundle(bundle, bound["bundle_sha256"], bound["script_sha256"])
        used = dict(roots={bundle.resolve(strict=True)}, runs=set(), files=set())
        root = _arm(bound, pin, "original", original, used)
        tickets, executed, propagated, details, mismatches = _original(root, bound, differences)
        result.update(details=details, output_mismatches=mismatches, observed_implemented=executed)
        require(controls.keys() == bound["controls"].keys(), "missing or extra positive control")
        positives = {}
        for key, spec in bound["controls"].items():
            folder = _arm(bound, pin, key, controls[key], used)
            positives[key] = _control(folder, spec, tickets)
        for detail in details:
            detail["control_activity"] = positives[detail["coordinate"]]
        if mismatches:
            result["error"] = "historical command output differs"
            return result, differences
        result.update(state="expected-rejection-verified", executed=executed, rejected=len(details),
                      propagated=propagated, unverified=0)
    except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError) as exc:
        result["error"] = str(exc) if type(exc) is ValueError else type(exc).__name__
    return result, None
