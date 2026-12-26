"""Read-only review of one online campaign snapshot, including incomplete attempts.

Run with PYTHONPATH=tests:tests/campaigns/rebuttal:tools, passing a campaign and new output
directory. No checker, model, capture or queue operation is performed.
"""

import argparse
import csv
import hashlib
import io
import json
import re
import sys
import time
import zipfile
from collections import Counter, defaultdict, deque
from pathlib import Path
from tempfile import TemporaryDirectory

from .export import linux_guest_oom, replay_guest_oom
from .replay_events import expired_read, lines
from .replay_work import Seal, digest


def require(condition, why):
    if not condition:
        raise ValueError(why)


def read(path):
    return json.loads(path.read_bytes())


def verified(path, sha):
    require(path.is_file() and digest(path) == sha, f"Evidence changed: {path}")
    return path


def table(path, sha):
    raw = path.read_bytes()
    require(hashlib.sha256(raw).hexdigest() == sha, f"Table changed: {path}")
    return list(csv.DictReader(io.StringIO(raw.decode())))


def grouped(items, key="run_id"):
    result = defaultdict(list)
    for row in items:
        result[row[key]].append(row)
    return result


def save(path, rows):
    if not rows:
        return
    with path.open("x", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)


def partial_checks(path, samples=None):
    # Read entries in memory. Do not extract guest-provided paths.
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        checks = json.loads(archive.read("manifest.json"))["checks"]
        require(
            len(names) == len(checks) + 1 and set(names) == {*checks, "manifest.json"},
            "Partial archive membership differs",
        )
        for name, checksum in checks.items():
            match = re.fullmatch(
                r"checker-capture-[^/]+/data/(answers/[^/]+|round-\d+/checks/[^/]+/\d+)/check.json", name
            )
            require(match and ".." not in Path(name).parts, "Unexpected partial check path")
            if samples is not None:
                boundary = samples.get("checker-workspace/" + name)
                require(boundary and boundary[0] == archive.getinfo(name).file_size, "Private sample differs")
            raw = archive.read(name)
            require(hashlib.sha256(raw).hexdigest() == checksum, "Partial check changed")
            doc = json.loads(raw)
            require(
                isinstance(doc.get("first"), dict) and type(doc["first"].get("passed")) is bool,
                "Incomplete archived verdict",
            )
            yield match[1], checksum, doc


def checks(folder, receipt):
    # A verdict copied back after the last private sample must count only once.
    evidence = receipt["evidence"]
    results = {}
    for name, stamp in evidence.items():
        if not name.endswith("/check.json"):
            continue
        path = (folder / name).resolve(strict=True)
        require(path.is_relative_to(folder.resolve()), "Outside grade directory")
        key = re.sub(r"^data/(linux/|gateway/)?", "", name.removesuffix("/check.json"))
        require(key not in results, "Duplicate check")
        results[key] = stamp, read(verified(path, stamp))
    signed = len(results)
    partial = "grade-partial-checks.zip"
    if partial in evidence:
        for key, stamp, doc in partial_checks(verified(folder / partial, evidence[partial])):
            require(key not in results or stamp == results[key][0], "Conflicting copies of one check")
            results[key] = stamp, doc
    return dict(direct=signed, private_only=len(results) - signed, **tally(results))


def tally(results):
    counts = Counter()
    failed = Counter()
    for _, doc in results.values():
        for stage in ("first", "recheck"):
            check = doc.get(stage)
            if check is not None and type(check.get("passed")) is bool:
                counts[stage + ("_pass" if check["passed"] else "_fail")] += 1
                if stage == "first" and not check["passed"]:
                    failed.update(check.get("failed_checks") or [])
    return {
        "first_pass": counts["first_pass"],
        "first_fail": counts["first_fail"],
        "recheck_pass": counts["recheck_pass"],
        "recheck_fail": counts["recheck_fail"],
        "failed_tests": json.dumps(failed, sort_keys=True),
    }


def observed_checks(report, rid, stamp, revision):
    # This earlier observer recorded revisions of the same file. Count the
    # last version per path separately from the receipt, never add the two.
    index = report / "retests" / (rid + "-preserved-original-checks.json")
    if not index.is_file():
        return {}
    record = read(index)
    require(
        (record["run_id"], record["capture_seal_sha256"], record["grading_commit"]) == (rid, stamp, revision),
        "Observer belongs to another attempt",
    )
    log = verified(Path(record["observations"]), record["observations_sha256"])
    results = {}
    for line in log.read_bytes().splitlines():
        entry = json.loads(line)
        checksum = entry["object"]
        require(re.fullmatch("[0-9a-f]{64}", checksum), "Invalid observer object")
        doc = read(verified(Path(record["objects"]) / checksum, checksum))
        results[entry["path"]] = checksum, doc
    measured = tally(results)
    for field, names in (
        ("first", ("first_pass", "first_fail")),
        ("first_passed", ("first_pass",)),
        ("rechecked", ("recheck_pass", "recheck_fail")),
        ("recheck_passed", ("recheck_pass",)),
    ):
        require(
            sum(measured[n] for n in names) == sum(x.get(field, 0) for x in record["observed"].values()),
            "Observer count differs",
        )
    return dict(**measured, index_sha256=digest(index), log_sha256=digest(log))


def grade_arm(folder, rid, attempt, width):
    path = folder / "receipt.json"
    receipt = read(path)
    require(
        (receipt["adapter_commit"], receipt["kernel_commit"], receipt["key"], receipt["side"])
        == (attempt["grade_sha"], attempt["kernel_sha"], attempt["cell"], folder.name),
        "Grade provenance",
    )
    evidence = receipt["evidence"]
    result = checks(folder, receipt)
    expected = width * (9 if attempt["exp"] == "E1" else 1)
    unknown = expected - result["first_pass"] - result["first_fail"]
    require(unknown >= 0, "More first verdicts than deliveries")
    stall = folder / "grade-stall.json"
    diag = {}
    stamp = ""
    if stall.exists():
        stamp = digest(stall)
        require(evidence.get(stall.name, stamp) == stamp, "Stall log changed")
        diag = read(stall)
    reason = receipt.get("collector_error") or ""
    if receipt["exit_code"] == 124:
        reason = diag.get("cause") or reason or "timeout (stage unknown)"
    # A watchdog file sample is not a verdict, especially in older exports.
    sampled = sum(
        k.startswith("checker-workspace/") and k.endswith("/check.json") for k in diag.get("files", {})
    )
    archive = folder / "grade-partial-checks.zip"
    legacy = {}
    if archive.exists() and archive.name not in evidence:
        # In older deployments the archive was adjacent to, but not hashed
        # by, the receipt. Its manifest is internal evidence only.
        require(receipt["exit_code"] == 124 and sampled, "Unattributed checker archive")
        private = {}
        for key, checksum, doc in partial_checks(archive, diag["files"]):
            require(key not in private, "Duplicate private check")
            private[key] = checksum, doc
        legacy = dict(**tally(private), sha256=digest(archive))
    return dict(
        run_id=rid,
        arm=folder.name,
        legacy_observation=json.dumps(legacy, sort_keys=True),
        grade_sha=attempt["grade_sha"],
        exit_code=receipt["exit_code"],
        reason=reason,
        expected=expected,
        **result,
        unknown=unknown,
        sampled_private=sampled,
        elapsed_s=diag.get("elapsed_s", ""),
        archive_bound="grade-partial-checks.zip" in evidence,
        stall_bound=stall.name in evidence,
        stall_sha256=stamp,
        receipt_sha256=digest(path),
        receipt=str(path),
    )


def regrade_arms(report, rid, stamp, attempt, width):
    """Link independent checks of the same receipt without replacing its original outcome."""
    for path in sorted((report / "retests").glob(rid + "-grade-*.json")):
        registration = read(path)
        if registration.get("grade_only") is not True:
            continue
        revision = registration["grade_commit"]
        target = registration["grade_run"]
        require(
            (registration["source_run"], registration["capture_seal_sha256"], registration["kernel_commit"])
            == (rid, stamp, attempt["kernel_sha"]),
            "Independent check not bound to original capture",
        )
        cell = Path(registration["grade_cell"])
        require(
            target.startswith(rid + "-grade-")
            and "/" not in target
            and cell == report.parent.parent / target / attempt["exp"] / attempt["cell"],
            "Unexpected regrade path",
        )
        phase = read(cell / "phase.json")
        if phase["grading"] not in ("complete", "failed"):
            continue
        copy_seal = phase["seal_sha256"]
        Seal(cell, copy_seal)
        score = cell / "score-attempts" / str(phase["attempt"]) / "cell"
        require((cell / "current").resolve() == score, "Independent score attempt changed")
        observed = observed_checks(report, target, copy_seal, revision)
        for receipt in sorted(score.glob("*/receipt.json")):
            result = grade_arm(receipt.parent, target, dict(attempt, grade_sha=revision), width)
            yield dict(
                result,
                source_run=rid,
                original_seal=stamp,
                review_seal=copy_seal,
                registration_sha256=digest(path),
                independent_observer=json.dumps(observed, sort_keys=True),
            )


def join_wire(events, provider):
    # Connection ids are local to the recorder. Start time and the hash of
    # the actual HTTP body distinguish reconnects with identical prompts.
    calls = grouped(provider, "session")
    result = []
    for lane, group in grouped(events, "session").items():
        pending = defaultdict(deque)
        for call in sorted(calls[lane], key=lambda c: c["start_ns"]):
            pending[call["wire_request_sha256"]].append(call)
        for event in sorted(group, key=lambda e: e["start_ns"]):
            queue = pending[event["request_sha256"]]
            require(queue, "No corresponding provider call")
            call = queue.popleft()
            require(event["start_ns"] <= call["start_ns"], "Provider call precedes request")
            if event["status"] == "complete":
                require(
                    call["status"] == "complete"
                    and call["sha256"] == event["origin_sha256"] == event["forwarded_sha256"],
                    "Forwarded response differs from provider",
                )
            else:
                require(
                    event["status"] == "error"
                    and not event.get("transport_error")
                    and call["status"] == "upstream_error"
                    and call["http_status"] == 409
                    and event.get("forwarded_frames") == 0,
                    "Unclassified provider error",
                )
            result.append((event, call))
    require(len(result) == len(provider), "Unassigned provider call")
    return result


def expired_chain(wire, pages):
    for pos, (event, call) in enumerate(wire):
        if event["status"] == "complete":
            continue
        control = wire[pos - 1][0].get("shell_control") if pos else None
        if not expired_read(control, event, pages.get(call["ordinal"], {})):
            return None
        tail = wire[pos + 1 :]
        return {
            "expiry_turn": control["round"],
            "activity": control["activity"],
            "terminal_call": control["id"],
            "expiry_ordinal": call["ordinal"],
            "expiry_request_sha256": event["request_sha256"],
            "later_assignment_errors": sum(
                e.get("reason") == "v2 expected a named worker assignment" and e["status"] == "error"
                for e, _ in tail
            ),
            "later_completed": sum(e["status"] == "complete" for e, _ in tail),
            "later_requests": len(tail),
        }
    return None


def wire_review(seal, folder, rid, arm, row, details, repeats):
    capture = seal.read(folder / "capture.json")
    events = list(lines(seal, folder / "delay.jsonl"))
    provider = seal.read(folder / "model/calls.json")["calls"]
    lanes = defaultdict(list)
    for event, call in join_wire(events, provider):
        lanes[event["session"]].append((event, call))
    pages = defaultdict(dict)
    if int(row["terminal_timeouts"]):
        for page in lines(seal, folder / "tool-results.jsonl"):
            if page["call"].startswith("wait_"):
                pages[page["request"]][page["call"]] = page
    require(len(events) == int(row["requests"]), "Wire count differs")
    require(sum(e["status"] == "error" for e in events) == int(row["request_errors"]), "Error count differs")
    require(capture["script_sha256"] == row["script_sha256"], "Script differs")
    clocks = {r["id"]: r for r in capture["rows"]}
    require(set(clocks) == set(range(int(row["concurrency"]))) and set(lanes) <= set(clocks), "Lane coverage")
    total = Counter()
    for lane, clock in clocks.items():
        wire = lanes[lane]
        base = {"run_id": rid, "arm": arm, "lane": lane}
        chain = expired_chain(wire, pages)
        if chain:
            total["expiry"] += 1
            total["followups"] += chain["later_requests"]
            total["assignment_errors"] += chain["later_assignment_errors"]
            total["after_expiry_completed"] += chain["later_completed"]
        issued = {}
        for e, c in wire:
            if e["status"] != "complete" or "logical_round" not in e:
                continue
            turn = e["logical_round"]
            if turn in issued:
                prior, previous = issued[turn]
                total["repeated"] += 1
                repeats.append(
                    dict(
                        **base,
                        turn=turn,
                        first=previous["ordinal"],
                        second=c["ordinal"],
                        first_delay_ns=prior.get("injected_delay_ns"),
                        second_delay_ns=e.get("injected_delay_ns"),
                        first_connection=previous["connection_id"],
                        second_connection=c["connection_id"],
                        first_response_sha256=previous["sha256"],
                        second_response_sha256=c["sha256"],
                        same_request=prior["request_sha256"] == e["request_sha256"],
                        same_logical=prior["logical_sha256"] == e["logical_sha256"],
                        same_sse=previous["sha256"] == c["sha256"],
                        reconnect=previous["connection_id"] != c["connection_id"],
                        request_sha256=e["request_sha256"],
                        logical_sha256=e["logical_sha256"],
                        first_write_ns=prior["last_write_realtime_ns"],
                        second_read_ns=e["socket_received_realtime_ns"],
                        gap_ns=e["socket_received_realtime_ns"] - prior["last_write_realtime_ns"],
                    )
                )
            issued[turn] = e, c
        status = clock.get("session_status", "")
        if status == "not_submitted":
            require(not wire and clock.get("session_sent_ns") is None, "Unsubmitted lane has traffic")
            total["unsubmitted"] += 1
        elif clock.get("session_sent_ns") is not None:
            total["sent"] += 1
        if issued:
            total["last_" + str(max(issued))] += 1
        details.append(
            dict(
                **base,
                status=status,
                sent_ns=clock.get("session_sent_ns"),
                last_turn=max(issued, default=""),
                http=len(wire),
                errors=sum(e["status"] == "error" for e, _ in wire),
                **(
                    chain
                    or {
                        "expiry_turn": "",
                        "activity": "",
                        "terminal_call": "",
                        "expiry_ordinal": "",
                        "expiry_request_sha256": "",
                        "later_assignment_errors": 0,
                        "later_completed": 0,
                        "later_requests": 0,
                    }
                ),
            )
        )
    require(
        total["expiry"] == int(row["terminal_timeouts"]) and total["repeated"] == int(row["duplicates"]),
        "Source comparison differs from correlated requests",
    )
    return {
        "run_id": rid,
        "arm": arm,
        "seal_sha256": row["seal_sha256"],
        "script_sha256": row["script_sha256"],
        "wire_sha256": seal.verify(folder / "delay.jsonl"),
        "provider_sha256": seal.verify(folder / "model/calls.json"),
        "source": row["source"],
        "bundle_sha256": row["bundle_sha256"],
        "source_blob_sha256": row["source_blob_sha256"],
        "window_start": row["window_start"],
        "window_end_exclusive": row["window_stop_exclusive"],
        "concurrency": row["concurrency"],
        "delay": row["delay"],
        "expected_responses": row["expected_responses"],
        "first_lane": row["first_lane"],
        "first_turn": row["first_turn"],
        "first_issue": row["first_issue"],
        "missing": row["missing"],
        "http": len(events),
        "provider_calls": len(provider),
        "errors": int(row["request_errors"]),
        "responses": row["responses"],
        "delivered": row["delivered"],
        "sent": total["sent"],
        "unsubmitted": total["unsubmitted"],
        "timeout": total["expiry"],
        "followups": total["followups"],
        "assignment_errors": total["assignment_errors"],
        "after_expiry_completed": total["after_expiry_completed"],
        "duplicates": total["repeated"],
        "observer_error": capture.get("observer_error"),
        "last_turns": json.dumps({k[5:]: v for k, v in total.items() if k.startswith("last_")}, sort_keys=True),
    }


def crosscheck(jobs, outcomes, summary):
    for field, reported in summary["execution"].items():
        require(Counter(row[field] for row in jobs) == Counter(reported), "Summary differs: " + field)
    for row in outcomes:
        active = [j for j in jobs if j["exp"] == row["experiment"]]
        require(len(active) == int(row["registered"]), "Figure population differs")
        for column, field, values in (
            ("Check failed", "check_status", {"failed"}),
            ("Check done", "check_status", {"complete"}),
            ("Rejected", "original_verdict", {"rejected", "recorded rejection"}),
            ("Recorded fail", "original_verdict", {"recorded rejection"}),
            ("Passed", "original_verdict", {"passed"}),
            ("Matched", "replay_status", {"matched"}),
            ("Eligible", "performance", {"eligible"}),
        ):
            require(int(row[column]) == sum(j[field] in values for j in active), "Figure differs: " + column)


def memory_evidence(cell, rid, seal):
    if seal:
        pair = seal.root / "pair"
        seal.verify(pair / "receipt.json")
        seal.verify(pair / "data/steps.json")
        for serial, row in replay_guest_oom(pair):
            require(seal.verify(serial) == row["serial_sha256"], "Console differs from capture")
            yield dict(run_id=rid, arm=serial.parent.name, serial=str(serial), serial_bound=True, **row)
    else:
        for path in sorted(cell.glob("*/receipt.json")):
            receipt = read(path)
            for row in linux_guest_oom(path.parent, receipt):
                for name in ("deployment.json", "guest-tree.json"):
                    verified(path.parent / name, receipt["evidence"][name])
                stamp = receipt["evidence"].get("serial.log")
                require(not stamp or row["serial_sha256"] == stamp, "Serial console differs")
                yield dict(
                    run_id=rid,
                    arm=path.parent.name,
                    serial=str(path.parent / "serial.log"),
                    serial_bound=bool(stamp),
                    receipt_sha256=digest(path),
                    **row,
                )


def interrupted_gateway(seal):
    """Only an interrupted, sealed pair can lack its first capture report."""
    if ("pair/run-stall.json" not in seal.files or "pair/data/gateway/capture.json" in seal.files
            or "pair/data/steps.json" in seal.files or "pair/receipt.json" not in seal.files):
        return False
    pair = seal.root / "pair"
    receipt = seal.read(pair / "receipt.json")
    stall = seal.read(pair / "run-stall.json")
    return (receipt["experiment"] == "E1" and receipt["key"] == seal.root.parent.name
            and receipt["capture_exit_code"] == receipt["exit_code"] == 124
            and stall["stage"] == "run" and stall["cause"] in ("no progress", "maximum elapsed"))


def capture_details(report, rid, seal, arms, victims):
    if victims:
        return "global guest OOM", {
            "confirmed_victims": len(victims),
            "by_arm": Counter(v["arm"] for v in victims),
            "by_process": Counter(v["comm"] for v in victims),
        }
    if any(x["timeout"] for x in arms):
        return "terminal read expired", {
            key: sum(a[key] for a in arms)
            for key in ("timeout", "followups", "assignment_errors", "after_expiry_completed")
        }
    if any(x["duplicates"] for x in arms):
        return "repeated inbound logical turn", {"duplicates": sum(a["duplicates"] for a in arms)}
    expired = any("timeout after" in (x["observer_error"] or "") for x in arms)
    # The pair watchdog can expire while the peer runs, even with a
    # successful gateway. Steps are appended on exit, never on launch.
    if seal and "pair/run-stall.json" in seal.files:
        pair = seal.root / "pair"
        stall = seal.read(pair / "run-stall.json")
        steps = seal.read(pair / "data/steps.json") if "pair/data/steps.json" in seal.files else []
        starts, ends = [], []
        for name in sorted(seal.files):
            if not (len(Path(name).parts) == 8 and
                    Path(name).match("pair/data/linux/round-*/guest/cells/*/host-events.jsonl")):
                continue
            for event in lines(seal, seal.root / name):
                if event.get("ack") and event["phase"] in ("start", "end"):
                    (starts if event["phase"] == "start" else ends).append(event["trial"])
        return ("batch observer timeout" if expired else "pair capture stalled"), dict(
            pair_elapsed_s=stall["elapsed_s"], pair_cause=stall["cause"],
            finished_steps_s={s["side"]: (s["ended_ns"] - s["started_ns"]) / 1e9 for s in steps},
            finished_exits={s["side"]: s["rc"] for s in steps},
            linux_starts=starts, linux_ends=ends)
    if expired:
        return "batch observer timeout", {}
    blocks = report / "environment-blockers.json"
    for row in read(blocks) if blocks.exists() else []:
        if row["run_id"] == rid:
            trials = table(Path(row["table"]), row["table_sha256"])
            require(len(trials) == row["attempted_subtrials"], "Recovery accounting differs")
            return "host environment", {
                "control_rc": row["control_rc"],
                "stderr": row["stderr"],
                "outcomes": Counter(t["status"] for t in trials),
                "table": row["table"],
                "table_sha256": row["table_sha256"],
            }
    return "inspect capture receipt", {}


def review(root, dest, revision=None, expected_snapshot=None):
    report = root / "report"
    snap = read(report / "execution-snapshot.json")
    require(expected_snapshot is None or snap["snapshot_sha256"] == expected_snapshot, "Report rotated")

    def rows(name):
        return table(report / name, snap["files"][name])

    def supplement(group, name):
        folder = report / "supplements" / group
        index = read(folder / "index.json")
        if group == "repairs":
            require(index["snapshot"] == snap["snapshot_sha256"], "Waiting for corresponding repair ledger")
        return table(folder / name, index["files"][name])

    jobs = rows("jobs.csv")
    summary = read(verified(report / "status.json", snap["files"]["status.json"]))
    require(
        summary["run_id"] == root.name and summary["snapshot_sha256"] == snap["snapshot_sha256"],
        "Campaign snapshot differs",
    )
    crosscheck(jobs, rows("execution-outcomes.csv"), summary)
    verified(report / "execution-coverage.pdf", snap["files"]["execution-coverage.pdf"])
    current = {row["run_id"]: row for row in jobs}
    attempts = {a["run_id"]: a for a in rows("attempts.csv") if a["current"] == "True"}
    incidents = {(a["original_run"], a["phase"]): a for a in supplement("repairs", "incidents.csv")}
    obs = grouped(rows("replay-observations.csv"))
    sources = grouped(supplement("source-events", "arms.csv"))
    cells, grades, gateways, lanes, repeats, victims = [], [], [], [], [], []
    regrades = []
    failures = rows("failures.csv")
    require(
        {x["run_id"] for x in failures}
        == {
            j["run_id"]
            for j in jobs
            if j["check_status"] == "failed" or j["capture_status"] in ("Blocked", "Capture fail", "Guest OOM")
        },
        "Online failures and job states differ",
    )
    for f in failures:
        rid = f["run_id"]
        a, job = attempts[rid], current[rid]
        exp = f["exp"]
        cell = Path(a["path"])
        require(cell == root.parent / rid / exp / f["cell"], "Unexpected attempt path")
        for key in (
            "exp",
            "cell",
            "capture_status",
            "check_status",
            "original_verdict",
            "replay_status",
            "performance",
        ):
            require(f[key] == job[key], f"{rid} inconsistent {key}")
        info = incidents[rid, f["phase"]]
        stamp = ""
        seal = None
        new_arms = []
        first = failed = unknown = pairs = 0
        if exp in ("E1", "E6"):
            phase = read(cell / "phase.json")
            stamp = phase["seal_sha256"]
            seal = Seal(cell, stamp)
            # An interrupted first collection has no completed source arm
            # to review. Verify the sealed failure, never infer any work.
            interrupted = exp == "E1" and f["phase"] == "capture" and interrupted_gateway(seal)
            require(
                (sources[rid] or interrupted)
                and all(
                    r["seal_sha256"] == stamp
                    and r["cell"] == f["cell"]
                    and r["adapter_sha"] == a["adapter_sha"]
                    for r in sources[rid]
                ),
                "Source audit provenance",
            )
            if f["phase"] == "grading":
                require(phase["capture"] == "sealed" and phase["grading"] == "failed", "Wrong scoring attempt")
                score = cell / "score-attempts" / str(phase["attempt"]) / "cell"
                require((cell / "current").resolve() == score, "Scoring attempt changed")
                (width,) = {int(r["concurrency"]) for r in sources[rid]}
                arms = [grade_arm(p.parent, rid, a, width) for p in sorted(score.glob("*/receipt.json"))]
                require(len(arms) == (1 if exp == "E1" else 2), "Incomplete score receipt set")
                grades.extend(arms)
                regrades.extend(regrade_arms(report, rid, stamp, a, width))
                cause = (
                    "original check incomplete"
                    if any(x["exit_code"] == 124 for x in arms)
                    else "original check failed"
                )
                detail = observed_checks(report, rid, stamp, a["grade_sha"]) if exp == "E1" else {}
                first = sum(z["first_pass"] + z["first_fail"] for z in arms)
                failed = sum(z["first_fail"] for z in arms)
                unknown = sum(z["unknown"] for z in arms)
                pairs = len(obs[rid])
                for r in obs[rid]:
                    require(
                        r["seal_sha256"] == stamp
                        and all(
                            r[k] == job[k]
                            for k in ("replay_status", "performance", "original_verdict", "check_status")
                        ),
                        "Pair outcome differs",
                    )
                if job["replay_status"] == "matched":
                    require(
                        pairs == (8 if exp == "E1" else 1)
                        and all(
                            int(r["different"]) == 0 and int(r["byte_equal"]) + int(r["clock_only"]) == width
                            for r in obs[rid]
                        ),
                        "Missing matched work",
                    )
            else:
                require(phase["capture"] == "failed", "Capture outcome differs")
                for row in sources[rid]:
                    arm = row["arm"]
                    if interrupted or (exp == "E1" and arm != "gateway"):
                        continue
                    folder = seal.root / ("pair/data/gateway" if exp == "E1" else arm + "/data")
                    new_arms.append(wire_review(seal, folder, rid, arm, row, lanes, repeats))
                gateways.extend(new_arms)
        if f["phase"] == "capture":
            oom = list(memory_evidence(cell, rid, seal)) if job["capture_status"] == "Guest OOM" else []
            require(oom or job["capture_status"] != "Guest OOM", "Missing OOM evidence")
            victims.extend(oom)
            cause, detail = capture_details(report, rid, seal, new_arms, oom)
        require(f["phase"] == "capture" or exp in ("E1", "E6"), "Unsupported failed experiment")
        cells.append(
            dict(
                f,
                finding=cause,
                independent_evidence=json.dumps(detail, sort_keys=True),
                kernel=a["kernel_sha"],
                collector=a["adapter_sha"],
                checker=a["grade_sha"],
                raw=str(cell),
                seal_sha256=stamp,
                owner=info["owner"],
                evidence=info["evidence_or_next_run"],
                review=info["note"],
                repair_or_review=info["repair_or_retest_change_sha"],
                retest=info["retest_status"],
                pairs=pairs,
                first_checks=first if f["phase"] == "grading" else "",
                first_failed=failed if f["phase"] == "grading" else "",
                unknown=unknown if f["phase"] == "grading" else "",
            )
        )
    require(len(cells) == len({x["run_id"] for x in cells}), "Duplicate failure")
    require(read(report / "execution-snapshot.json") == snap, "Snapshot changed")
    dest.parent.mkdir(exist_ok=True, parents=True)
    with TemporaryDirectory(dir=dest.parent) as tmp:
        d = Path(tmp) / "audit"
        d.mkdir()
        for name, items in (
            ("cells", cells),
            ("grades", grades),
            ("regrades", regrades),
            ("gateways", gateways),
            ("lanes", lanes),
            ("repeats", repeats),
            ("global-oom", victims),
        ):
            save(d / (name + ".csv"), items)
        # Online tables rotate as checks finish. Keep the exact input rows
        # and rendered figure that supported this finding in the same archive.
        for name in ("failures.csv", "execution-outcomes.csv", "execution-coverage.pdf"):
            data = (report / name).read_bytes()
            require(hashlib.sha256(data).hexdigest() == snap["files"][name], "Report rotated: " + name)
            (d / name).write_bytes(data)
        meta = {
            "campaign": root.name,
            "revision": revision,
            "snapshot": snap["snapshot_sha256"],
            "generated_utc": snap["generated_utc"],
            "finding_counts": Counter(r["finding"] for r in cells),
            "execution": summary["execution"],
            "inputs": {
                name: snap["files"][name]
                for name in (
                    "jobs.csv",
                    "failures.csv",
                    "attempts.csv",
                    "execution-coverage.pdf",
                    "execution-outcomes.csv",
                    "status.json",
                    "replay-observations.csv",
                )
            },
            "method_sha256": digest(Path(__file__)),
            "failures": Counter(r["phase"] for r in cells),
            "grading_replay": Counter(r["replay_status"] for r in cells if r["phase"] == "grading"),
            "original": Counter(r["original_verdict"] for r in cells if r["phase"] == "grading"),
            "files": {p.name: digest(p) for p in d.iterdir()},
        }
        (d / "index.json").write_text(json.dumps(meta, indent=2, sort_keys=True) + "\n")
        require(not dest.exists(), "Review already exists")
        d.rename(dest)
    return meta


def follow(root, output, revision):
    """Archive new failure sets and the final snapshot without writing to the queue."""
    report = root / "report"
    last = None
    while True:
        try:
            complete = (report / "complete.json").is_file()
            snap = read(report / "execution-snapshot.json")
            current = snap["files"]["failures.csv"]
            if current != last or complete:
                key = snap["snapshot_sha256"]
                require(re.fullmatch("[a-f0-9]{64}", key), "Invalid snapshot")
                if read(report / "supplements/repairs/index.json")["snapshot"] == key:
                    dest = output / key
                    if dest.exists():
                        meta = read(dest / "index.json")
                        require(
                            meta["campaign"] == root.name
                            and meta["snapshot"] == key
                            and meta["inputs"]["failures.csv"] == current,
                            "Archive conflict",
                        )
                        for name, checksum in meta["files"].items():
                            verified(dest / name, checksum)
                    else:
                        meta = review(root, dest, revision, key)
                        print(json.dumps(meta), flush=True)
                    if meta["snapshot"] == key:
                        last = current
                        if complete:
                            return
        except (OSError, ValueError, KeyError, zipfile.BadZipFile) as exc:
            # Tables and supplementary indexes are published independently.
            # Keep the previous verified directory intact on every error.
            print(f"Snapshot not archived: {exc}", file=sys.stderr, flush=True)
        time.sleep(180)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("root", type=Path)
    cli.add_argument("output", type=Path)
    cli.add_argument("--revision", help="Git revision of the deployed review utility")
    cli.add_argument(
        "--follow", action="store_true", help="Append a directory for each new failure set until complete"
    )
    args = cli.parse_args()
    if args.follow:
        follow(args.root.resolve(), args.output, args.revision)
    else:
        print(json.dumps(review(args.root.resolve(), args.output, args.revision)))
