"""Export one rebuttal reproduction archive without starting any guests."""
from collections import Counter
import argparse
import csv
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory

from repro import diagnostics, digest_file, read, timing_issues
from freeze import IDENTITY, cell_identity, verify
from campaigns.rebuttal import observed_work, waiting_memory
from campaigns.rebuttal.quality_check import pair_evidence
from campaigns.rebuttal.phases import inventory, state
from q1.clock_fields import compare_gateway_deliveries

PHASE_FIELDS = ["capture_status", "grading_status", "grading_attempt", "grading_reason"]
CLOCK_COLUMNS = ["experiment", "key", "task", "configuration", "lane", "side", "rule",
                 "value", "raw_sha256", "file_sha256", "masked_file_sha256", "masked_sha256"]
OOM_COLUMNS = ["experiment", "key", "side", "memory_mib", "guest_exit_code", "pid", "uid",
               "comm", "anon_rss_kib", "oom_line", "victim_line", "serial", "serial_sha256", "receipt_sha256"]
OOM_CONTEXT = re.compile(rb"^\[\s*[\d.]+\]\s+oom-kill:(.*),pid=(\d+),uid=(\d+)\b")
OOM_VICTIM = re.compile(rb"^\[\s*[\d.]+\]\s+Out of memory: Killed process (\d+) \((.*)\) "
                        rb"total-vm:\d+kB, anon-rss:(\d+)kB, file-rss:\d+kB, shmem-rss:\d+kB, UID:(\d+)\b")


def global_oom_victims(serial):
    """Pair a kernel selection with its victim only within one guest boot."""
    if serial.is_symlink():
        raise ValueError(f"unexpected serial log link at {serial}")
    contexts = {}
    victims = []
    with serial.open("rb") as stream:
        for number, line in enumerate(stream, 1):
            if context := OOM_CONTEXT.match(line):
                key = context[2], context[3]
                if b"global_oom" in context[1].split(b","):
                    contexts[key] = number
                else:
                    contexts.pop(key, None)
            elif victim := OOM_VICTIM.match(line):
                oom = contexts.pop((victim[1], victim[4]), None)
                if oom is not None:
                    victims.append(dict(pid=int(victim[1]), uid=int(victim[4]),
                                        comm=victim[2].decode(errors="replace"), anon_rss_kib=int(victim[3]),
                                        oom_line=oom, victim_line=number))
    if victims:
        checksum = digest_file(serial)
        for row in victims:
            row.update(serial_sha256=checksum)
    return victims


def linux_guest_oom(folder, receipt):
    if receipt.get("deployment_type") != waiting_memory.DEPLOYMENT or receipt["status"] != "failed":
        return []
    serial = folder / "serial.log"
    tree = folder / "guest-tree.json"
    if not tree.is_file() or not serial.is_file() or not (guest_exit := read(tree).get("exit_code")):
        return []
    victims = global_oom_victims(serial)
    if victims:
        memory = read(folder / "deployment.json").get("memory_mib")
        for row in victims:
            row.update(memory_mib=memory, guest_exit_code=guest_exit)
    return victims


def replay_guest_oom(pair):
    """The E1 collector can report success after a workload child was killed."""
    data = pair / "data"
    receipt_sha = None
    for serial in sorted(data.glob("linux/round-*/guest/cells/*/console.log")):
        if serial.resolve() != pair.resolve() / serial.relative_to(pair):
            raise ValueError(f"unexpected replay console link at {serial}")
        victims = global_oom_victims(serial)
        if not victims:
            continue
        exit_file = serial.parent / "guest-exit"
        if exit_file.is_symlink():
            raise ValueError(f"unexpected replay metadata link at {serial}")
        guest_exit = int(exit_file.read_text()) if exit_file.is_file() else None
        if receipt_sha is None:
            steps = data / "steps.json"
            receipt = pair / "receipt.json"
            if steps.is_symlink() or receipt.is_symlink():
                raise ValueError(f"unexpected replay metadata link at {pair}")
            receipt_sha = digest_file(receipt)
            memory = None
            for step in read(steps) if steps.is_file() else []:
                command = step.get("command", [])
                if step["side"] == "linux" and "--memory-mib" in command:
                    memory = int(command[command.index("--memory-mib") + 1])
        for row in victims:
            yield serial, dict(row, memory_mib=memory, guest_exit_code=guest_exit, receipt_sha256=receipt_sha)


def snapshot(cell, snapshots, registered=False):
    phase = state(cell)
    if not phase and registered and not cell.exists():
        phase = dict(capture="pending", grading="not-run")
    if not phase:
        return cell, {}
    fields = dict(capture_status=phase["capture"], grading_status=phase["grading"],
                  grading_attempt=phase.get("attempt"), grading_reason=phase.get("reason"))
    if "seal_sha256" not in phase:
        snapshots[cell] = (cell, phase)
        return cell, fields
    raw = cell / "raw"
    seal = cell / "capture-seal.json"
    if digest_file(seal) != phase["seal_sha256"] or inventory(raw) != read(seal)["files"]:
        raise ValueError(f"{cell}: capture differs from seal")
    # Pin the view by attempt number. Another worker may atomically advance
    # current while the exporter is reading a long measurement table.
    view = raw
    if phase["grading"] in ("complete", "failed"):
        attempt = cell / "score-attempts" / str(phase["attempt"])
        if (attempt / "cell/result.json").is_file():
            result = read(attempt / "cell/result.json")
            if result.get("stage", result.get("status")) != "awaiting-grade":
                view = attempt / "cell"
        elif phase["grading"] == "complete":
            raise ValueError(f"{cell}: completed grading has no result")
    snapshots[cell] = (view, phase)
    return view, fields


def outcome(status, phases):
    if not phases or phases["grading_status"] == "complete":
        return status
    if phases["capture_status"] != "sealed":
        return "capture-" + phases["capture_status"]
    return "grading-" + phases["grading_status"]


def table(path, fields, rows):
    with path.open("w", newline="") as out:
        writer = csv.DictWriter(out, fields, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(rows)


def clock_rows(exp, key, task, configuration, proofs, sides):
    for proof in proofs:
        for side in sides:
            yield dict(experiment=exp, key=key, task=task, configuration=configuration,
                       lane=proof["lane"], side=side, rule=json.dumps(proof["rule"], sort_keys=True), **proof[side])


def e1_clocks(source, key, protocol):
    from q1.bundle_compare import compare, recheck_pair
    pair = read(source)
    saved = pair["metrics"]
    if "comparison" in pair or any("comparison" in row for row in saved):
        for row in recheck_pair(source.parent, pair):
            config = "/".join(row[k] for k in ("cli", "scheduler", "interpreter"))
            yield from clock_rows("E1", key, pair["task"], config, row.get("clock_fields", []),
                                  ("linux", "gateway"))
        return
    if not any(r.get("clock_fields") or protocol and r.get("clock_only") for r in saved):
        return
    first = saved[0]
    observed = compare(source.parent / "gateway", source.parent / "linux", first["width"],
                       first["round"], save_reports=False)
    def clock_view(metrics):
        return {(r["cli"], r["scheduler"], r["interpreter"]): (r["byte_equal"], r["clock_only"], r.get("clock_fields", []))
                for r in metrics}
    verified = clock_view(observed)
    if len(verified) != len(saved) or verified != clock_view(saved):
        raise ValueError(f"E1/{key}: archived clock-field evidence differs from the original deliveries")
    for config, (_, _, proofs) in verified.items():
        yield from clock_rows("E1", key, pair["task"], "/".join(config), proofs, ("linux", "gateway"))


def campaign_tables(root, reg, stage, snapshots=None):
    coverage, trials, measurements, clocks, windows = [], [], [], [], []
    if snapshots is None:
        snapshots = {}
    build = None
    manifest = root / "kernel-build.json"
    if manifest.exists() or any(k in reg for k in (*IDENTITY, "kernel_build_sha256", "image_roles")):
        build = verify(read(manifest))
        if (verify(reg) != build or digest_file(manifest) != reg.get("kernel_build_sha256")
                or reg.get("elf_sha256") != build["stock_elf_sha256"]):
            raise ValueError("campaign and frozen build identities differ")
    fields = [*IDENTITY, "image_role", "elf_sha256"]
    if build and "execution" in build:
        fields.append("execution")
    waiting = reg.get("waiting_memory", {})
    if waiting != waiting_memory.registration(reg["jobs"]):
        raise ValueError("E5 waiting-memory contract differs from registered arms")
    waiting_rows = []
    oom_rows = []
    work_rows = []
    for exp, key, arms in reg["jobs"]:
        measured = arms and (exp in ("E1", "E2") or exp == "E6" and key.startswith(("model-io-","native-")))
        path, phases = snapshot(root / exp / key, snapshots, reg.get("phase_protocol") and measured)
        published = not phases or phases["capture_status"] in ("sealed", "failed") and (path / "result.json").is_file()
        result = read(path / "result.json") if published and (path / "result.json").is_file() else {}
        status = outcome(result.get("status", "missing"), phases)
        issues = timing_issues(path, exp, arms, reg.get("cpus", [])) if result else {}
        if status == "complete" and issues:
            status = "timing-ineligible"
        cell = cell_identity(build, exp, key) if build else dict(elf_sha256=reg["elf_sha256"])
        if build:
            if reg["image_roles"].get(f"{exp}/{key}") != cell["image_role"] or (
                    result and any(result.get(k) != v or k not in result for k,v in cell.items())):
                raise ValueError(f"{exp}/{key}: result differs from frozen build or registered image role")
            if exp == "E2" and status == "complete":
                actual = pair_evidence(path, key, arms, reg["checker_image_sha256"], reg["smoke"])
                if actual != result.get("quality"):
                    raise ValueError(f"{exp}/{key}: paired quality verdicts differ")
        work_reason = None
        restored = set()
        if reviewed := observed_work.review(path, exp, key, arms, reg.get("cpus"), result):
            derived, work_reason, samples, restored = reviewed
            if derived != "complete" or not issues:
                status = derived
            work_rows.extend(dict(experiment=exp, key=key, **row) for row in samples)
        replay_pair = exp == "E6" and key.startswith(("native-", "model-io-"))
        if replay_pair and reg.get("cpus") and result.get("status") in ("complete", "timing-ineligible", "failed"):
            finished = all((path/side/"receipt.json").is_file()
                           and (receipt := read(path/side/"receipt.json")).get("status") == "complete"
                           and receipt.get("exit_code") == 0 for side, _ in arms)
            if status in ("complete", "timing-ineligible") and not finished:
                raise ValueError(f"E6/{key}: replay pair lacks successful arm receipts")
            if arms and finished and (not phases or phases["grading_status"] in ("complete", "failed")):
                from model_pair import replay_pair_result
                checked, actual = replay_pair_result(path, key, arms, cell["elf_sha256"], reg["cpus"])
                # Older graders returned a failure or withheld the ratio when the host was busy.
                # Reconstruct it only from both original graded deliveries and their workload clocks.
                if checked != "failed":
                    if result.get("status") == "complete":
                        for k, v in actual.items():
                            if k not in ("timing_issues",) and result.get(k) is not None and result[k] != v:
                                raise ValueError(f"E6/{key}: archived comparison differs from the deliveries or timing")
                    issues = actual.get("timing_issues", {})
                    status, result = checked, dict(result, **actual)
                elif status in ("complete", "timing-ineligible"):
                    raise ValueError(f"E6/{key}: {actual.get('reason')}")
                if checked != "failed":
                    for side, command in arms:
                        width = int(command[command.index("--width") + 1])
                        arm = diagnostics(path / side, width)
                        file = path / side / "data/trial.json"
                        work_rows.append(dict(experiment=exp, key=key, side=side, unit="graded deliveries",
                                              expected=width, completed=arm["valid"], metric="wall_ns", value=arm["wall_ns"],
                                              file="data/trial.json", sha256=digest_file(file)))
                    if key.startswith("native-"):
                        clocks.extend(clock_rows(exp, key, key[7:].rsplit("-",1)[0], "",
                                                 actual["delivery"].get("clock_fields", []), ("B","A")))
                    else:
                        task = key.removeprefix("model-io-").rsplit("-", 2)[0]
                        clocks.extend(clock_rows(exp, key, task, "", actual.get("clock_fields", []), ("on","off")))
        coverage.append(dict(**cell, **phases, experiment=exp, key=key, status=status, work_reason=work_reason, expected_arms=len(arms),
                             timing_issues=json.dumps(issues, sort_keys=True) if issues else None,
                             off_over_on=result.get("off_over_on") if status == "complete" else None,
                             a_over_b=result.get("a_over_b") if status == "complete" else None))
        if not published:
            continue
        shared_trace = exp == "E3" and any("{trace-plan}" in command for _, command in arms)
        trace_sha = digest_file(path/"paired-trace.json") if shared_trace and status == "complete" else None
        for side, _ in arms:
            waiting_peer = exp == "E5" and key in waiting.get("cells", {}) and side == "linux-clis"
            folder = path / side
            file = folder / "receipt.json"
            if not file.is_file():
                if build and status == "complete":
                    raise ValueError(f"{exp}/{key}/{side}: complete cell has no receipt")
                if waiting_peer:
                    waiting_rows.extend(waiting_memory.rows(key, waiting, folder, {}))
                continue
            row = read(file)
            if trace_sha and row.get("trace_plan_sha256") != trace_sha:
                raise ValueError(f"{key}/{side}: trace plan differs from its receipt")
            if (row["elf_sha256"],row["adapter_commit"],row["experiment"],row["side"],row["key"]) != (
                    cell["elf_sha256"],reg["adapter_commit"],exp,side,key) or any(
                        k not in row or row[k] != v for k,v in cell.items()):
                raise ValueError(f"{exp}/{key}/{side}: receipt identity differs")
            if build and status == "complete" and row["status"] != "complete" and side not in restored:
                raise ValueError(f"{exp}/{key}/{side}: complete cell has a failed arm")
            guest = row.get("guest_tree", {})
            outer = row.get("qemu_window", {})
            receipt_sha = digest_file(file)
            trials.append(dict(row, **guest, **phases, observed_status="complete" if side in restored else row["status"], qemu_cpu_ns=outer.get("qemu_cpu_ns"),
                               d71_causes=json.dumps(outer["causes"]) if outer else None,
                               receipt_sha256=receipt_sha))
            for name, checksum in row["evidence"].items():
                source = (folder / name).resolve(strict=True)
                if not source.is_relative_to(folder) or digest_file(source) != checksum:
                    raise ValueError(f"{exp}/{key}/{side}: evidence differs at {name}")
                base = dict(**cell, **phases, experiment=exp, key=key, side=side, file=source.relative_to(root), sha256=checksum)
                if exp == "E1" and status == "complete" and name == "data/pair.json":
                    clocks.extend(e1_clocks(source, key, reg.get("clock_protocol")))
                    if reg.get("profile_suite") == "C+":
                        for metric in read(source)["metrics"]:
                            phases_ns = metric["gateway_phases_ns"]
                            if sum(phases_ns[k] for k in ("entry", "first_to_last_model", "tail")) != metric["gateway_W_ns"]:
                                raise ValueError(f"{key}: gateway phases do not sum to the measured workload window")
                            config = "/".join(metric[k] for k in ("cli", "scheduler", "interpreter"))
                            windows.extend(dict(base, configuration=config, metric=k, unit="ns", value=v)
                                           for k, v in phases_ns.items())
                if exp == "E3" and status == "complete" and source.name == "cpu-profile.json":
                    profile = read(source)
                    guest = dict(arms)["guest"]
                    if profile["profile"] != "cpu" or profile["agents"] != int(guest[guest.index("--size")+1]):
                        raise ValueError(f"{key}: CPU profile differs from the registered guest trace")
                    for service, counters in profile["counters"].items():
                        windows.extend(dict(base, configuration="guest", metric=service, unit=unit, value=value)
                                       for unit, value in counters.items())
                if source.suffix == ".csv":
                    with source.open(newline="") as stream:
                        for number, record in enumerate(csv.DictReader(stream), start=1):
                            measurements.append(dict(base, row=number, values=json.dumps(record, ensure_ascii=False)))
                else:
                    measurements.append(base)
            if waiting_peer:
                waiting_rows.extend(waiting_memory.rows(key, waiting, folder, dict(row, status="complete") if side in restored else row))
            for victim in linux_guest_oom(folder, row):
                oom_rows.append(dict(experiment=exp, key=key, side=side, serial=(folder / "serial.log").relative_to(root),
                                     receipt_sha256=receipt_sha, **victim))
            if exp == "E1" and side == "pair":
                # Offline grading can replace the pair receipt. Bind each
                # kernel event to the original capture and its own console.
                cell_dir = root / exp / key
                capture = cell_dir / "raw" / side if (cell_dir / "capture-seal.json").is_file() else folder
                for serial, victim in replay_guest_oom(capture):
                    oom_rows.append(dict(experiment=exp, key=key, side=side, serial=serial.relative_to(root), **victim))
    if work_rows:
        table(stage / "observed-work.csv", ["experiment","key","side","variant","trial","attempt","seed","workload",
              "unit","expected","completed","logical_calls","wire_calls","input_tokens","output_tokens","metric","value",
              "relative_to_guest","relative_to_full","rss_bytes","outcome","file","sha256"], work_rows)
    if oom_rows:
        table(stage / "linux-guest-oom.csv", OOM_COLUMNS, oom_rows)
        # A nested supervisor can exit successfully even when its command
        # was killed. Surface the evidence without changing the recorded exit,
        # attributing an unrelated grading error or discarding other causes.
        kills = Counter((r["experiment"], r["key"]) for r in oom_rows)
        for row in coverage:
            count = kills[row["experiment"], row["key"]]
            if count and row["status"] in ("failed", "capture-failed") and not row["work_reason"]:
                unit = "kill" if count == 1 else "kills"
                row["work_reason"] = f"Linux guest global OOM observed ({count} confirmed {unit})"
    if waiting_rows:
        table(stage / "sleep-memory.csv", waiting_memory.FIELDS, waiting_rows)
    fields += PHASE_FIELDS
    table(stage / "coverage.csv", ["experiment","key",*fields,"status","expected_arms","off_over_on","a_over_b","timing_issues","work_reason"], coverage)
    table(stage / "trials.csv", ["experiment","key","side",*fields,"adapter_commit","status","observed_status",
                                "exit_code","capture_exit_code","elapsed_ns","grading_ns","deployment_type","peak_tree_rss_bytes","peak_tree_pss_bytes",
                                "tree_cpu_ns","cpu_stat","qemu_cpu_ns","d71_causes","receipt_sha256"], trials)
    table(stage / "measurements.csv", ["experiment","key","side",*fields,"file","sha256","row","values"], measurements)
    if clocks:
        table(stage / "clock-fields.csv", CLOCK_COLUMNS, clocks)
    if windows:
        table(stage / "profile-windows.csv", ["experiment","key","side","configuration","metric","unit","value",
                                             "elf_sha256","file","sha256"], windows)
    lines = ["# Campaign coverage", "", "| Experiment | Outcome | Cells |", "|---|---|---:|"]
    for exp in sorted({r["experiment"] for r in coverage}):
        counts = Counter(r["status"] for r in coverage if r["experiment"] == exp)
        lines.extend(f"| {exp} | {status} | {count} |" for status, count in sorted(counts.items()))
    (stage / "TABLES.md").write_text("\n".join(lines) + "\n")


def export(root, out, page_samples=(), input_review=None):
    snapshots = {}
    reg = read(root / "registration.json")
    if input_review and ("jobs" not in reg or not reg.get("inventory_sha256")):
        raise ValueError("input coverage requires a campaign registered with a terminal inventory")
    if "jobs" in reg:
        out.parent.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory(dir=out.parent) as tmp:
            stage = Path(tmp) / "tables"
            stage.mkdir()
            campaign_tables(root, reg, stage, snapshots)
            if input_review:
                from campaigns.rebuttal.review_inputs import write_tables
                write_tables(stage, read(input_review), reg, input_review.parent)
            seal(root, stage, out, snapshots, page_samples)
        return
    coverage, trials, pairs, clocks = [], [], [], []
    for task in reg["tasks"]:
        view, phases = snapshot(root / task, snapshots, reg.get("phase_protocol"))
        result = view / "result.json"
        published = not phases or phases["capture_status"] in ("sealed", "failed") and result.is_file()
        item = read(result) if published and result.is_file() else {}
        base = dict(task=task, width=reg["width"], elf_sha256=reg["elf_sha256"],
                    adapter_commit=reg["adapter_commit"], slot=reg["slot"], delay=reg["delay"], **phases)
        status = outcome("passed" if item.get("passed") else item.get("stage", "failed" if item else "missing"), phases)
        coverage.append(dict(base, status=status))
        if not published:
            continue
        if phases and not item.get("arms"):
            for file in sorted(view.glob("*/capture-stage.json")):
                raw = diagnostics(file.parent, reg["width"])
                trials.append(dict(base, side=file.parent.name, capture_rc=read(file)["capture"].get("rc"),
                                   delivered=raw["delivered"], wall_ns=raw["wall_ns"], missing_stage="checker"))
        for side, arm in item.get("arms", {}).items():
            folder = view / side
            actual = diagnostics(folder, reg["width"])
            if any(arm.get(k) != v for k,v in actual.items() if k != "session_ns"):
                raise ValueError(f"{task}/{side}: raw diagnostic differs")
            load = read(folder / "load.json") if (folder / "load.json").exists() else {}
            trials.append(dict(base, side=side, delivered=actual["delivered"], valid=actual["valid"],
                               wall_ns=actual["wall_ns"], reason=actual["reason"],
                               d71=json.dumps(load.get("causes")), missing_stage=arm["missing_stage"],
                               capture_rc=arm["stages"].get("capture", {}).get("rc"),
                               checker_rc=arm["stages"].get("checker", {}).get("rc")))
        if "answers_matched" in item:
            ratio = item["off_over_on"]
            if item["answers_matched"] and (reg.get("clock_protocol") or item.get("clock_fields")):
                on, off = (item["arms"][side] for side in ("on", "off"))
                proofs = compare_gateway_deliveries(view, task, on["script_sha256"],
                                                    on["answers_sha256"], off["answers_sha256"])
                if proofs != item.get("clock_fields", []):
                    raise ValueError(f"{task}: clock-field evidence differs from the original deliveries")
                clocks.extend(clock_rows("repro", task, task, "", proofs, ("on", "off")))
            observed = item.get("arms", {})
            if item["answers_matched"] and all(observed.get(s, {}).get("valid_trial") for s in ("on", "off")):
                walls = {}
                for side in ("on", "off"):
                    folder = view / side
                    placement = read(folder / "placement.json") if (folder / "placement.json").is_file() else {}
                    arm = diagnostics(folder, reg["width"])
                    if (placement.get("assigned") == reg.get("timing_cpus") and arm["valid"] == reg["width"]
                            and arm["delivered"] == reg["width"] and arm["wall_ns"] and arm["wall_ns"] > 0):
                        walls[side] = arm["wall_ns"]
                ratio = walls["off"] / walls["on"] if len(walls) == 2 else None
            else:
                ratio = None
            pairs.append(dict(base, matched=item["answers_matched"], off_over_on=ratio))
    out.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=out.parent) as tmp:
        stage = Path(tmp) / "tables"
        stage.mkdir()
        common = ["task","width","delay","slot","elf_sha256","adapter_commit",*PHASE_FIELDS]
        table(stage / "coverage.csv", [*common,"status"], coverage)
        table(stage / "trials.csv", [*common,"side","capture_rc","checker_rc","delivered","valid",
                                     "wall_ns","d71","missing_stage","reason"], trials)
        table(stage / "pairs.csv", [*common,"matched","off_over_on"], pairs)
        if clocks:
            table(stage / "clock-fields.csv", CLOCK_COLUMNS, clocks)
        lines = ["# Reproduction results", "", "| Task | Width | Outcome |", "|---|---:|---|",
                 *(f"| {r['task']} | {r['width']} | {r['status']} |" for r in coverage)]
        (stage / "TABLES.md").write_text("\n".join(lines) + "\n")
        seal(root, stage, out, snapshots, page_samples)


def seal(root, stage, out, snapshots, page_samples=()):
    if page_samples:
        from campaigns.rebuttal.page_metrics import write_pages
        write_pages(stage, page_samples, table)
    hashes = {}
    def collect(folder):
        for p in sorted(folder.iterdir()):
            if p == out or p == stage.parent or p.name == ".capture-state" or p.name.startswith(".sealing-"):
                continue
            if p in snapshots:
                view, status = snapshots[p]
                if "seal_sha256" not in status:
                    continue
                for name in ("raw", "capture-seal.json"):
                    source = p / name
                    if source.is_dir():
                        collect(source)
                    else:
                        hashes[str(source.relative_to(root))] = digest_file(source)
                if view != p / "raw":
                    collect(view)
                resource = p / "capture-resource.json"
                if resource.is_file():
                    hashes[str(resource.relative_to(root))] = digest_file(resource)
            elif p.is_dir() and not p.is_symlink():
                if not (p / "capture-seal.json").exists():
                    collect(p)
            elif p.is_file():
                hashes[str(p.relative_to(root))] = digest_file(p)
    collect(root)
    if snapshots:
        (stage / "phases.json").write_text(json.dumps({str(p.relative_to(root)): status
            for p, (_, status) in snapshots.items()}, indent=2) + "\n")
    (stage / "integrity.json").write_text(json.dumps(dict(raw=hashes, tables={
        p.name:digest_file(p) for p in sorted(stage.iterdir())}), indent=2) + "\n")
    stage.rename(out)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--input-review", type=Path, help="add the reviewed task denominator for this inventory and build")
    parser.add_argument("--page-sample", nargs=2, action="append", default=[], metavar=("LABEL", "RECEIPT"),
                        help="include an original Linux process-batch JSON or tool-volume serial sample (repeatable)")
    args = parser.parse_args()
    export(args.archive.resolve(), args.out.resolve(), args.page_sample, args.input_review)
