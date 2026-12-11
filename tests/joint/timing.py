"""Persist joint capture, grading and segment intervals, including interrupted segments."""

from contextlib import contextmanager
import json
from pathlib import Path
import time
from uuid import uuid4

from .images import save


class Interval:
    def __init__(self, root, phase, point, group=None):
        directory = root / "timing"
        directory.mkdir(exist_ok=True)
        self.path = directory / (uuid4().hex + ".json")
        self.record = dict(phase=phase, point=point, cpu_group=group)

    def start(self):
        self.record.update(start_ns=time.monotonic_ns(), wall_start_ns=time.time_ns())
        save(self.path, self.record)

    def end(self):
        self.record.update(end_ns=time.monotonic_ns(), wall_end_ns=time.time_ns())
        save(self.path, self.record)


@contextmanager
def span(root, phase, point):
    timer = Interval(root, phase, point)
    timer.start()
    try:
        yield
    finally:
        timer.end()


def close_interrupted(root):
    # Called by the supervisor after all timed children have been reaped.
    for path in (root/"timing").glob("*.json"):
        rec = json.loads(path.read_bytes())
        if "end_ns" not in rec and rec["phase"] != "segment":
            rec.update(end_ns=time.monotonic_ns(), wall_end_ns=time.time_ns(), interrupted_upper_bound=True)
            save(path, rec)


def report(root):
    rows = [json.loads(p.read_bytes()) for p in (root/"timing").glob("*.json")]
    if not rows:
        return
    closed = [r for r in rows if "end_ns" in r]

    def duration(group):
        return sum(r["end_ns"]-r["start_ns"] for r in closed if r["phase"] == group)

    grading_ns = 0
    last = -1
    for start, end in sorted((r["wall_start_ns"], r["wall_end_ns"]) for r in closed if r["phase"] == "grading"):
        grading_ns += max(0, end-max(last, start))
        last = max(last, end)
    segment = [r for r in rows if r["phase"] == "segment"]
    save(root/"timing.json", dict(
        group_lock_ns={g: sum(r["end_ns"]-r["start_ns"] for r in closed if r["phase"] == "timing-lock"
                              and r.get("cpu_group") == g) for g in ("0-7","10-17")},
        timing_lock_ns=duration("timing-lock"), functional_capture_ns=duration("functional-capture"),
        grading_wall_ns=grading_ns, active_segment_ns=duration("segment"),
        batch_wall_ns=(max(r.get("wall_end_ns", time.time_ns()) for r in segment)
                       - min(r["wall_start_ns"] for r in segment)) if segment else None,
        interrupted_upper_bounds=sum(bool(r.get("interrupted_upper_bound")) for r in closed),
        open_intervals=len(rows)-len(closed), intervals=len(rows)))
