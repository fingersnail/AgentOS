"""Map registered cases to real guest drivers and keep their native witnesses."""

import asyncio
from collections import Counter
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

from benchmarks import host_state
from d57 import run as d57
from m8 import peers, trial as m8_trial
from m8.catalog import CASES as M8
from .host import assess_launcher, runner_script
from .images import FUNCTIONAL, ROOT, git, save


def shared_m8_driver():
    """Identify the landed host implementation used for every M8 image."""
    from benchmarks.artifacts import digest_file
    driver = git("merge-base", "HEAD", "main")
    directory = ROOT / "tests/m8"
    if (Path(m8_trial.__file__).resolve().parent != directory or
            Path(peers.__file__).resolve().parent != directory or peers.ROOT != ROOT):
        raise ValueError("M8 driver and receivers must come from the joint runner checkout")
    subprocess.run(["git", "merge-base", "--is-ancestor", "9e7a21a4", driver], cwd=ROOT, check=True)
    subprocess.run(["git", "diff", "--quiet", driver, "--", "tests/m8"], cwd=ROOT, check=True)
    return dict(commit=driver, tree=git("rev-parse", driver + ":tests/m8"),
                replay_receiver_sha256=digest_file(directory / "replay.mjs"))


def m8(case, folder, elf, cpus, timeout, fixtures):
    name = case["name"]
    entry = M8["boot" if (name.startswith("boot-") or name == "m8-boot") else name]
    options = fixtures.get(name, [])
    work = folder / "guest"
    result = asyncio.run(
        m8_trial.trial(
            entry,
            work,
            Path(elf["path"]),
            elf,
            cpus,
            case["samples"],
            timeout,
            options,
            defer_gateway=name == "gateway128",
        )
    )
    if result["status"] == "COLLECTED":
        from benchmarks.artifacts import digest_file
        result["capture_sha256"] = {name: digest_file(work/name) for name in ("tasks.json","replies.json","provider.jsonl")}
        return result
    return checked_m8(case, folder, result)


def checked_m8(case, folder, result):
    name = case["name"]
    entry = M8["boot" if (name.startswith("boot-") or name == "m8-boot") else name]
    work = folder / "guest"
    bins = result["bins"]
    errors = []
    if result["status"] == "OK":
        for field in {k for gate in case["gates"] for k in (gate["field"], gate["reference"]) if k}:
            n = sum(bins[field].values())
            if n < case["samples"] or (entry.end_to_end and n != 1):
                raise ValueError(f"{field}: expected {case['samples']} samples, got {n}")
        if name == "word-call":
            counts = bins["uncovered_word_interfaces"]
            samples = case["samples"]
            lines = [line for line in (work / "serial.log").read_text(errors="replace").splitlines()
                     if line.startswith("word interfaces ")]
            known = (counts == {1: samples} and bins["non_native_calls"] == {0: samples}
                     and sum(bins["call_ns"].values()) == samples
                     and lines == ['word interfaces ["clock.now", "linux.ptmx"], uncovered ["linux.ptmx"]'])
            result["word_coverage"] = dict(rule="Q540", measured="clock.now",
                                           observed=sorted(counts.items()), witness=lines,
                                           original_expected=0, known_limitation=known)
        for rule in entry.rules:
            if name == "gateway128" and case.get("protocol") and rule.field in ("valid_outputs", "reference_equal"):
                continue  # Pair-level Q513 and Q499 use original per-delivery evidence.
            if name == "word-call" and rule.field == "uncovered_word_interfaces" and result["word_coverage"]["known_limitation"]:
                continue
            if rule.stat == "each" and set(bins[rule.field]) != {rule.limit}:
                errors.append(f"{rule.field}: expected {rule.limit}, observed {sorted(bins[rule.field])}")
        if name == "gateway128":
            answers = []
            for i in range(128):
                from .checker import original_check
                answers.append(original_check(work / "grades" / str(i), case.get("clock_rules", {})))
            save(folder / "checks.json", answers)
    return dict(result, semantics=errors)


def finish_gateway(case, folder, receipt):
    from benchmarks.artifacts import digest_file
    from q1.terminalbench import CACHE, catalog, scale_batch
    work = folder / "guest"
    for name, sha in receipt["capture_sha256"].items():
        if digest_file(work/name) != sha:
            raise ValueError(f"{work/name}: gateway capture changed before grading")
    counts = peers.grade_gateway(work, scale_batch(catalog(CACHE), None, 17, 128), deferred=True)
    if set(counts) != set(M8["gateway128"].host_fields):
        raise ValueError("incomplete gateway host fields")
    bins = {k: Counter(dict(v)) for k,v in receipt["bins"].items()}
    bins.update({k: Counter({v: 1}) for k,v in counts.items()})
    result = checked_m8(case, folder, dict(status="OK", bins=bins))
    result["bins"] = {k: sorted(v.items()) for k,v in result["bins"].items()}
    report = json.loads((work/"trial.json").read_bytes())
    report.update(status="OK", host_fields=counts, counts={k:sum(v.values()) for k,v in bins.items()},
                  field_sources={k:"host" if k in counts else "guest" for k in M8["gateway128"].fields})
    save(work/"trial.json", report)
    return result


def wake(case, folder, elf, cpus, timeout):
    work = folder / "guest"
    work.mkdir()
    args = SimpleNamespace(kernel=elf["path"], accel="kvm", timeout=timeout, runner=runner_script(work, cpus))
    report, errors = {}, []
    before = host_state.snapshot(work)
    try:
        d57.run_case(args, "wake-windows", work, report)
    except ValueError as err:
        if len(report.get("samples", ())) != 5:
            raise
        errors.append(str(err))
    after = host_state.snapshot(work)
    report.update(assess_launcher(work, cpus, before, after), before=before, after=after)
    save(work / "trial.json", report)
    levels = [row["usage"]["heap"]["used_bytes"] for row in report["samples"]]
    return dict(
        status="OK",
        host_class=report["host"]["status"],
        semantics=errors,
        used_bytes=levels,
        bins={"heap_growth_bytes": Counter(value - levels[0] for value in levels)},
    )


def measure(case, folder, elf, cpus, timeout, fixtures):
    if case["driver"] == "python":
        from .python_first import measure_first
        return measure_first(folder, elf, cpus, timeout)
    if case["driver"] == "m8":
        return m8(case, folder, elf, cpus, timeout, fixtures)
    if case["driver"] == "d57":
        return wake(case, folder, elf, cpus, timeout)
    if case["driver"] == "q4":
        from .q4 import measure_q4

        return measure_q4(case, folder, elf, cpus, timeout)
    from .end_to_end import measure_tasks

    return measure_tasks(case, folder, elf, cpus, timeout, fixtures)
