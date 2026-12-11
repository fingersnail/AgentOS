"""D55 acceptance predicates. Inputs are observations from one boot or one Q1 trial."""
import json
import re
import runpy
import subprocess
from collections import Counter
from pathlib import Path

from m8.readings import missing_entry
from d53.trace import chosen, memory, read
from benchmarks.diagnostics import MissingEntry, boot_status

ROOT = Path(__file__).resolve().parents[2]
TIMELINE = runpy.run_path(str(ROOT / "tools/block-timeline.py"))
OPS = ("read", "write", "flush")


def expect(actual, expected, label):
    if actual != expected:
        raise ValueError(f"{label}: expected {expected}, got {actual}")


def natural(row, key):
    value = row.get(key)
    if type(value) is not int or value < 0:
        raise ValueError(f"{key}: expected a nonnegative integer, got {value!r}")
    return value


def match_one(serial, pattern):
    matches = re.findall("^" + pattern + "$", serial, re.MULTILINE)
    expect(len(matches), 1, pattern)
    return matches[0]


def block_counts(path, begin=None, end=None):
    layout = TIMELINE["ROW"]
    data = memoryview(path.read_bytes())
    if len(data) < layout.size:
        raise ValueError(f"incomplete block timeline header: {len(data)} bytes")
    magic, count, lost, width = layout.unpack_from(data)
    if magic.to_bytes(8, "little") != b"BLKLOG01" or width != layout.size or lost or len(data) != (count + 1) * width:
        raise ValueError(f"incomplete block timeline: {count} records, {lost} lost, {len(data)} bytes")
    calls, resumed, staged = {}, set(), []
    slots = Counter()
    # A ring slot can be reused while another CPU is recording its notification.
    # Joining the Stage to its unique call ID is sufficient to count submissions.
    for ns, tag, a, b in layout.iter_unpack(data[width:]):
        event, dev = tag & 255, (tag >> 8) & 65535
        if event == 1:
            if a in calls or b not in TIMELINE["OP"]:
                raise ValueError(f"invalid block call {a}, operation {b}")
            calls[a] = (dev, TIMELINE["OP"][b], ns)
        elif event == 2:
            staged.append((dev, a, ns))
            slots[dev, b] += 1
        elif event == 4:
            slots[dev, a] -= 1
        elif event == 7:
            if (dev, a) in resumed:
                raise ValueError(f"duplicate block completion {dev}/{a}")
            resumed.add((dev, a))
        elif event not in (3, 5, 6, 8, 9):
            raise ValueError(f"unknown block event {event}")
    if any(slots.values()) or resumed != {(dev, a) for a, (dev, _, _) in calls.items()}:
        raise ValueError("incomplete block calls or submitted requests")
    counts = {label: dict.fromkeys(OPS, 0) for label in ("calls", "requests")}
    for _, op, ns in calls.values():
        if begin is None or begin <= ns <= end:
            counts["calls"][op] += 1
    for dev, a, ns in staged:
        if a not in calls or calls[a][0] != dev:
            raise ValueError(f"submission without matching block call {dev}/{a}")
        if begin is None or begin <= ns <= end:
            counts["requests"][calls[a][1]] += 1
    return counts


def publish(serial, workload, trace, report):
    begin, end, outs = map(int, match_one(serial, rf"d55 publish {workload} (\d+) (\d+) (\d+)"))
    if end <= begin:
        raise ValueError(f"empty publication window [{begin}, {end}]")
    report.update(begin_ns=begin, end_ns=end, swap_outs=outs)
    if workload == "object":
        match_one(serial, r"d53 value manifest_commits 256")
    elif workload == "stream":
        oracle = subprocess.run(["node", str(ROOT / "tests/d55/regions.mjs")], input=serial,
                                text=True, capture_output=True)
        if oracle.returncode:
            raise ValueError("per-step version/contents: " + oracle.stderr.strip()[:650])
        match_one(serial, r"regions-end 32 \d+")
    else:
        rows = [json.loads(s.removeprefix("m3 harness-model ")) for s in serial.splitlines()
                if s.startswith("m3 harness-model ")]
        first = next((i for i, row in enumerate(rows) if row["kind"] == "reply"), len(rows))
        turn = rows[:first + 1]
        tools = [(r.get("tool_call_id"), r.get("name")) for r in turn if r["kind"] == "tool"]
        results = [(r.get("tool_call_id"), r.get("success")) for r in turn if r["kind"] == "tool_result"]
        expect(tools, [("new", "environment.create")], "local call in first turn")
        expect(results, [("new", True)], "local result")
        expect([r.get("text") for r in turn if r["kind"] == "reply"], ["已创建环境。"], "first reply")
        match_one(serial, r"harness-model: ok")
    report.update(block_counts(trace, begin, end))
    expect(outs, 0, "evictions")
    for label in ("calls", "requests"):
        expect(report[label], dict.fromkeys(OPS, 0), label)


def ordinary(serial):
    match_one(serial, r"carriers: ok")
    return [s for s in serial.splitlines() if s.startswith("carriers:")]


def cold(blank, old, trace, report):
    expect(ordinary(old), ordinary(blank), "ordinary result on old and blank volume")
    recovery = re.compile(r"\b(?:mount(?:ed|ing)?|recover(?:ed|ing|y)?|replay(?:ed|ing)?)\b", re.I)
    report.update(block_counts(trace))
    messages = [s for s in old.splitlines() if not s.startswith("qemu-host ") and recovery.search(s)]
    expect(messages, [], "boot mount/recovery messages")
    for label in ("calls", "requests"):
        expect(report[label]["read"], 0, f"old-volume {label} reads")


def resident(serial, report):
    created, live, outs = map(int, match_one(serial, r"d55 resident (\d+) (\d+) (\d+)"))
    report.update(agents=created, resident=live, swap_outs=outs)
    expect((created, live, outs), (16, 16, 0), "unattached idle cohort after reclaim")


def swap(serial, report):
    rows = []
    pending = None
    for line in serial.splitlines():
        if line.startswith("d55 checkpoint "):
            if pending:
                raise ValueError(f"missing swap allocation count at {pending}")
            _, _, round_id, phase = line.split()
            pending = (int(round_id), phase)
        if line.startswith("d55 swap-usage "):
            if pending is None:
                raise ValueError("unpaired physical allocation count")
            rows.append((*pending, natural(json.loads(line[15:]), "used_bytes")))
            pending = None
    expected = [(0, "baseline"), *((r, p) for r in (1, 2, 3) for p in ("cold", "awake")),
                (4, "cold"), (4, "deleted")]
    expect([r[:2] for r in rows], expected, "physical swap checkpoints")
    restores = [(int(r), int(i)) for r, i in re.findall(r"^d55 restored (\d+) (\d+)$", serial, re.MULTILINE)]
    expect(restores, [(r, i) for r in (1, 2, 3) for i in range(16)], "verified owner images and contexts")
    usage = {(r, p): size for r, p, size in rows}
    report.update(used_bytes=[{"round": r, "phase": p, "bytes": size} for r, p, size in rows],
                  verified_restores=len(restores))
    initial, full = usage[0, "baseline"], usage[1, "cold"]
    if full <= initial:
        raise ValueError(f"expected the cold cohort to occupy swap: baseline {initial}, cold {full}")
    for r in (2, 3, 4):
        if usage[r, "cold"] > full:
            raise ValueError(f"round {r}: cold allocation {usage[r, 'cold']} exceeds first round {full}")
    expect(usage[4, "deleted"], initial, "occupied swap after deleting all cold owners")
    match_one(serial, "d55 swap: ok")


def children(serial, mode, report):
    prefix = "d55 children "
    rows = []
    pending = None
    for line in serial.splitlines():
        if line.startswith(prefix) and line != "d55 children: ok":
            if pending is not None:
                raise ValueError("missing records/children census")
            pending = json.loads(line[len(prefix):])
        elif line.startswith("d55 activity-usage "):
            if pending is None:
                raise ValueError("unexpected scheduler census")
            counters = json.loads(line.removeprefix("d55 activity-usage "))
            rows.append(dict(pending, records=natural(counters, "records"), children=natural(counters, "children")))
            pending = None
    if pending is not None:
        raise ValueError("missing records/children census")
    expect([r.get("mode") for r in rows], [mode] * 5, "cohort mode")
    checkpoints = [0, 100, 1000, 10000, 10000]
    expect([natural(r, "issued") for r in rows], checkpoints, "external call count")
    expect([r.get("phase") for r in rows], ["baseline", "settled", "settled", "settled", "drained"], "phase")
    base = rows[0]
    report["checkpoints"] = rows
    for row, issued in zip(rows, checkpoints):
        expect(natural(row, "taken"), issued if mode == "taken" else 0, "replies consumed")
        expect(natural(row, "abandoned"), 0 if mode == "taken" else issued, "callers ended before reply")
        expect(natural(row, "completed"), issued, "terminal child notifications observed")
        expect(natural(row, "records"), natural(base, "records"), "allocated scheduler records at quiescence")
        expect(natural(row, "children"), natural(base, "children"), "scheduler children entries at quiescence")
    match_one(serial, "d55 children: ok")


def trace_memory(index, sha, report):
    folder, trial = next(chosen(index, sha, 10000))
    if trial.get("status") not in ("PASS", "MEASURED"):
        raise ValueError(f"10,000-identity replay {trial.get('status')}: {trial.get('reason')}")
    result = memory(index, sha)
    expect(result["status"], "PASS", "D53 trace memory " + result["reason"])
    rows = result["samples"]
    summary = read(folder / "guest-summary.json")
    report.update(identities=10000, vcpus=8, memory_mib=1024, completed=result["completed_turns"],
                  reference=result["planned_turns"], guest_peak_bytes=natural(summary, "guest_peak_bytes"),
                  heap_peak_bytes=rows[-1]["heap_peak_bytes"], largest_free_start=rows[0]["largest_free_bytes"],
                  largest_free_end=rows[-1]["largest_free_bytes"], run=str(index))
    paging = folder / "d55-paging.json"
    report["swap_outs"] = natural(read(paging) if paging.is_file() else summary, "swap_outs")
    for key in ("guest_peak_bytes", "heap_peak_bytes"):
        if not 0 < report[key] <= 1024 * 2**20:
            raise ValueError(f"{key}: expected 1..1073741824, got {report[key]}")
