"""Derive logical replies and a file manifest from a completed D70 Codex recording."""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import tempfile

from .eligibility import COMMIT, GUEST_MEMORY_MIB, task_cohort
from .file_plan import canonical, digest
from .model_wire import payload
from .reference_guests import submitted_files
from .task_protocol import declaration


def recorded_file(directory, name, expected):
    if not isinstance(name, str) or Path(name).name != name:
        raise ValueError(f"invalid recording filename: {name!r}")
    path = directory / name
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"missing recording file: {path}")
    data = path.read_bytes()
    if digest(data) != expected:
        raise ValueError(f"recording bytes differ: {path}")
    return data


def initial_state(root, entry):
    directory = root / "initial"
    meta = json.loads((directory / "initial.json").read_bytes())
    protocol = declaration(entry["task"])
    files, snapshot, _ = submitted_files(directory / "inputs", directory / "layout.json", protocol["roots"])
    expected = dict(task=entry["task"], commit=COMMIT, tool_volume_sha256=entry["tool_volume_sha256"],
                    snapshot_sha256=snapshot, instruction_sha256=digest((directory / "instruction.txt").read_bytes()),
                    files=len(files), bytes=sum(map(len, files.values())))
    # Older manifests predate the upstream checker timeout. Its presence does
    # not change the participant's instruction or workspace identity.
    if "roots" in meta or "workdir" in meta:
        expected.update(roots=protocol["roots"], workdir=protocol["workdir"])
    timeout = meta.get("checker_timeout_s")
    if timeout is not None and (type(timeout) not in (int, float) or not math.isfinite(timeout) or timeout <= 0):
        raise ValueError("invalid original checker timeout")
    if {key: value for key, value in meta.items() if key != "checker_timeout_s"} != expected:
        raise ValueError("starting workspace or instruction differs from its receipt")
    return meta


def round_identity(wire):
    return dict(logical_bytes=len(wire), logical_tokens=max(1, (len(wire) + 3) // 4),
                logical_sha256=digest(wire))


def script_digest(rounds):
    sequence = [dict(status=r["status"], http_status=r["http_status"], logical_sha256=r.get("logical_sha256"))
                for r in rounds]
    return digest(canonical(sequence))


def logical_reply(call):
    streaming = "text/event-stream" in call["content_type"]
    events = call["events"]
    if digest("".join(event["wire"] for event in events).encode()) != call["sha256"]:
        raise ValueError(f"reply bytes differ at request {call['ordinal']}")
    items = {}
    final = None
    for event in events:
        obj = payload(event["wire"], streaming)
        if obj.get("type") == "response.output_item.done":
            items[obj["output_index"]] = obj["item"]
        if not streaming or obj.get("type") in ("response.completed", "response.incomplete", "response.failed"):
            final = obj.get("response", obj)
    if final is None:
        raise ValueError(f"missing terminal Responses event at request {call['ordinal']}")
    output = final.get("output") or [items[i] for i in sorted(items)]
    operations = []
    for item in output:
        kind = item.get("type")
        if kind in ("function_call", "custom_tool_call"):
            args = json.loads(item["arguments"]) if kind == "function_call" else item["input"]
            op = dict(tool=item["name"], arguments=args, call_id=item["call_id"])
            if item.get("namespace"):
                op["namespace"] = item["namespace"]
            operations.append(op)
        elif kind == "message":
            operations.append(dict(tool="message", content=item["content"]))
        elif kind == "web_search_call":
            operations.append(dict(tool=kind, hosted=True, action=item.get("action"), status=item.get("status")))
        elif kind != "reasoning":
            raise ValueError(f"unhandled Responses item {kind!r} at request {call['ordinal']}")
    status = final.get("status", "completed")
    if status == "completed" and not any("call_id" in op for op in operations):
        operations.append(dict(tool="complete"))
    logical = [{k: v for k, v in op.items() if k != "call_id"} for op in operations]
    wire = b"complete" if logical == [{"tool": "complete"}] else canonical(logical)
    return dict(response_status=status, operations=operations, **round_identity(wire))


def assemble(root, task):
    cohort = task_cohort(task)
    entry = next((r for r in cohort["tasks"] if r["task"] == task), None)
    if entry is None:
        raise ValueError(f"{task} is outside the approved recording cohort")
    directory = root / "transport"
    tape_bytes = (directory / "calls.json").read_bytes()
    tape = json.loads(tape_bytes)
    if (tape.get("recording_task") != task or tape.get("mode") != "record"
            or tape.get("phase", "recording") != "recording"):
        raise ValueError("expected a budgeted original recording for this task")
    if "cohort_sha256" in tape and tape["cohort_sha256"] != digest(canonical(cohort)):
        raise ValueError("recording was made for a different cohort")
    rounds = []
    reservations = set()
    for ordinal, row in enumerate(tape["calls"]):
        if row.get("ordinal") != ordinal or row.get("route") != "responses":
            raise ValueError(f"unexpected request order or protocol at {ordinal}")
        step = dict(ordinal=ordinal, status=row["status"], http_status=row.get("http_status"),
                    input_tokens=row.get("input_tokens"), output_tokens=row.get("output_tokens"),
                    upstream_attempted=row.get("upstream_attempted"))
        for kind in ("client", "upstream"):
            name = row.get(kind + "_request_file")
            if name is None and step["upstream_attempted"] is False:
                continue
            body = recorded_file(directory, name, row[kind + "_body_sha256"])
            if kind == "upstream":
                step["upstream_request_sha256"] = digest(body)
                inputs = json.loads(body).get("input") or []
                step["tool_results"] = [item for item in inputs if isinstance(item, dict)
                                        and item.get("type") in ("function_call_output", "custom_tool_call_output")]
        if step["upstream_attempted"]:
            reservation = row["budget_reservation"]
            if reservation in reservations or type(reservation) is not int or reservation < 1:
                raise ValueError(f"invalid budget reservation at {ordinal}")
            reservations.add(reservation)
        if row.get("error_body_file"):
            recorded_file(directory, row["error_body_file"], row["error_body_sha256"])
        if row["status"] == "complete":
            step.update(logical_reply(row))
        elif row["status"] == "running":
            raise ValueError(f"recording still has an unfinished request at {ordinal}")
        rounds.append(step)
    if not rounds or len(reservations) > min(90, tape["campaign_limit"]):
        raise ValueError("empty recording or recording exceeds its budget")
    saved_modes = root / "submission-layout.json"
    files, snapshot, layout = submitted_files(root / "submission", saved_modes if saved_modes.is_file() else None, declaration(task)["roots"])
    artifacts = {path: dict(bytes=len(data), sha256=digest(data), mode=layout["files"][path])
                 for path, data in files.items()}
    checks = {}
    for side in ("linux", "wagent"):
        receipt = (root / "checks" / side / "check.json").read_bytes()
        row = json.loads(receipt)
        if (row["task"] != task or row["side"] != side or row["commit"] != COMMIT
                or row["memory_mib"] != GUEST_MEMORY_MIB or row["submission_sha256"] != snapshot):
            raise ValueError(f"the {side} receipt grades a different submission or benchmark")
        if row["oracle_sha256"] != entry["oracle_sha256"] or row.get("tool_volume_sha256") != entry["tool_volume_sha256"]:
            raise ValueError(f"the {side} receipt used a different original checker or tool volume")
        checks[side] = dict(sha256=digest(receipt), passed=row["passed"], checker_ran=row["checker_ran"],
                            status=row["status"], qemu_status=row["qemu_status"],
                            oracle_sha256=row["oracle_sha256"], verifier_sha256=row["verifier_sha256"])
    for key in ("oracle_sha256", "verifier_sha256"):
        if checks["linux"][key] != checks["wagent"][key]:
            raise ValueError(f"guest receipts disagree on {key}")
    with (root / "cli.jsonl").open("rb") as stream:
        log = hashlib.sha256()
        events = Counter()
        for line in stream:
            log.update(line)
            if line.strip():
                events[json.loads(line)["type"]] += 1
    if not events:
        raise ValueError("missing Codex CLI events")
    totals = {}
    for key in ("input_tokens", "output_tokens"):
        values = [r[key] for r in rounds if r["upstream_attempted"]]
        known = [v for v in values if type(v) is int]
        totals[key] = dict(observed=sum(known), unknown=len(values)-len(known))
    provenance = {}
    if (root / "initial").exists() or (root / "trial.json").exists():
        provenance["initial"] = initial_state(root, entry)
    if (root / "trial.json").exists():
        trial_bytes = (root / "trial.json").read_bytes()
        trial = json.loads(trial_bytes)
        if (trial["task"] != task or trial["provider_source"] != tape.get("provider_source")
                or trial["initial_snapshot_sha256"] != provenance["initial"]["snapshot_sha256"]
                or trial["submission_sha256"] != snapshot):
            raise ValueError("trial receipt belongs to a different recording or workspace")
        provenance.update(trial_sha256=digest(trial_bytes), cli_exit=trial["cli_exit"], timed_out=trial["timed_out"])
        if "input_kit_sha256" in trial:
            raw = (root / "input-kit.json").read_bytes()
            kit = json.loads(raw)
            initial = provenance["initial"]
            if (digest(raw) != trial["input_kit_sha256"] or kit["task"] != task
                    or kit["benchmark_commit"] != COMMIT or kit["protocol"] != declaration(task)
                    or any(kit[k] != initial[k] for k in ("snapshot_sha256", "instruction_sha256", "tool_volume_sha256"))
                    or kit["oracle"][declaration(task)["checker"]["path"]] != entry["oracle_sha256"]
                    or kit["linux_kernel_sha256"] != trial["linux_kernel_sha256"]):
                raise ValueError("independent recording used different starting files, checker or Linux kernel")
            provenance["independent_input"] = dict(
                kit_sha256=digest(raw), review_sha256=trial.get("input_review_sha256"),
                preparation_commit=kit["preparation_commit"], snapshot_sha256=kit["snapshot_sha256"],
                linux_kernel_sha256=trial["linux_kernel_sha256"], usr_index_sha256=kit["usr_index_sha256"],
                initrd_sha256=trial["recording_initrd_sha256"], kernel_commit=kit["kernel_commit"],
                probe_elf_sha256=kit["probe_elf_sha256"], private_usr=trial.get("task_environment", {}).get("private_usr"),
                guest_exit=trial.get("guest_exit"), qemu_status=trial.get("qemu_status"))
    return dict(schema=1, task=task, commit=COMMIT, model=tape["model"], calls_sha256=digest(tape_bytes),
                cli_sha256=log.hexdigest(), cli_events=events, submission_sha256=snapshot, artifacts=artifacts,
                checks=checks, cohort_sha256=tape.get("cohort_sha256"), provider_source=tape.get("provider_source"),
                script_sha256=script_digest(rounds), usage=totals,
                upstream_attempts=len(reservations), http_statuses=Counter(
                    str(x["http_status"] or "unknown") for x in rounds if x["upstream_attempted"]),
                hosted_steps=sum(bool(op.get("hosted")) for r in rounds for op in r.get("operations", [])),
                token_count_rule="logical-utf8-ceil4-v1", rounds=rounds, **provenance)


def save(root, task):
    result = assemble(root, task)
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=root, delete=False) as stream:
        json.dump(result, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    os.replace(stream.name, root / "recording.json")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", type=Path, help="private session with transport/, cli.jsonl, submission/ and checks/")
    parser.add_argument("--task", required=True)
    args = parser.parse_args()
    result = save(args.case, args.task)
    print(f"{args.task}: {result['upstream_attempts']} upstream attempts; {args.case / 'recording.json'}")


if __name__ == "__main__":
    main()
