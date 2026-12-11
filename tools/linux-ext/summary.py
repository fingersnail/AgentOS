#!/usr/bin/env python3
"""Summarize complete trials and each ordinal step across repeats."""
import argparse
import csv
from collections import defaultdict
import json
import math
from pathlib import Path
import statistics


def read(path):
    return json.loads(path.read_text())


def distribution(values):
    return {"p50": statistics.median(values), "p99": sorted(values)[math.ceil(len(values) * 0.99) - 1]}


def write_rows(path, rows):
    with path.open("w", newline="") as out:
        writer = csv.DictWriter(out, list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)


def write(path, groups):
    with path.open("w", newline="") as out:
        writer = csv.writer(out)
        writer.writerow(["cli", "interpreter", "scheduler_policy", "task", "step", "metric", "n", "p50", "p99"])
        for key, values in sorted(groups.items()):
            percentiles = distribution(values)
            writer.writerow([*key, len(values), percentiles["p50"], percentiles["p99"]])


def summarize(directory):
    groups = defaultdict(list)
    for path in sorted(directory.glob("**/trial.json")):
        trial = read(path)
        key = (trial["cli"], trial["interpreter"], trial["scheduler"], trial["task"])
        usage = trial["usage"]
        for name, value in [("wall_ns", trial["wall_ns"]), ("cpu_ns", usage["user_ns"]+usage["system_ns"]),
                            ("peak_rss_bytes", usage["peak_rss_bytes"])]:
            groups[key+("session",name)].append(value)
        for step in trial["steps"]:
            for field in ["startup_ns", "restore_ns", "prepare_ns", "issue_to_ready_ns", "round_trip_ns"]:
                for group in [str(step["step"]), "all"]:
                    groups[key+(group,field)].append(step[field])
    if not groups:
        raise ValueError("no completed trials")
    write(directory/"summary.csv", groups)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    summarize(parser.parse_args().directory)
