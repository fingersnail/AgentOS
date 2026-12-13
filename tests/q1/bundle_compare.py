"""Audit an offline Terminal-Bench pair from its saved lane, wire and grader receipts."""

import base64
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
    require([r["id"] for r in rows] == list(range(width))
            and trial["script_sha256"] == plan["sha256"]
            and trial["expected_http"] == width * turns,
            f"{gateway}: incomplete gateway recording")
    guest = audit(gateway, rows, plan, trial["actual_http"], phase_profile=phase_profile)
    if reason := guest.get("timing_unavailable"):
        raise ValueError(f"{gateway}: {reason}")
    archive = gateway / "gateway-outputs.json"
    exported = {}
    for event in read_rows(archive):
        lane = event["id"]
        require(lane not in exported, "duplicate gateway output")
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
        if path in (lane_record, Path("/out/data") / lane_record):
            path = gateway / lane_record
        original(path, name, sha)
        answers.append(sha)

    series = read(linux / "series.json")
    registered = read(linux / "logical-plans.json")[name]
    require(series["bundles"][name]["sha256"] == trial["bundle_sha256"]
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
    summary = read(folder / "summary.json")
    for b in summary["batches"]:
        if b["requested"] != width:
            continue
        cfg = (width, b["cli"], b["scheduler"], b["interpreter"], b["task"])
        cell = "-".join(map(str, cfg))
        sessions = sorted(read(folder / "guest/raw" / (cell + ".json"))["sessions"],
                          key=lambda s: s["session"])
        require([s["session"] for s in sessions] == list(range(width)), f"{cell}: missing lane")
        calls = timed_calls(folder / "guest/cells" / cell, turns * width, save_reports=save_reports)
        trace = defaultdict(list)
        for call in calls:
            trace[call["session"]].append(call)
        floors = []
        digests = []
        clock_proofs = {}
        for i, s in enumerate(sessions):
            floor, sha = native_delivery(cell, name, i, s, trace.pop(i, []), registered, plan)
            floors.append(floor)
            checked = checks[cfg][i]
            require(checked["answer_sha256"] == sha and checked["first_passed"] == "True",
                    f"{cell} lane {i}: original check differs")
            original(folder / checked["check_record"], name, sha)
            digests.append(sha)
            if rule and sha != answers[i]:
                data = base64.b64decode(s["original_check"]["base64"], validate=True)
                clock_proofs[i] = masked(data, rule)
        needed = clock_proofs.keys() - masked_gateway.keys()
        if needed:
            for event in read_rows(archive):
                if event["id"] in needed:
                    data = base64.b64decode(event["file"]["base64"], validate=True)
                    masked_gateway[event["id"]] = masked(data, rule)
        proofs = []
        for lane, proof in clock_proofs.items():
            peer = masked_gateway[lane]
            require(peer["raw_sha256"] == answers[lane] and proof["raw_sha256"] == digests[lane]
                    and peer["masked_sha256"] == proof["masked_sha256"],
                    f"{cell} lane {lane}: differs outside the registered clock field")
            proofs.append(dict(lane=lane, rule=rule, linux=proof, gateway=peer))
        clock_only = len(proofs)
        require(not trace and max(floors) == guest["floor_ns"], f"{cell}: different model schedule")
        wall, floor = b["window_ns"], guest["floor_ns"]
        require(wall > 0 and wall >= floor, f"{cell}: invalid Linux workload window")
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
        if not rule and name != "openssl-selfsigned-cert":
            require(equal == width, f"{cell}: {width-equal} different deterministic artifacts")
        results.append(dict(task=name, width=width, cli=b["cli"], scheduler=b["scheduler"],
                            interpreter=b["interpreter"], source=trial["provider_source"],
                            bundle_sha256=trial["bundle_sha256"], script_sha256=plan["sha256"],
                            commands=turns-1, logical_rounds=turns, gateway_http=trial["actual_http"],
                            linux_http=len(calls), gateway_control_http=guest["control_requests"],
                            linux_control_http=len(calls) - width * turns,
                            guest_first=width, linux_first=width, byte_equal=equal, clock_only=clock_only,
                            **({"clock_fields": proofs} if proofs else {}),
                            delay=series["mode"], gateway_W_ns=guest["wall_ns"], linux_W_ns=wall, F_ns=floor,
                            linux_W_over_F=wall/floor if floor else None, speedup=wall/guest["wall_ns"],
                            wagent_other_over_linux_other=((guest["wall_ns"]-floor)/(wall-floor) if wall>floor else None),
                            gateway_elf=trial["elf_sha256"], linux_revision=series["revision"],
                            round=round_name, **resources))
    require(results, f"{folder}: no {width}-session batch")
    return results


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
