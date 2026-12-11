"""D77 replay completion and resource windows from saved E1 captures."""
from collections import defaultdict
import hashlib
import itertools
import json
from statistics import median
from q1.model_limit import peak_in_flight

CONFIGS = tuple(itertools.product(("codex", "claude"), ("off", "on"), ("default", "resident")))
CONFIG = ("cli", "scheduler", "interpreter")


def read(path):
    return json.loads(path.read_bytes())


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def maybe(path):
    return read(path) if path.is_file() else {}


def admission_for(attempt):
    name = "admission.json" if attempt.name == "first" else attempt.name + "-admission.json"
    return maybe(attempt.parent / name)


def replay(path, plan, width, delay, *, gateway=False):
    """A lane must receive the distinct registered turns in order, through the final reply."""
    checksum = hashlib.sha256()
    def records(stream):
        for line in stream:
            # A streaming snapshot may reach the last request while it is being appended.
            if line.endswith(b"\n"):
                checksum.update(line)
                yield json.loads(line)
    if path.is_file():
        with path.open("rb") as stream:
            row = completed(records(stream), plan, width, delay, gateway=gateway)
        return dict(row, wire_sha256=checksum.hexdigest())
    return dict(completed((), plan, width, delay), wire_sha256=None)


def completed(records, plan, width, delay, *, gateway=False):
    lanes = defaultdict(list)
    requests = controls = 0
    intervals = []
    for call in records:
        requests += 1
        if gateway and width == 128:
            intervals.append((call.get("start_ns"), call.get("end_ns")))
        if call.get("shell_control"):
            controls += 1
            continue
        lane = call.get("message") if gateway else call.get("session")
        if (gateway and isinstance(lane,str) and lane) or (not gateway and type(lane) is int and 0 <= lane < width):
            lanes[lane].append(call)
    valid = 0
    spans, floors = [], []
    observed_starts, observed_ends = [], []
    for calls in lanes.values():
        for call in calls:
            if type(call.get("start_ns")) is int and type(call.get("end_ns")) is int:
                observed_starts.append(call["start_ns"])
                observed_ends.append(call["end_ns"])
        start = end = None
        floor = 0
        turn = 0
        for call in sorted(calls, key=lambda c: c.get("start_ns") or 0):
            if call.get("status") != "complete":
                continue
            if turn >= len(plan["round_sha256"]):
                break
            if (call.get("task") != plan["task"] or call.get("mode") != delay
                    or call.get("script_sha256") != plan["sha256"] or call.get("logical_round") != turn
                    or call.get("logical_sha256") != plan["round_sha256"][turn]
                    or not call.get("origin_sha256") or call["origin_sha256"] != call.get("forwarded_sha256")):
                continue
            if turn == 0:
                start = call.get("start_ns")
            end = call.get("end_ns")
            targets = call.get("target_ns")
            floor = floor + targets[-1] if floor is not None and targets else None
            turn += 1
        if turn and turn == len(plan["round_sha256"]):
            valid += 1
            if type(start) is int and type(end) is int and 0 < start <= end:
                spans.append((start, end))
            if floor is not None:
                floors.append(floor)
    if valid > width:
        raise ValueError("more completed replay identities than registered lanes")
    wall = max(e for _,e in spans) - min(s for s,_ in spans) if spans and len(spans)==valid else None
    return dict(requested=width, valid=valid, excluded=width-valid, turns=len(plan["round_sha256"]),
                requests=requests, controls=controls, wall_ns=wall,
                peak_in_flight=peak_in_flight(intervals),
                observed_wire_ns=max(observed_ends)-min(observed_starts) if observed_starts else None,
                lane_median_ns=median(e-s for s,e in spans) if spans and len(spans)==valid else None,
                floor_ns=max(floors) if floors and len(floors)==valid else None)


def vm_window(path):
    window = maybe(path)
    start, end = (window.get(k, {}).get("qemu", {}) for k in ("start", "end"))
    hz = window.get("host_tick_hz")
    cpu = None
    fields = ("user_ticks", "system_ticks")
    if (hz and start.get("start_ticks") and start["start_ticks"] == end.get("start_ticks")
            and all(k in end and k in start and end[k] >= start[k] for k in fields)):
        cpu = sum(end[k]-start[k] for k in fields) * 10**9 // hz
    begin, finish = (window.get(k, {}).get("at_ns") for k in ("start", "end"))
    wall = finish-begin if begin is not None and finish is not None and finish > begin else None
    return dict(batch_cpu_ns=cpu, batch_peak_rss_bytes=window.get("peak_rss_bytes"), batch_wall_ns=wall,
                resource_sha256=sha(path) if window else None)


def resources(folder, side, cell=None):
    """CPU and RSS cover the measured VM batch, including activity by interrupted lanes."""
    if side == "gateway":
        return vm_window(folder / "process/vcpu-window.json")
    path = folder / "host-qemu.json"
    try:
        evidence = maybe(path)
    except (UnicodeDecodeError, json.JSONDecodeError):
        evidence = {}
    trial = evidence.get("trials", {}).get(cell, {})
    if not trial:
        boundary = folder / cell / "vcpu-window.json"
        if boundary.is_file():
            return vm_window(boundary)
    user, system = trial.get("user_ns"), trial.get("system_ns")
    return dict(batch_cpu_ns=user + system if user is not None and system is not None else None,
                batch_peak_rss_bytes=trial.get("peak_rss_bytes"), batch_wall_ns=trial.get("wall_ns"),
                resource_sha256=sha(path) if evidence else None)


def arm(folder, side, task, width, delay, config=None):
    plans = maybe(folder / "logical-plans.json")
    plan = plans.get(task)
    capture = maybe(folder / ("capture.json" if side == "gateway" else "series.json"))
    bundle = (capture.get("bundle_sha256") if side == "gateway" else
              capture.get("bundles", {}).get(task, {}).get("sha256"))
    if side == "gateway":
        cell = None
        measured = folder
    else:
        parent = folder / "round-1/guest/cells"
        names = ["-".join((str(width), *config, label)) for label in ("terminal-mix", task)]
        matches = [n for n in names if (parent / n).is_dir()]
        if len(matches) > 1:
            raise ValueError("ambiguous batch directories in " + str(parent))
        cell = next(iter(matches), names[0])
        measured = parent / cell
    if plan and plan["round_sha256"] and len(plan["round_sha256"]) == len(plan["rounds"]):
        row = replay(measured / "delay.jsonl", plan, width, delay, gateway=side=="gateway")
    else:
        row = dict(requested=width, valid=0, excluded=width, wall_ns=None, lane_median_ns=None,
                   floor_ns=None, wire_sha256=None, turns=None, requests=None, controls=None)
    row.update(resources(measured, side, cell))
    lifetime_path = measured / ("process/usage.json" if side == "gateway" else "host-qemu.json")
    try:
        lifetime = maybe(lifetime_path)
    except (UnicodeDecodeError, json.JSONDecodeError):
        # An interrupted launch can leave a truncated wait4 file.
        lifetime = {}
    row["lifetime_observed"] = any(lifetime.get(k) is not None for k in ("wall_ns","user_ns","system_ns","peak_rss_bytes"))
    row["has_data"] = row["lifetime_observed"] or any(row.get(k) is not None for k in ("wall_ns","observed_wire_ns","batch_cpu_ns","batch_peak_rss_bytes","batch_wall_ns"))
    row["bundle_sha256"] = bundle
    row["script_sha256"] = plan["sha256"] if plan else None
    row["elf_sha256"] = capture.get("elf_sha256")
    row["guest_memory_mib"] = capture.get("guest_memory_mib")
    if side == "gateway":
        row["model_in_flight"] = capture.get("model_in_flight")
        row["capture_finished"] = bool(capture)
    elif width == 128:
        environment = maybe(folder / "round-1/guest/environment.json")
        launch = next((c["command"] for c in environment.get("cells", []) if c["name"] == cell), [])
        if "--memory-mib" in launch:
            size = int(launch[launch.index("--memory-mib") + 1])
            row["guest_memory_mib"] = size if size == environment.get("guest_memory_mib") else None
    return row
