"""Memory available to the benchmark and throttling recorded by its cgroup."""
from pathlib import Path


def cgroup_directories():
    root = Path("/sys/fs/cgroup")
    try:
        entry = next(line[3:] for line in Path("/proc/self/cgroup").read_text().splitlines()
                     if line.startswith("0::"))
    except (OSError, StopIteration):
        return ()
    relative = Path(entry.lstrip("/"))
    if ".." in relative.parts:
        return ()
    group = root / relative
    return tuple(p for p in (group, *group.parents) if p == root or root in p.parents)


def number(path):
    try:
        return int(path.read_text())
    except (OSError, ValueError):
        return None


def sample(directories=None):
    rows = {}
    for directory in cgroup_directories() if directories is None else directories:
        current = number(directory / "memory.current")
        if current is None:
            continue
        high, maximum = (number(directory / name) for name in ("memory.high", "memory.max"))
        try:
            identity = str(directory.stat().st_ino)
        except OSError:
            continue
        row = dict(current_bytes=current, high_bytes=high, max_bytes=maximum)
        try:
            events = dict(line.split() for line in (directory / "memory.events.local").read_text().splitlines())
            row["events"] = {k: int(events[k]) for k in ("high", "max", "oom_kill", "sock_throttled") if k in events}
        except (OSError, ValueError):
            pass
        rows[identity] = row
    return rows


def available(host_available, groups):
    room = host_available
    for row in groups.values():
        for bound in (row["high_bytes"], row["max_bytes"]):
            if bound is not None:
                room = min(room, max(0, bound - row["current_bytes"]))
    return room


def event_changes(before, after):
    changes = {}
    for group in before.keys() & after.keys():
        start, end = before[group].get("events", {}), after[group].get("events", {})
        if start and end:
            changes[group] = {k: end[k] - start[k] for k in start.keys() & end.keys() if end[k] >= start[k]}
    return changes
