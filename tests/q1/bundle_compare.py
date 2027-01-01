"""Audit an offline Terminal-Bench pair from its saved lane, wire and grader receipts."""

import base64
import hashlib
from collections import Counter, defaultdict
import csv
import json
from pathlib import Path
from statistics import median

from q1.row_archive import read_rows
from .clock_fields import check_rule, masked, rule_for
from .bundle_gateway import audit
from .file_plan import digest
from .linux_wire import provider_rounds, verify_controls
from .model_delay import timed_calls
from .terminalbench import COMMIT

CONTRACT = "original-first-v1"


def read(path):
    return json.loads(path.read_bytes())


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def kvm_guest_cpu(window):
    """Clocked KVM guest execution across the whole VM during its workload window."""
    if window.get("functional_only") or window.get("boundary_monitor") == "poll":
        return None
    begin = window.get("start") or {}
    end = window.get("end") or {}
    first, last = begin.get("qemu") or {}, end.get("qemu") or {}
    cpus, hz = window.get("expected_cpus"), window.get("host_tick_hz")
    pid = window.get("qemu_pid")
    if not (type(cpus) is int and cpus > 0 and type(hz) is int and hz > 0
            and type(pid) is int and pid > 0 and first.get("pid") == last.get("pid") == pid
            and type(first.get("start_ticks")) is int and first["start_ticks"] == last.get("start_ticks")):
        return None
    fields = ("kvm_guest_ticks", "kvm_sample_before_ns", "kvm_sample_after_ns")
    if not all(type(row.get(k)) is int for row in (first, last) for k in fields):
        return None
    ticks_before, a, b = (first[k] for k in fields)
    ticks_after, c, d = (last[k] for k in fields)
    if ticks_after <= 0 or not 0 <= ticks_before <= ticks_after or not 0 <= a <= b < c <= d:
        return None
    # A reader can be descheduled inside /proc. Qualify this CPU statistic
    # only with tick-resolution endpoints and a physically possible delta.
    tick_ns = (1_000_000_000 + hz - 1) // hz
    cpu_ns = (ticks_after - ticks_before) * 1_000_000_000 // hz
    if max(b - a, d - c) > tick_ns or cpu_ns > cpus * (d - a + tick_ns):
        return None
    return cpu_ns


def original(path, name, sha):
    row = read(path)
    require(row["task"] == name and row["upstream_commit"] == COMMIT
            and row["sha256"] == sha and row["first"]["passed"] is True,
            f"{path}: original first check or answer digest differs")
    return row


def checked_file(path, name, filename, sha):
    """The pinned original checker owns content requirements, including exact answers.

    Bind each first verdict to its own input. Reference equality and the other
    participant's answer are diagnostics, neither is an oracle for this lane.
    """
    require(filename and Path(filename).name == filename and filename not in (".", ".."),
            "invalid submission name")
    record = original(path, name, sha)
    require(record["output"] == filename and not record["first"].get("checker_error")
            and record["recheck"] is None, f"{path}: invalid first verdict")
    submission = path.parent / filename
    require(submission.stat().st_size == record["bytes"] and file_digest(submission) == sha,
            f"{path}: checker input changed")


def file_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def clock_sample(payload, rule):
    # This is the old equivalence subset only. A non-matching clock field
    # provides no masking proof. The intact file still has its own verdict.
    try:
        return masked(payload, rule)
    except (ValueError, KeyError, TypeError, OverflowError):
        return None


def answer(row):
    value = digest(base64.b64decode(row["base64"], validate=True))
    require(value == row["sha256"], "exported bytes differ from the answer digest")
    return value


def native_logical_calls(row, calls, plan):
    """Match real status reads with the CLI before comparing the recorded model turns."""
    expected = verify_controls(row, plan)
    observed = []
    logical = []
    for call in calls:
        if "shell_control" in call:
            require(call["status"] == "complete" and "logical_round" not in call
                    and not any(call["target_ns"]) and call["origin_sha256"] == call["forwarded_sha256"],
                    "native control consumed a logical response or changed in transit")
            observed.append(call["shell_control"])
        else:
            logical.append(call)
    require(Counter(json.dumps(c, sort_keys=True) for c in observed)
            == Counter(json.dumps(c, sort_keys=True) for c in expected),
            "native control wire receipts differ from the session")
    # Older CLI receipts have the completed count only. The wire log still
    # supplies an independent physical count and retains failed attempts.
    requests = row.get("model_requests")
    require(row.get("model_calls") == len(calls) and (requests is None or requests == len(calls)),
            "native physical HTTP count differs")
    return sorted(logical, key=lambda c: c["start_ns"])


def native_delivery(cell, name, i, s, calls, registered, plan):
    """Check the per-session transcript and exported bytes before judging the answer."""
    turns = len(plan["rounds"])
    require(s.get("task") == name and s.get("completed") and len(s.get("file_rounds", [])) == turns,
            f"{cell} lane {i}: incomplete native session")
    raw = native_logical_calls(s, calls, registered)
    require(len(raw) == turns, f"{cell} lane {i}: logical HTTP count differs")
    for j, (record, forwarded) in enumerate(zip(provider_rounds(s["file_rounds"]), raw)):
        expected = dict(logical_round=j, logical_sha256=plan["round_sha256"][j],
                        logical_tokens=max(1, (plan["logical_bytes"][j] + 3) // 4),
                        script_sha256=plan["sha256"], task=name)
        require(type(record.get("logical_round")) is int and type(forwarded.get("logical_round")) is int
                and all(record.get(k) == v == forwarded.get(k) for k, v in expected.items())
                and record["wire_sha256"] == forwarded["forwarded_sha256"] == forwarded["origin_sha256"],
                f"{cell} lane {i} turn {j}: different reply")
    floor = sum(c["target_ns"][-1] for c in raw)
    return floor, answer(s["original_check"])


def compare(gateway, linux, width, round_name="round-1", *, save_reports=True, phase_profile=False):
    trial = read(gateway / "trial.json")
    plans = read(gateway / "logical-plans.json")
    (name,) = plans
    plan = plans[name]
    turns = len(plan["rounds"])
    rows = sorted(trial["rows"], key=lambda r: r["id"])
    require(type(width) is int and width > 0 and turns > 0
            and name == plan["task"] and all(r["task"] == name for r in rows)
            and [r["id"] for r in rows] == list(range(width))
            and trial["status"] == "complete" and trial["replay_status"] == "matched"
            and not trial.get("timing_unavailable")
            and trial["script_sha256"] == plan["sha256"]
            and trial["expected_http"] == width * turns,
            f"{gateway}: incomplete gateway recording")
    guest = audit(gateway, rows, plan, trial["actual_http"], phase_profile=phase_profile)
    if reason := guest.get("timing_unavailable"):
        raise ValueError(f"{gateway}: {reason}")
    archive = gateway / "gateway-outputs.json"
    require(trial["wall_ns"] == guest["wall_ns"] and trial["floor_ns"] == guest["floor_ns"]
            and file_digest(archive) == trial["outputs_sha256"]
            and file_digest(gateway / "delay.jsonl") == trial["delay_sha256"],
            "gateway timing or output binding changed")
    exported = {}
    for event in read_rows(archive):
        lane = event["id"]
        require(type(lane) is int and 0 <= lane < width and lane not in exported, "duplicate or invalid gateway output")
        require({k: v for k, v in event["file"].items() if k != "base64"} == rows[lane]["file"],
                "gateway file metadata changed")
        exported[lane] = answer(event["file"])
    require(set(exported) == set(range(width)), "gateway output lanes differ")
    masked_gateway = {}
    rule = rule_for(name, trial["script_sha256"])
    check_rule(gateway, rule)
    answers = []
    for r in rows:
        sha = exported[r["id"]]
        require(sha == r["answer_sha256"], "gateway delivered a different file")
        path = Path(r["check_record"])
        lane_record = Path("answers") / f'{r["id"]:04d}-{name}' / "check.json"
        # The offline VM mounts each capture at /out/data. Resolve its receipt
        # against the archived arm, including captures from before relative paths.
        require(path in (lane_record, Path("/out/data") / lane_record, gateway / lane_record),
                "wrong gateway checker lane")
        output = Path(r["file"]["path"])
        require(output.parent == Path("app") and r["passed"] is True
                and r.get("session_status", "complete") == "complete"
                and not any(r.get(k) for k in ("delivery_error", "gateway_error", "fixed_divergence", "script_error")),
                "invalid gateway delivery")
        checked_file(gateway / lane_record, name, output.name, sha)
        answers.append(sha)

    series = read(linux / "series.json")
    with (gateway / "delay.jsonl").open() as stream:
        for line in stream:
            request = json.loads(line)
            if "logical_round" in request:
                require((request["mode"], request["seed"]) == (series["mode"], series["seed"]),
                        "different gateway delay or seed")
    registered = read(linux / "logical-plans.json")[name]
    (run,) = [r for r in series["rounds"] if r["directory"] == round_name]
    require(name in series["tasks"] and width in series["sessions"] and not run["warmup"]
            and run["wire_verified"] is True and run["collect_rc"] == run["export_rc"] == 0,
            "unverified Linux recording")
    require(series["bundles"][name]["sha256"] == trial["bundle_sha256"]
            and registered["task"] == name and registered["rounds"] == plan["rounds"]
            and registered["sha256"] == plan["sha256"]
            and registered["round_sha256"] == plan["round_sha256"]
            and registered["logical_bytes"] == plan["logical_bytes"],
            "registered Linux and gateway inputs differ")
    folder = linux / round_name
    with (folder / "sessions.csv").open() as stream:
        checks = defaultdict(dict)
        for s in csv.DictReader(stream):
            key = (int(s["requested"]), s["cli"], s["scheduler"], s["interpreter"], s["batch_task"])
            lane = int(s["session"])
            require(lane not in checks[key], "duplicate Linux checker receipt")
            checks[key][lane] = s
    results = []
    seen = set()
    summary = read(folder / "summary.json")
    for b in summary["batches"]:
        if b["requested"] != width:
            continue
        cfg = (width, b["cli"], b["scheduler"], b["interpreter"], b["task"])
        cell = "-".join(map(str, cfg))
        # Multi-lane summaries carry a batch label. native_delivery checks
        # the registered task on every individual session and model turn.
        require(b["checked"] == width and b["failed"] == 0,
                f"{cell}: incomplete Linux workload")
        require(cfg not in seen and set(checks[cfg]) == set(range(width)), f"{cell}: checker lanes differ")
        seen.add(cfg)
        raw = read(folder / "guest/raw" / (cell + ".json"))
        require(raw["name"] == cell and raw["requested"] == width
                and all(raw[k] == b[k] for k in ("cli", "interpreter", "scheduler", "task")),
                f"{cell}: different Linux batch")
        sessions = sorted(raw["sessions"], key=lambda s: s["session"])
        require([s["session"] for s in sessions] == list(range(width)), f"{cell}: missing lane")
        calls = timed_calls(folder / "guest/cells" / cell, turns * width, save_reports=save_reports)
        trace = defaultdict(list)
        for call in calls:
            if "logical_round" in call:
                require((call["mode"], call["seed"]) == (series["mode"], series["seed"]),
                        "different Linux delay or seed")
            trace[call["session"]].append(call)
        floors = []
        digests = []
        clock_proofs = {}
        for i, s in enumerate(sessions):
            floor, sha = native_delivery(cell, name, i, s, trace.pop(i, []), registered, plan)
            floors.append(floor)
            checked = checks[cfg][i]
            record = Path("checks") / cell / str(i) / "check.json"
            require(checked["task"] == name and checked["answer_sha256"] == sha
                    and checked["first_passed"] == "True" and Path(checked["check_record"]) == record,
                    f"{cell} lane {i}: original check differs")
            filename = s["original_check"]["file"]
            require(rows[i]["file"]["path"] == "app/" + filename, "different delivery declaration")
            checked_file(folder / record, name, filename, sha)
            digests.append(sha)
            if rule and sha != answers[i]:
                data = base64.b64decode(s["original_check"]["base64"], validate=True)
                clock_proofs[i] = clock_sample(data, rule)
        needed = clock_proofs.keys() - masked_gateway.keys()
        if needed:
            for event in read_rows(archive):
                if event["id"] in needed:
                    data = base64.b64decode(event["file"]["base64"], validate=True)
                    masked_gateway[event["id"]] = clock_sample(data, rule)
        proofs = []
        for lane, proof in clock_proofs.items():
            peer = masked_gateway[lane]
            if not peer or not proof or peer["masked_sha256"] != proof["masked_sha256"]:
                continue
            require(peer["raw_sha256"] == answers[lane] and proof["raw_sha256"] == digests[lane],
                    f"{cell} lane {lane}: changed clock proof")
            proofs.append(dict(lane=lane, rule=rule, linux=proof, gateway=peer))
        clock_only = len(proofs)
        require(not trace and max(floors) == guest["floor_ns"], f"{cell}: different model schedule")
        wall, floor = b["window_ns"], guest["floor_ns"]
        require(type(wall) is int and wall > 0 and wall >= floor and wall == raw["guest"]["window_ns"],
                f"{cell}: invalid Linux workload window")
        equal = sum(x == y for x, y in zip(answers, digests))
        resources = {"gateway_phases_ns": guest["gateway_phases_ns"]} if phase_profile else {}
        gw_window = gateway / "process/vcpu-window.json"
        linux_window = folder / "guest/cells" / cell / "host-qemu.json"
        if gw_window.is_file() and linux_window.is_file():
            window = read(gw_window)
            system = read(linux_window)["trials"][cell]
            first, last = window["start"]["qemu"], window["end"]["qemu"]
            require(first["start_ticks"] == last["start_ticks"], "gateway process changed during measurement")
            for field in ("user", "system"):
                ticks = last[field+"_ticks"] - first[field+"_ticks"]
                require(ticks >= 0, "gateway CPU counters moved backwards")
                resources["gateway_host_qemu_"+field+"_ns"] = ticks * 10**9 // window["host_tick_hz"]
                resources["linux_host_qemu_"+field+"_ns"] = system[field+"_ns"]
            resources.update(gateway_peak_rss_bytes=window["peak_rss_bytes"], linux_peak_rss_bytes=system["peak_rss_bytes"])
            guest_cpu = kvm_guest_cpu(window)
            linux_boundary = linux_window.parent / cell / "vcpu-window.json"
            if guest_cpu is not None and linux_boundary.is_file():
                native_window = read(linux_boundary)
                native_cpu = kvm_guest_cpu(native_window)
                if native_cpu is not None:
                    resources.update(gateway_kvm_guest_cpu_ns=guest_cpu, linux_kvm_guest_cpu_ns=native_cpu,
                                     gateway_guest_tick_hz=window["host_tick_hz"],
                                     linux_guest_tick_hz=native_window["host_tick_hz"])
                    if width == 1 and "attachment_ready" in window:
                        ready = window["attachment_ready"]
                        staging = kvm_guest_cpu(dict(window, end=ready))
                        execution = kvm_guest_cpu(dict(window, start=ready))
                        if staging is not None and execution is not None and staging + execution == guest_cpu:
                            resources.update(gateway_attachment_kvm_guest_cpu_ns=staging,
                                             gateway_after_attachment_kvm_guest_cpu_ns=execution,
                                             gateway_attachment_wall_ns=ready["at_ns"] - window["start"]["at_ns"],
                                             gateway_after_attachment_wall_ns=window["end"]["at_ns"] - ready["at_ns"])
        results.append(dict(task=name, width=width, cli=b["cli"], scheduler=b["scheduler"],
                            interpreter=b["interpreter"], source=trial["provider_source"],
                            bundle_sha256=trial["bundle_sha256"], script_sha256=plan["sha256"],
                            commands=turns-1, logical_rounds=turns, gateway_http=trial["actual_http"],
                            linux_http=len(calls), gateway_control_http=guest["control_requests"],
                            linux_control_http=len(calls) - width * turns,
                            guest_first=width, linux_first=width, byte_equal=equal, clock_only=clock_only,
                            comparison=CONTRACT, byte_different=width-equal,
                            other_different=width-equal-clock_only, legacy_match=equal+clock_only == width,
                            **({"clock_fields": proofs} if proofs else {}),
                            delay=series["mode"], gateway_W_ns=guest["wall_ns"], linux_W_ns=wall, F_ns=floor,
                            linux_W_over_F=wall/floor if floor else None, speedup=wall/guest["wall_ns"],
                            wagent_other_over_linux_other=((guest["wall_ns"]-floor)/(wall-floor) if wall>floor else None),
                            gateway_elf=trial["elf_sha256"], linux_revision=series["revision"],
                            round=round_name, **resources))
    require(results and seen == {cfg for cfg in checks if cfg[0] == width},
            f"{folder}: missing or extra {width}-session batch")
    return results


def recheck_pair(root, pair):
    """Rebuild metrics from the graded arms without writing into the capture."""
    saved = pair["metrics"]
    first = saved[0]
    require(pair["comparison"] == CONTRACT and first["round"] == "round-1"
            and pair["task"] == first["task"] and pair["source"] == first["source"],
            "unexpected E1 comparison contract")
    observed = compare(root / "gateway", root / "linux", first["width"], save_reports=False,
                       phase_profile="gateway_phases_ns" in first)
    require(observed == saved, "E1 metrics differ from the original receipts")
    return observed


def fastest(pairs):
    """Choose a single Linux configuration across the same registered replicates (Q366)."""
    groups = defaultdict(list)
    for pair in pairs:
        for row in pair:
            groups[row["cli"], row["scheduler"], row["interpreter"]].append(row)
    require(groups and all(len(v) == len(pairs) for v in groups.values()),
            "Linux configurations differ across pairs")
    config = min(groups, key=lambda k: (median(r["linux_W_ns"] for r in groups[k]), k))
    rows = groups[config]
    floor = rows[0]["F_ns"]
    require(all(r["F_ns"] == floor for r in rows), "model floor differs between replicas")
    linux = median(r["linux_W_ns"] for r in rows)
    wagent = median(r["gateway_W_ns"] for r in rows)
    return dict(task=rows[0]["task"], width=rows[0]["width"], cli=config[0], scheduler=config[1],
                interpreter=config[2], pairs=len(pairs), configurations=len(groups), F_ns=floor,
                linux_W_ns=linux, gateway_W_ns=wagent, linux_W_over_F=linux/floor if floor else None,
                speedup=linux/wagent,
                wagent_other_over_linux_other=(wagent-floor)/(linux-floor) if linux>floor else None)
