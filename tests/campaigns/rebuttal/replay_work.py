"""Compare the sealed E1 and E6 work independently of the offline answer checkers."""
from base64 import b64decode
from collections import defaultdict
import hashlib
from itertools import product
import json
from pathlib import Path

from q1.bundle_compare import answer, native_delivery, require
from q1.bundle_gateway import audit_capture
from q1.clock_fields import check_rule, masked, rule_for
from q1.model_delay import timed_calls
from q1.row_archive import read_rows


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


class Seal:
    def __init__(self, cell, seal_sha256):
        path = cell / "capture-seal.json"
        require(digest(path) == seal_sha256, "Capture seal changed")
        self.root = cell / "raw"
        self.files = json.loads(path.read_bytes())["files"]

    def verify(self, path):
        key = str(path.relative_to(self.root))
        require(key in self.files and digest(path) == self.files[key][1], f"Invalid sealed receipt {key}")
        return self.files[key][1]

    def read(self, path):
        self.verify(path)
        return json.loads(path.read_bytes())


def clock_digest(payload, rule):
    if rule is None:
        return None
    try:
        return masked(b64decode(payload["base64"], validate=True), rule)["masked_sha256"]
    except ValueError:
        # Some identical deliveries have no clock field. A missing proof
        # permits only byte equality, never a clock-only exception.
        return None


def gateway(seal, folder, registration, width):
    capture = seal.read(folder / "capture.json")
    task = registration["task"]
    plan = seal.read(folder / "logical-plans.json")[task]
    rows = sorted(capture["rows"], key=lambda r: r["id"])
    require(capture["status"] == "collected" and not capture.get("observer_error")
            and capture["bundle_sha256"] == registration["bundle_sha256"]
            and capture["script_sha256"] == plan["sha256"] == registration["script_sha256"]
            and capture["expected_http"] == width * len(plan["rounds"])
            and [r["id"] for r in rows] == list(range(width)), "Incomplete or unregistered gateway capture")
    require(all(r["task"] == task and r.get("session_status", "complete") == "complete" for r in rows),
            "Gateway session did not complete")
    require(seal.verify(folder / "delay.jsonl") == capture["delay_sha256"], "Gateway wire evidence changed")
    for name in ("tool-results.jsonl", "clock-rule.json"):
        if (folder / name).exists():
            seal.verify(folder / name)
    work = audit_capture(folder, rows, plan, capture["actual_http"])
    require(not work.get("timing_unavailable"), work.get("timing_unavailable"))
    rule = rule_for(task, plan["sha256"])
    check_rule(folder, rule)
    path = folder / "gateway-outputs.json"
    require(seal.verify(path) == capture["outputs_sha256"], "Gateway output index changed")
    files = {}
    for record in read_rows(path):
        lane = record["id"]
        require(0 <= lane < width and lane not in files, "Unexpected gateway lane")
        files[lane] = answer(record["file"]), clock_digest(record["file"], rule)
        require(files[lane][0] == rows[lane]["answer_sha256"], "Gateway delivery differs from capture")
    require(len(files) == width, "Missing gateway outputs")
    return capture, plan, work, files


def compare_files(left, right):
    require(left.keys() == right.keys(), "Different delivery lanes")
    equal = sum(left[i][0] == right[i][0] for i in left)
    clocks = sum(left[i][0] != right[i][0] and left[i][1] is not None and left[i][1] == right[i][1] for i in left)
    return dict(byte_equal=equal, clock_only=clocks, different=len(left) - equal - clocks)


def terminal(seal, registration, width, delay):
    task = registration["task"]
    data = seal.root / "pair/data"
    gw, plan, guest, files = gateway(seal, data / "gateway", registration, width)
    linux = data / "linux"
    registered = seal.read(linux / "logical-plans.json")[task]
    series = seal.read(linux / "series.json")
    trial, = series["rounds"]
    require(series["bundles"][task]["sha256"] == gw["bundle_sha256"] and series["sessions"] == [width]
            and series["mode"] == delay and trial["collect_rc"] == 0 and trial["wire_verified"]
            and not trial["warmup"] and all(registered[k] == plan[k] for k in ("sha256", "round_sha256", "logical_bytes")),
            "Linux registration or wire audit differs")
    folder = linux / trial["directory"] / "guest"
    variants = set(product(("claude", "codex"), ("off", "on"), ("default", "resident")))
    results = []
    turns = len(plan["rounds"])
    rule = rule_for(task, plan["sha256"])
    for path in sorted((folder / "raw").glob("*.json")):
        batch = seal.read(path)
        cfg = (batch["cli"], batch["scheduler"], batch["interpreter"])
        require(path.stem == batch["name"] and batch["requested"] == width and cfg in variants,
                f"{path.stem}: unexpected or duplicate configuration")
        variants.remove(cfg)
        rows = sorted(batch["sessions"], key=lambda r: r["session"])
        require([r["session"] for r in rows] == list(range(width)), f"{path.stem}: missing native sessions")
        directory = folder / "cells" / path.stem
        seal.verify(directory / "delay.jsonl")
        calls = timed_calls(directory, width * turns, save_reports=False)
        by_lane = defaultdict(list)
        for call in calls:
            by_lane[call["session"]].append(call)
        floors = []
        outputs = {}
        for lane, row in enumerate(rows):
            floor, sha = native_delivery(path.stem, task, lane, row, by_lane.pop(lane, []), registered, plan)
            floors.append(floor)
            outputs[lane] = sha, clock_digest(row["original_check"], rule) if sha != files[lane][0] else None
        wall = batch["guest"]["window_ns"]
        require(not by_lane and max(floors) == guest["floor_ns"] and wall > 0 and wall >= max(floors),
                f"{path.stem}: inconsistent model schedule or clock")
        results.append(dict(task=task, width=width, cli=cfg[0], scheduler=cfg[1], interpreter=cfg[2], delay=delay,
                            logical_rounds=turns, gateway_http=gw["actual_http"], linux_http=len(calls),
                            gateway_control_http=guest["control_requests"], linux_control_http=len(calls)-width*turns,
                            gateway_W_ns=guest["wall_ns"], linux_W_ns=wall, F_ns=max(floors),
                            **compare_files(files, outputs)))
    require(not variants and sum(r["linux_http"] for r in results) == trial["calls"],
            "Missing Linux configurations or different request count")
    return results


def switch(seal, registrations, task, width, sides):
    arms = []
    for side in sides:
        registration = registrations[task, "B" if side == "B" else "A"]
        arm = gateway(seal, seal.root / side / "data", registration, width)
        if side in ("off", "on"):
            require(all(r["effective"]["agentos.model_io"] == int(side == "on") for r in arm[0]["rows"]),
                    "Different model I/O setting")
        arms.append(arm)
    (left, _, a, files), (right, _, b, other) = arms
    require(all(left[k] == right[k] for k in ("elf_sha256", "script_sha256", "expected_http"))
            and a["floor_ns"] == b["floor_ns"], "Different guest binaries or model schedules")
    return [dict(task=task, width=width, numerator=sides[0], denominator=sides[1],
                 numerator_ns=a["wall_ns"], denominator_ns=b["wall_ns"], F_ns=a["floor_ns"],
                 numerator_http=left["actual_http"], denominator_http=right["actual_http"],
                 logical_calls=left["expected_http"], **compare_files(files, other))]


def observe(cell, registrations, seal_sha256):
    """Return verified pair clocks and delivery counts. A missing lane invalidates the cell."""
    cell = Path(cell)
    seal = Seal(cell, seal_sha256)
    key = cell.name
    if cell.parent.name == "E1":
        task, mode, width, delay, _ = key.rsplit("-", 4)
        results = terminal(seal, registrations[task, mode], int(width), delay)
    else:
        require(cell.parent.name == "E6" and key.startswith(("model-io-", "native-")),
                "Expected a paired E6 terminal workload")
        if key.startswith("model-io-"):
            task, width, _ = key.removeprefix("model-io-").rsplit("-", 2)
            sides = ("off", "on")
        else:
            task, _ = key.removeprefix("native-").rsplit("-", 1)
            width, sides = 128, ("A", "B")
        results = switch(seal, registrations, task, int(width), sides)
    return dict(status="different delivery" if any(r["different"] for r in results) else "matched",
                pairs=results)
