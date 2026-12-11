"""Build, run and judge the absolute release-kernel targets in M8."""
import argparse
import asyncio
import csv
from datetime import datetime, timezone
import platform
import shlex
import sys
from pathlib import Path

from benchmarks.core import ROOT, require
from benchmarks.host_state import LIMITS
from m8.catalog import CASES
from m8.peers import gateway_toolbox
from m8.readings import assess_case
from m8.release import cpu_map, digest, freeze, save
from m8.trial import trial


def selection(names):
    selected = []
    for name in names or CASES:
        dependencies = [r.floor for r in CASES[name].rules if r.floor]
        for entry in [*dependencies, name]:
            if entry not in selected:
                selected.append(entry)
    return selected


def export(folder, summary):
    save(folder/"summary.json", summary)
    with (folder/"metrics.csv").open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(("case", "status", "field", "all_n", "all_p50", "all_p99", "clean_n", "clean_p50",
                         "clean_p99", "disturbed_n", "unknown_n", "disturbed_fraction"))
        for name, data in summary["cases"].items():
            groups = data["readings"]
            for field, total in groups["all"].items():
                clean, noisy = groups["clean"][field], groups["disturbed"][field]["n"]
                writer.writerow((name, data["status"], field, total["n"], total.get("p50"), total.get("p99"),
                                 clean["n"], clean.get("p50"), clean.get("p99"), noisy, groups["unknown"][field]["n"],
                                 noisy / total["n"] if total["n"] else None))


async def campaign(args, argv):
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    folder = (args.out or ROOT/"tests/results"/("m8-" + stamp)).resolve()
    folder.mkdir(parents=True, exist_ok=False)
    summary = dict(schema=1, host=platform.node(), command=shlex.join(["python3", "tests/bench.py", "m8", *argv]),
                   d38_limits=LIMITS, requested=selection(args.case), complete=False, cases={}, hardware_floor_ns={})
    print(f"M8 {folder}", flush=True)
    try:
        cpus = cpu_map(args.vcpu_map)
        summary["vcpu_map"] = cpus
        if args.kernel:
            elf = args.kernel.resolve(strict=True)
            build = dict(source="supplied", elf=str(elf), sha256=digest(elf),
                         wait_diagnostics=b"no-switch-wait: " in elf.read_bytes())
            save(folder/"build.json", build)
        else:
            elf, build = freeze(folder)
        summary["elf_sha256"] = build["sha256"]
        for name in summary["requested"]:
            case, runs = CASES[name], []
            directory = folder/name
            directory.mkdir()
            toolbox = gateway_toolbox(directory) if case.peer == "fixed-model" else ()
            rounds = args.rounds or (10 if case.end_to_end else 1)
            for number in range(1, rounds + 1):
                data = await trial(case, directory/f"trial-{number:03d}", elf, build, cpus,
                                   1 if case.end_to_end else args.samples, args.timeout, toolbox)
                runs.append(data)
                if data["status"] != "OK":
                    break
            result = assess_case(case, runs, summary["hardware_floor_ns"])
            if name.startswith("floor-") and result["status"] == "PASS":
                observed = result["readings"]["all"][case.fields[0]]
                summary["hardware_floor_ns"][name] = observed["min"]
            result["reproduce"] = shlex.join(["python3", "tests/bench.py", "m8", "--case", name, "--rounds", str(rounds),
                "--samples", str(args.samples), "--timeout", str(args.timeout), "--vcpu-map", ",".join(map(str, cpus)),
                *(["--kernel", str(elf)] if args.kernel else [])])
            summary["cases"][name] = result
            export(folder, summary)
            print(result["status"], name, *result["reasons"][:3], flush=True)
            if result["status"] == "FAIL":
                print("复现", result["reproduce"], flush=True)
        summary["complete"] = True
    except (OSError, ValueError, RuntimeError) as error:
        summary["error"] = str(error)
        print("FAIL", str(error), file=sys.stderr)
    export(folder, summary)
    return int(bool(summary.get("error")) or any(c["status"] == "FAIL" for c in summary["cases"].values()))


def main(argv):
    parser = argparse.ArgumentParser(prog="python3 tests/bench.py m8", description=__doc__)
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--kernel", type=Path, help="measure this exact ELF and record its SHA-256")
    parser.add_argument("--case", action="append", choices=CASES)
    parser.add_argument("--out", type=Path, help="new results directory")
    parser.add_argument("--vcpu-map", help="eight host CPU numbers in guest vCPU order")
    parser.add_argument("--rounds", type=int, help="independent boots per case (default 1, end-to-end 10)")
    parser.add_argument("--samples", type=int, default=10_000, help="requested samples per metric per microbenchmark boot")
    parser.add_argument("--timeout", type=int, default=3600, help="seconds per boot")
    args = parser.parse_args(argv)
    if args.list:
        for case in CASES.values():
            print(case.name, case.entry, case.target)
        return 0
    require(args.samples > 0 and args.timeout > 0 and (args.rounds is None or args.rounds > 0), "次数与超时须为正整数")
    return asyncio.run(campaign(args, argv))
