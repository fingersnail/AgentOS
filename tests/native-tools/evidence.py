"""Fail closed on missing, reordered, substituted or truncated evidence."""
from collections import Counter
from hashlib import sha256
import json

from cases import require


FLOW = {"work.compute", "work.run_file"}
WORKSPACE = {"work.declare_delivery", "file_write"}
NATIVE = FLOW | WORKSPACE | {"native_run"}
ORIGINAL = FLOW | WORKSPACE | {"shell_run", "shell_output", "shell_cancel"}
CATEGORIES = ("stream", "library", "mixed", "fallback", "workspace", "unidentified")


def digest(path):
    h = sha256()
    with path.open("rb") as stream:
        for part in iter(lambda: stream.read(1 << 20), b""):
            h.update(part)
    return h.hexdigest()


def read(path):
    return json.loads(path.read_bytes())


def records(path):
    with path.open() as data:
        for line in data:
            yield json.loads(line)


def category(names):
    names = set(names)
    if names & {"shell_run", "shell_output", "shell_cancel", "linux.run", "linux.mount_tools"}:
        return "fallback"
    if not names or names - NATIVE:
        return "unidentified"
    if "native_run" in names:
        return "mixed" if names & FLOW else "library"
    return "stream" if names & FLOW else "workspace"


def failure_route(directory):
    """Preserve an observed or attempted fallback even if it prevented a grade."""
    for name in ("capture.json", "trial.json", "logical-plans.json"):
        try:
            data = read(directory / name)
            if name == "logical-plans.json":
                tools = [t for plan in data.values() for calls in plan["guest"] for t, _ in calls]
            else:
                if data.get("toolbox_sha256"):
                    return "fallback"
                tools = [e.get("tool") for row in data["rows"]
                         for events in row.get("mechanisms", {}).get("tool_audit", {}).get("inputs", [])
                         for e in events]
            if any(isinstance(t, str) and t.startswith(("linux.", "shell_")) for t in tools):
                return "fallback"
        except (OSError, ValueError, KeyError, AttributeError, TypeError):
            continue
    return "unidentified"


def validate_plan(plan, script, pack, cwd, outputs=None):
    require(plan.get("execution") == "native-tools", "missing native execution marker")
    require(plan["sha256"] == script["script_sha256"] and
            len(script["rounds"]) == len(plan["guest"]) == len(plan["rounds"]), "script identity")
    sessions = []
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
        actual = [(name, args) for name, args in calls if name != "work.declare_delivery"]
        require(len(ops) == len(actual), f"round {i}: dropped or extra operation")
        for op, (name, args) in zip(ops, actual):
            require(name in NATIVE, f"round {i}: disallowed execution route")
            fields = op["arguments"]
            if op["tool"] == "write_file":
                require(name == "file_write" and args == [fields["path"], fields["text"]],
                        f"round {i}: substituted write")
            elif op["tool"] != "exec_command":
                raise ValueError(f"round {i}: unsupported interactive or image operation")
            elif step.get("kind") == "compute":
                require(name == "work.run_file" and len(args) == 4 and args[:2] == [step["name"], step["program"]]
                        and args[-1] == step["capacity"] and step["logical_sha256"] == turn["logical_sha256"],
                        f"round {i}: substituted stream")
            else:
                require(name == "native_run" and len(args) == 5 and
                        args[:2] == [fields["cmd"], fields.get("workdir") or cwd] and
                        all(type(v) is int and v > 0 for v in args[3:]),
                        f"round {i}: command, directory or deadline changed")
                sessions.append(args[2])
    expected = ["once"] * len(sessions)
    if pack["provider_source"] == "reference_solution" and len(sessions) > 1:
        expected = ["start", *(["resume"] * (len(sessions)-2)), "end"]
    require(sessions == expected, "session state lost between calls")


def observed(row, plan, native):
    audit = row["mechanisms"]["tool_audit"]
    require(audit["serial_complete"] is True, "incomplete serial evidence")
    starts, ends = [], []
    for sequence in audit["inputs"]:
        for event in sequence:
            if event["kind"] == "request":
                continue
            name = event.get("tool")
            require(name in (NATIVE if native else ORIGINAL), "unknown, Linux or external tool event")
            if event["kind"] == "tool-call":
                starts.append(name)
            else:
                require(event["kind"] == "tool" and event["success"] is True, "failed tool event")
                ends.append(name)
    planned = [name for calls in plan["guest"] for name, _ in calls]
    require(starts == ends == planned and bool(ends), "tool calls differ from ordered serial results or plan")
    return ends


def replies(root, rows, plan):
    """The gateway may resend the same history. Match full replies by lane and coordinate."""
    wanted = {}
    for lane, row in enumerate(rows):
        for i, calls in enumerate(plan["guest"]):
            for j, (name, _) in enumerate(calls):
                if name in ("shell_run", "native_run"):
                    wanted[f"file_{row['message'][8:]}_{i}_{j}"] = (lane, i, j)
    found = {}
    for item in records(root / "tool-results.jsonl"):
        coord = wanted.get(item["call"])
        if coord is None:
            continue
        value = item["result"].encode()
        require(item["result_bytes"] == len(value) and sha256(value).hexdigest() == item["result_sha256"],
                f"{coord}: tool content digest")
        job = json.loads(value)
        output = bytes(job["bytes"]) if "bytes" in job else job["text"].encode()
        require(job["state"] == "completed" and type(job["exit_code"]) is int and job["offset"] == 0
                and job["stream"] == "stdout+stderr" and job["truncated"] is False
                and job["next_offset"] == job["total_bytes"] == len(output), f"{coord}: incomplete output")
        result = (job["exit_code"], len(output), sha256(output).hexdigest())
        require(found.setdefault(coord, result) == result, f"{coord}: conflicting replies")
    require(len(found) == len(wanted), "missing per-command evidence")
    return found


def delays(root, rows, plan, delay, seed):
    lanes = {row["message"]: i for i, row in enumerate(rows)}
    require(len(lanes) == len(rows), "duplicate lane")
    samples = {}
    for event in records(root / "delay.jsonl"):
        if "shell_control" in event:
            raise ValueError("paged or asynchronous response needs separate evidence")
        i = event["logical_round"]
        key = (lanes[event["message"]], i)
        require(key not in samples and 0 <= i < len(plan["rounds"]) and event["status"] == "complete"
                and event["logical_sha256"] == plan["round_sha256"][i] and event["mode"] == delay
                and event["seed"] == seed, f"{key}: delay, seed or sequence")
        samples[key] = (event["logical_sha256"], event["draw"], event["target_ns"][-1])
    require(len(samples) == len(rows)*len(plan["rounds"]), "incomplete delay evidence")
    return samples


def review(root, native, settings):
    trial = read(root / "trial.json")
    capture = read(root / "capture.json")
    boot = read(root / "launch.json")
    usage = read(root / "process/usage.json")
    plans = read(root / "logical-plans.json")
    require(len(plans) == 1, "expected one plan")
    plan, = plans.values()
    rows = trial["rows"]
    require(trial["status"] == "complete" and not trial.get("observer_error")
            and capture["status"] == "collected"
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
        require(plan["execution"] == "native-tools" and not trial["toolbox_sha256"] and
                boot["drives"] == ["d0", "d1"] and boot["boot_files"] == 0, "Linux toolbox or disk present")
    else:
        require(plan.get("execution") != "native-tools", "missing original arm")
    calls, kinds = Counter(), Counter()
    for row in rows:
        require(row.get("passed") is True and row.get("original_checker_passed", True) is True
                and row.get("answer_sha256") and row["answer_sha256"] == row["file"]["sha256"]
                and row.get("session_status", "complete") == "complete"
                and not any(row.get(k) for k in ("gateway_error", "fixed_divergence", "delivery_error", "script_error")),
                "missing delivery or failed original checker")
        names = observed(row, plan, native)
        calls.update(names)
        kinds[category(names)] += 1
    require(all(type(usage[k]) is int and usage[k] >= 0 for k in
                ("user_ns", "system_ns", "wall_ns", "peak_rss_bytes")), "invalid resource receipt")
    metrics = dict(cpu_ns=usage["user_ns"]+usage["system_ns"], wall_ns=usage["wall_ns"],
                   peak_rss_bytes=usage["peak_rss_bytes"])
    require(all(metrics.values()), "missing QEMU measurement")
    return (dict(**metrics, calls=calls, lanes={k: kinds[k] for k in CATEGORIES},
                 plan_sha256=digest(root / "logical-plans.json"), replies_sha256=digest(root / "tool-results.jsonl")),
            [r["answer_sha256"] for r in rows], replies(root, rows, plan),
            delays(root, rows, plan, settings["delay"], settings["seed"]))


def compare(original, native, script):
    left, delivered, replies_a, delays_a = original
    right, output, replies_b, delays_b = native
    require(delivered == output, "delivery bytes differ")
    require(delays_a == delays_b, "logical rounds, delay targets or draws differ")
    # Snapshot writes in the old adapter may be printf redirections. They are checked
    # by the delivery and checker, not counted as successfully ported shell commands.
    for coord in set(replies_a) | set(replies_b):
        _, i, _ = coord
        if any(op["tool"] == "exec_command" for op in script["rounds"][i]["operations"]):
            require(coord in replies_a and replies_a[coord] == replies_b.get(coord),
                    f"{coord}: command status, length or output differs")
    return dict(original=left, native=right, command_pairs=len(replies_a.keys() & replies_b.keys()))
