#!/usr/bin/env python3
"""Index formal triggers, run segregated E1 comparisons, or reopen a complete batch."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import traceback

from cases import cases, require
from coverage_report import matrix
from evidence import digest, read, records
from isolation import private_output
from paired import checker_pins
from protocol_build import PACKAGES
from protocol_cases import matrix as probes
from protocol_check import activities
from registration import catalogue, fingerprint, points
from receipts import retry_free


def checklist():
    protocol = {pkg: [test.name for test in probes(pkg)] for pkg in PACKAGES}
    require(all(len(names) == len(set(names)) == 38 for names in protocol.values()), "protocol inventory drift")
    generated = [name for name, _ in cases(17)]
    require(generated and len(set(generated)) == len(generated), "duplicate public probe")
    ownership = {"core": ["missing", "relative", "pipeline", "workspace", "no-read"],
                 "language": ["python", "python-child"],
                 "data": ["text-search", "numeric", "jq", "sqlite", "gzip", "sed-edit", "sqlite-state"],
                 "build": ["recipe", "vim-edit", "compile-error", "proof", "proof-error"]}
    require(set(ownership) == set(protocol) and all(set(v) <= set(generated) for v in ownership.values()),
            "stale package probes")
    other = ["calibration", *(label for label, *_ in activities()), "guest-isolation"]
    require(len(set(other)) == len(other) == 17, "protocol activity inventory drift")
    return dict(protocol=protocol, extra=other, dispatch=generated, ownership=ownership, seed=17,
                worker=["private one", "private two", "isolation", "deadline"],
                prerequisites=["all owners finished", "same candidate in both repositories",
                               "review frozen registration", "exclusive VM lease"],
                separate=["standard Rust, Node, Python, interfaces, QEMU and firmware", "frozen E2 checks",
                          "protocol activity and calibration", "four ownership probes", "worker",
                          "paired guest isolation", "E0/E3/E4/E5/E6 by registered controllers",
                          "original checkers", "nested command evidence"])


def batches(items):
    """Each repeat has one fresh output per participant. No retry is a repeat."""
    for item in items:
        for repeat in (1, 2, 3):
            widths = sorted({w for r, w, d in points() if r == repeat})
            yield item["line"], repeat, widths


def directory(root, line, repeat):
    return root/f"line-{line:03d}-r{repeat}"


def write(path, data):
    with path.open("x") as stream:
        json.dump(data, stream, sort_keys=True, ensure_ascii=False, indent=2)
        stream.write("\n")


def command(args, line, repeat, widths):
    cmd = [sys.executable, "-B", str(Path(__file__).with_name("paired.py").resolve()),
           "--registration", str(args.registration), "--line", str(line), "--repeat", str(repeat),
           "--native", str(args.native), "--original", str(args.original), "--cache", str(args.cache),
           "--out", str(directory(args.out, line, repeat)), "--delay", "none", "--delay", "uniform"]
    for width in widths:
        cmd.extend(["--width", str(width)])
    if args.checker_volume:
        cmd.extend(["--checker-volume", str(args.checker_volume)])
    if getattr(args, "checker_image", None):
        cmd.extend(["--checker-image", str(args.checker_image),
                    "--checker-image-sha256", args.checker_image_sha256])
    return cmd


def reopen(root, items, pins):
    expected = {directory(root, line, repeat) for line, repeat, _ in batches(items)}
    require(set(root.glob("line-*-r*")) == expected, "extra attempt or missing participant")
    require({p.parent for p in root.rglob("report.json")} == expected, "unindexed or missing report")
    results = []
    for repeat in (1, 2, 3):
        group = [directory(root, item["line"], repeat) for item in items]
        widths = (1, 16, 128) if repeat == 1 else (1,)
        results.append(matrix(items, group, widths, ("none", "uniform"), repeat=repeat, pins=pins))
    return summarize(results)


def summarize(results):
    expected = [336, 112, 112]
    require([r["points"] for r in results] == expected, "incorrect E1 denominator")
    matched = sum(r["matched"] for r in results)
    gaps = sum(r["unverified_dispatch_lanes"] for r in results)
    counts = {field: sum(r[field] for r in results) for field in
              ("legacy_points", "byte_equal", "byte_different", "command_output_different")}
    return dict(scope="E1 registered coordinates", repetitions=results, matched=matched, requested=sum(expected),
                comparison="original-first-v1", **counts,
                unverified_dispatch_lanes=gaps, delivery="matched" if matched == sum(expected) else "incomplete",
                tools="unverified" if gaps or matched != sum(expected) else "observed")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=("index", "run", "review"))
    p.add_argument("--registration", required=True, type=Path)
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--checker-image-sha256")
    for key in ("original", "native", "cache", "checker-volume", "checker-image", "batch"):
        p.add_argument("--"+key, type=Path)
    args = p.parse_args()
    for field in ("registration", "original", "native", "cache", "checker_volume", "checker_image", "batch"):
        if path := getattr(args, field):
            setattr(args, field, path.resolve(strict=True))
    if args.action != "index" and not (args.original and args.native):
        p.error("two pinned ELF files required")
    if args.action == "review" and not args.batch:
        p.error("--batch must point at the original collection")
    if args.action == "run" and not args.cache:
        p.error("--cache must be the registered verifier cache")
    args.out = private_output(args.out)
    os.environ["AGENT_OS_REPLAY_EVIDENCE"] = str(args.registration/"replay-evidence")
    data = catalogue(args.registration, args.out/"tmp")
    items = data["bundles"]
    spec = dict(registration=data["registration"], inventory=fingerprint(data),
                planned=sum(len(widths)*2 for _, _, widths in batches(items)))
    write(args.out/"checklist.json", checklist())
    write(args.out/"index.json", data)
    print("Static index", len(items), "bundles,", len(data["commands"]), "edges,", spec["planned"], "E1 points")
    schedule = data["summary"]["schedule"]
    print("Static schedule", schedule["cells"], "cells,", schedule["arms"], "arms")
    if args.action == "index":
        return 0
    pins = dict(original=digest(args.original), native=digest(args.native), memory_mib=4096, **checker_pins(args))
    require(pins["original"] != pins["native"], "comparison image reused")
    spec["pins"] = pins
    if args.action == "run":
        write(args.out/"batch.json", spec)
        root = args.out
        with (root/"attempts.jsonl").open("x") as log:
            for line, repeat, widths in batches(items):
                def record(stage, **fields):
                    print(json.dumps(dict(line=line, repeat=repeat, stage=stage, **fields)), file=log, flush=True)
                record("start")
                rc = subprocess.run(command(args, line, repeat, widths)).returncode
                record("end", rc=rc)
    else:
        root = args.batch
        require(read(root/"batch.json") == spec, "registration or binaries changed")
    try:
        attempts = list(records(root/"attempts.jsonl"))
        for attempt in attempts:
            retry_free(attempt)
        require([(r["line"], r["repeat"], r["stage"]) for r in attempts] ==
                [(line, repeat, stage) for line, repeat, _ in batches(items) for stage in ("start", "end")],
                "missing, duplicated or retried batch stage")
        summary = reopen(root, items, pins)
        summary["failed_processes"] = sum(r["rc"] != 0 for r in attempts if r["stage"] == "end")
        if summary["failed_processes"]:
            summary.update(delivery="incomplete", tools="unverified")
        write(args.out/"comparison.json", summary)
        if summary["delivery"] != "matched":
            return 1
        return 0 if summary["tools"] == "observed" else 2
    except Exception:
        (args.out/"incomplete.txt").write_text(traceback.format_exc())
        raise


if __name__ == "__main__":
    raise SystemExit(main())
