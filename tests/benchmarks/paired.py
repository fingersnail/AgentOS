"""Alternate paired kernels and evaluate Q284 from the archived idle-dispatch samples."""
import argparse
import json
from pathlib import Path

from benchmarks.artifacts import csv_rows, read_json
from benchmarks.core import nearest_rank, require
from q1_trace import write


def alternating_pair(index):
    return ("baseline", "current") if index % 2 == 0 else ("current", "baseline")


def q284_pass(baseline_ns, candidate_ns):
    return 10 * candidate_ns <= 11 * baseline_ns or candidate_ns - baseline_ns <= 1000


def q284_idle(folder):
    pooled = {"A": [], "B": []}
    pairs = []
    for pair in range(1, 9):
        readings = {}
        for side in pooled:
            trial = folder / str(pair) / side
            path = trial / "activity.csv"
            rows = csv_rows(path)
            require(len(rows) == 4096, f"{path}: expected 4096 dispatch samples, got {len(rows)}")
            delays = []
            for index, row in enumerate(rows):
                require(row["target"] == "halted" and int(row["sample"]) == index,
                        f"{path}: expected halted sample {index}, got {row}")
                delay = int(row["running_ns"]) - int(row["enqueue_ns"])
                require(delay >= 0, f"{path}: negative dispatch time for sample {index}")
                delays.append(delay)
            quality = read_json(trial / "halted-new/host.json")["quality"]["status"]
            readings[side] = dict(p99_ns=nearest_rank(sorted(delays), .99), quality=quality)
            pooled[side].extend(delays)
        pairs.append(readings)
    p99 = {side: nearest_rank(sorted(values), .99) for side, values in pooled.items()}
    baseline, candidate = p99["A"], p99["B"]
    delta = candidate - baseline
    return dict(pairs=pairs, samples_per_build=len(pooled["A"]), pooled_p99_ns=p99,
                increase_ns=delta, ratio=candidate / baseline if baseline else None,
                q284_pass=q284_pass(baseline, candidate))


def main(argv):
    parser = argparse.ArgumentParser(prog="tests/bench.py q284", description=__doc__)
    parser.add_argument("--input", required=True, type=Path, help="directory with pairs 1..8 and sides A, B")
    parser.add_argument("--out", type=Path, help="write the JSON receipt to this file")
    args = parser.parse_args(argv)
    try:
        result = q284_idle(args.input)
    except (KeyError, ValueError, OSError) as error:
        parser.exit(1, f"{args.input}: {error}\n")
    if args.out:
        write(args.out, result)
    print(json.dumps(result, indent=2))
    return int(not result["q284_pass"])
