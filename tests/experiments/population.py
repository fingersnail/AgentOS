"""Compute E0's minute counts and turn intervals directly from the D31 publication."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
from statistics import median
import subprocess

from benchmarks.artifacts import digest_file
from q1.trace import COMMIT, MANIFEST, records


def summarize(seconds):
    values = sorted(seconds)
    if not values:
        return {"n": 0}
    return dict(n=len(values), min_s=values[0], median_s=median(values),
                p99_s=values[math.ceil(.99 * len(values)) - 1], max_s=values[-1])


def measure(source):
    manifest = source / "manifest.json"
    revision = subprocess.check_output(["git", "-C", source, "rev-parse", "HEAD"], text=True).strip()
    if revision != COMMIT or digest_file(manifest) != MANIFEST:
        raise ValueError("the D31 publication revision or manifest differs")
    files = json.loads(manifest.read_bytes())["files"]
    checksums = {}
    for table in ("agents", "turns", "messages"):
        name = "data/" + table + ".jsonl.gz"
        checksums[name] = digest_file(source / name)
        if checksums[name] != files[name]["sha256"]:
            raise ValueError(f"{name}: published input hash differs")
    active = [set() for _ in range(1440)]
    registered, joined = [0] * 1440, [0] * 1440
    def minutes(start, end):
        left = min(1440, max(0, math.floor(start / 60)))
        right = min(1440, max(0, math.ceil(end / 60)))
        return range(left, right)
    unknown_registration = 0
    for row in records(source, "agents"):
        arrival = row["join_t"]
        if arrival is None:
            unknown_registration += 1
        elif 0 <= arrival < 86400:
            joined[int(arrival // 60)] += 1
        for i in minutes(arrival if arrival is not None else 0,
                         row["leave_t"] if row["leave_t"] is not None else 86400):
            registered[i] += 1
    messages = {r["message_id"]: r["t"] for r in records(source, "messages")}
    spans = defaultdict(list)
    triggered, durations, idle = [], [], []
    incomplete = 0
    for row in records(source, "turns"):
        start, end = row["start_t"], row["end_t"]
        if start is None or end is None or end < start:
            incomplete += 1
            continue
        agent = row["agent_id"]
        spans[agent].append((start, end))
        durations.append(end - start)
        arrival = messages.get(row["trigger_message_id"])
        if arrival is not None and start >= arrival:
            triggered.append(start - arrival)
        for i in minutes(start, end):
            active[i].add(agent)
    for turns in spans.values():
        previous = None
        for start, end in sorted(turns):
            if previous is not None and start >= previous:
                idle.append(start - previous)
            previous = end if previous is None else max(end, previous)
    return dict(revision=revision, manifest_sha256=MANIFEST, hashes=checksums, incomplete_turns=incomplete,
                agents_with_unknown_join=unknown_registration, prewake_idle=summarize(idle),
                message_to_turn=summarize(triggered), turn_runtime=summarize(durations),
                minutes=[dict(minute=i, joined=joined[i], registered=registered[i], active=len(active[i]))
                         for i in range(1440)])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    result = measure(args.source)
    args.out.mkdir(parents=True, exist_ok=False)
    (args.out / "result.json").write_text(json.dumps(result) + "\n")
