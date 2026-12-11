#!/usr/bin/env python3
"""Interleave ordinary Linux and partial sched_ext tasks in the same boot."""

import argparse
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys

HERE = Path(__file__).resolve().parent


def summary(blocks):
    rows = []
    for case in ("chain", "fan", "oversubscribed"):
        measured = [row for block in blocks for row in block if row["workload"] == case]
        samples = [v for row in measured for v in row["samples_ns"]]
        ranked = sorted(samples)
        median = statistics.median(samples)
        migrations = [r["migrations"] for r in measured]
        rows.append(dict(
            workload=case, policy=measured[0]["policy"], burners=measured[0]["burners"],
            rounds=len(samples), useless_wakes=sum(r["useless_wakes"] for r in measured),
            p50_ns=median, p99_ns=ranked[math.ceil(len(ranked) * .99) - 1],
            mad_ns=statistics.median(abs(v - median) for v in samples),
            block_p99_ns=[r["p99_ns"] for r in measured], samples_ns=samples,
            migrations=sum(migrations) if None not in migrations else None,
            accounting={k: sum(row["accounting"][k] for row in measured) for k in measured[0]["accounting"]},
        ))
        if all("phases_ns" in r for r in measured):
            phases = [p for r in measured for p in r["phases_ns"]]
            ordered = sorted(zip(samples, phases, strict=True), key=lambda pair: pair[0])
            tail = ordered[-math.ceil(len(ordered) * .05):]
            rows[-1]["slowest_5pct_phase_median_ns"] = dict(zip(
                ("notification_to_work", "work", "work_to_reply"),
                map(statistics.median, zip(*(phase for _, phase in tail), strict=True)), strict=True))
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=8)
    parser.add_argument("--rounds", type=int, default=50)
    parser.add_argument("--phases", action="store_true", help="include send-to-work, work and return times in raw blocks")
    args = parser.parse_args()
    if min(args.pairs, args.rounds) < 1:
        parser.error("pairs and rounds must be positive")
    modes = {"off": [], "on": []}
    order = []
    for pair in range(args.pairs):
        for mode in (("off", "on") if pair % 2 == 0 else ("on", "off")):
            stem = f"block-{pair:02}-{mode}"
            order.append(stem)
            raw = args.out / (stem + ".json")
            subprocess.run([sys.executable, HERE / "launch.py", "run", "--out", args.out / stem,
                            "--scheduler", mode, "--", sys.executable, HERE / "microbench.py",
                            "--rounds", str(args.rounds), "--out", raw, *(["--phases"] if args.phases else [])], check=True)
            rows = json.loads(raw.read_text())
            if ([r["workload"] for r in rows] != ["chain", "fan", "oversubscribed"]
                    or any(r["policy"] != (7 if mode == "on" else 0) or r["rounds"] != args.rounds for r in rows)):
                raise ValueError(f"incomplete workload or wrong Linux policy in {raw}")
            modes[mode].append(rows)
    for mode, name in [("off", "linux"), ("on", "scx")]:
        (args.out / (name + ".json")).write_text(json.dumps(summary(modes[mode])) + "\n")
    meta = dict(boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                release=os.uname().release, vcpus=len(os.sched_getaffinity(0)),
                order=order, rounds_per_block=args.rounds)
    (args.out / "micro.json").write_text(json.dumps(meta) + "\n")


if __name__ == "__main__":
    main()
