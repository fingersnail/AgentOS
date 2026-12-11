"""Cross-check registered dsh sessions using the archived guest and provider receipts."""
import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import re
import sys

from dsh_receipts import native_return

sys.path.append(str(Path(__file__).resolve().parents[2] / "tests"))
from q1.delay_audit import delay_attempts, timed_calls
from q1.model_wire import logical_round
from terminal_bundles import fingerprint


def check_titles(cell, providers):
    counts = Counter()
    for line in (cell / "client-controls.jsonl").read_bytes().splitlines():
        row = json.loads(line)
        targets = row["target_ns"]
        if (row.get("client_control") != "title" or row["status"] != "complete"
                or row["ordinal"] is not None or "logical_round" in row or "shell_control" in row
                or not targets or any(targets) or len(row["observed_ns"]) != len(targets)
                or min(row["observed_ns"]) < 0 or min(row["response_bytes"], row["request_bytes"]) <= 0
                or not re.fullmatch("[0-9a-f]{64}", row["origin_sha256"])
                or row["origin_sha256"] != row["forwarded_sha256"]):
            raise ValueError("invalid dsh title receipt")
        counts[row["session"]] += 1
    if counts != Counter({i: p["client_control_requests"] for i, p in enumerate(providers)}):
        raise ValueError("title delivery counts differ from the provider by lane")
    return sum(counts.values())


def check_rounds(rows, provider, plan, mode):
    turns = len(plan["rounds"])
    replies = provider["file_rounds"]
    if not turns or len(rows) != turns or len(replies) != turns or len(provider["sent"]) != turns:
        raise ValueError("provider and transport round counts differ from registration")
    for i, (row, reply) in enumerate(zip(rows, replies, strict=True)):
        step = logical_round(plan, i)
        if (row["ordinal"] != i or row["mode"] != mode or "shell_control" in row or "client_control" in row
                or any(row.get(k) != v or reply.get(k) != v for k, v in step.items())
                or not re.fullmatch("[0-9a-f]{64}", reply["wire_sha256"])
                or row["forwarded_sha256"] != reply["wire_sha256"]):
            raise ValueError(f"logical or encoded response differs at round {i}")
        if mode == "recorded":
            from q1.recorded_timing import verify
            verify(row, plan["recorded_ns"][i])
        elif mode == "empirical":
            if type(row.get("draw")) is not int or row["draw"] < 0:
                raise ValueError(f"missing empirical timing draw at round {i}")
        else:
            end = 0 if mode == "none" else 40_000_000 + 5_000_000 * step["logical_tokens"]
            if mode not in ("uniform", "none") or row["target_ns"][-1] != end:
                raise ValueError(f"release schedule differs at round {i}")


def check_bash(provider, expected):
    returns = provider["bash_results"]
    if (provider["tools"] != [[None, "bash"]] * expected or len(returns) != expected
            or any(r["call_id"] != f"call_{i}" or not re.fullmatch("[0-9a-f]{64}", r["result_sha256"])
                   for i, r in enumerate(returns))):
        raise ValueError("native bash calls and returns differ from the registered steps")


def audit_cell(cell, data, plans, mode, *, save_reports=False):
    providers = json.loads((cell / "provider.json").read_bytes())
    sessions = data["sessions"]
    lanes = set(range(data["requested"]))
    if (data["cli"] != "dsh" or not lanes or len(providers) != len(lanes)
            or sorted(s["session"] for s in sessions) != list(range(len(lanes)))):
        raise ValueError("dsh guest and provider lanes differ from registration")
    report = dict(calls=0, client_control_requests=None, errors=[], sessions=[])
    try:
        report["client_control_requests"] = check_titles(cell, providers)
    except (KeyError, TypeError, ValueError, OSError) as error:
        report["errors"].append(f"title: {error}")

    by_lane = defaultdict(list)
    try:
        expected = sum(len(plans[s["task"]]["rounds"]) for s in sessions)
        calls = timed_calls(cell, expected, save_reports=save_reports)
    except (KeyError, TypeError, ValueError, OSError) as error:
        report["errors"].append(f"HTTP: {error}")
        try:
            complete, _ = delay_attempts(cell)
            calls = [row for _, row in complete]
        except (KeyError, TypeError, ValueError, OSError):
            calls = []
    report["calls"] = len(calls)
    for row in calls:
        if row["session"] not in lanes:
            report["errors"].append("unexpected session in delay receipts")
        by_lane[row["session"]].append(row)

    for guest in sorted(sessions, key=lambda s: s["session"]):
        lane, task = guest["session"], guest["task"]
        provider, plan = providers[lane], plans[task]
        returns = provider["bash_results"]
        logical = [r for r in by_lane[lane] if "shell_control" not in r]
        observed = guest.get("dsh_execution")
        files = guest.get("recorded_session_files", {})
        wanted = {f"{op['session']}-{op['ordinal']}-{op['operation']}.json"
                  for op in plan.get("recorded_sessions", {}).values()}
        row = dict(session=lane, task=task, script_sha256=plan["sha256"], planned_rounds=len(plan["rounds"]),
                   delivered_rounds=len(logical), final_logical_received=False, native_returns=len(returns),
                   guest_completed=bool(guest.get("completed")), guest_error=guest.get("error"),
                   observed_steps=[s["step"] for s in observed["observed_steps"]] if observed else None,
                   missing_observations=sorted(wanted - files.keys()),
                   native_exit_markers_saved=bool(returns) and all("reported_exit_code" in r for r in returns),
                   reported_native_errors=[r for r in returns if r.get("reported_exit_code")])
        report["sessions"].append(row)
        try:
            check_rounds(logical, provider, plan, mode)
            row["final_logical_received"] = True
            if provider["errors"] or provider["calls"] != len(by_lane[lane]):
                raise ValueError("provider reported errors or a different HTTP request count")
            check_bash(provider, len(plan["linux"]))
            if ("client_control_requests" in guest and guest["client_control_requests"] != provider["client_control_requests"]
                    or "bash_results" in guest and guest["bash_results"] != returns):
                raise ValueError("guest copy of the provider metadata differs")
        except (KeyError, TypeError, ValueError) as error:
            report["errors"].append(f"session {lane}: {error}")
    return report


def read_cell(cell):
    cell = cell.resolve()
    guest, run, series_dir = cell.parents[1:4]
    series = json.loads((series_dir / "series.json").read_bytes())
    manifest, = (r for r in series["rounds"] if r["directory"] == run.name)
    hashes = manifest["captured_sha256"]
    raw = guest / "raw" / (cell.name + ".json")
    provider_path = cell / "provider.json"
    sealed = str(provider_path.relative_to(run)) in hashes
    sources = [raw, cell / "delay.jsonl", cell / "client-controls.jsonl", cell / "dsh-toolchain.json"]
    if sealed:
        sources.append(provider_path)
    for path in sources:
        if fingerprint(path) != hashes[str(path.relative_to(run))]:
            raise ValueError(f"archived SHA-256 differs for {path.name}")
    index = series_dir / "bundle-index.json"
    if fingerprint(index) != series["bundle_index_sha256"] or json.loads(index.read_bytes()) != series["bundles"]:
        raise ValueError("registered bundle index changed")
    data = json.loads(raw.read_bytes())
    plans = json.loads((series_dir / "logical-plans.json").read_bytes())
    for task in {s["task"] for s in data["sessions"]}:
        sha = series["bundles"][task]["sha256"]
        bundle = series_dir / "bundles" / sha
        manifest_path = bundle / "bundle.json"
        if fingerprint(manifest_path) != sha:
            raise ValueError("bundle manifest differs from registration")
        script_sha = json.loads(manifest_path.read_bytes())["script"]
        script = bundle / "blobs" / script_sha
        if fingerprint(script) != script_sha:
            raise ValueError("bundle script differs from registration")
        original, plan = json.loads(script.read_bytes()), plans[task]
        if (task != original["task"] or plan["sha256"] != original["script_sha256"]
                or plan["logical_bytes"] != [r["logical_bytes"] for r in original["rounds"]]
                or plan["round_sha256"] != [r["logical_sha256"] for r in original["rounds"]]):
            raise ValueError("logical plan differs from the registered script")
    report = audit_cell(cell, data, plans, series["mode"])
    report.update(archived_wire_error=manifest.get("wire_error"), provider_in_capture_manifest=sealed)
    report["registration"] = dict(mode=series["mode"], seed=series["seed"], scheduler=data["scheduler"],
                                  interpreter=data["interpreter"], bundles={
                                      task: series["bundles"][task]["sha256"] for task in plans})
    return report


def match_witness(cell, witness, report):
    other = read_cell(witness)
    if other["errors"]:
        raise ValueError(f"independent witness failed transport checks: {other['errors']}")
    original = json.loads((cell / "provider.json").read_bytes())
    repeat = json.loads((witness / "provider.json").read_bytes())
    if (report["registration"] != other["registration"] or
            (cell / "dsh-toolchain.json").read_bytes() != (witness / "dsh-toolchain.json").read_bytes()):
        raise ValueError("witness uses a different workload, deployment or client toolchain")
    for lane, peer in zip(report["sessions"], other["sessions"], strict=True):
        i = lane["session"]
        if (i != peer["session"] or lane["task"] != peer["task"] or lane["script_sha256"] != peer["script_sha256"]):
            raise ValueError("witness uses a different task or native lane")
        matches = []
        for saved, observed in zip(original[i]["bash_results"], repeat[i]["bash_results"], strict=True):
            if "native_output" in observed:
                decoded = native_return(observed["call_id"], observed["native_output"])
            elif "error_tail" in observed:
                decoded = native_return(observed["call_id"], observed["error_tail"])
            else:
                continue
            if (decoded.get("reported_exit_code") and saved["call_id"] == decoded["call_id"]
                    and saved["result_sha256"] == observed["result_sha256"] == decoded["result_sha256"]):
                matches.append(decoded)
        lane["digest_matched_witness_errors"] = matches


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cell", type=Path)
    parser.add_argument("--witness-cell", type=Path)
    args = parser.parse_args()
    try:
        report = read_cell(args.cell)
        if args.witness_cell:
            match_witness(args.cell, args.witness_cell, report)
    except (ValueError, KeyError, TypeError, OSError) as error:
        parser.exit(1, f"dsh audit: {error}\n")
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return int(bool(report["errors"]))


if __name__ == "__main__":
    raise SystemExit(main())
