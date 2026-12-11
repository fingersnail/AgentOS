"""Q241 wake intervals, measured on the replaying system's monotonic clock."""
from q1.metrics import percentile


def wake_parts(row):
    published, previous, step = (row[k] for k in ("published_ns", "previous_end_ns", "step_ns"))
    if not 0 <= published <= step or step - published != row["elapsed_ns"]:
        raise ValueError("inconsistent wake duration")
    if previous is not None and not published < previous <= step:
        raise ValueError("invalid previous owner termination")
    available = published if previous is None else previous
    endpoints = [published, row.get("inbox_ns"), row.get("ready_ns"), row.get("claimed_ns"), step]
    if all(x is None for x in endpoints[1:-1]):
        parts = [None] * 4
    elif None in endpoints or endpoints != sorted(endpoints):
        raise ValueError("missing or out-of-order wake stages")
    else:
        parts = [max(y, available) - max(x, available) for x, y in zip(endpoints, endpoints[1:])]
    return [published, previous, step, step - published, available - published, step - available, *parts]


def wake_summary(rows):
    queue, system = [], []
    for row in rows:
        if "previous_end_ns" in row and all(row.get(k) is not None for k in ("published_ns", "step_ns", "elapsed_ns")):
            parts = wake_parts(row)
            queue.append(parts[4])
            system.append(parts[5])
    complete = len(queue) == len(rows)
    result = dict(wake_split_samples=len(queue), wake_samples=len(rows))
    for name, values in (("owner_queue", queue), ("system_wake", system)):
        for p in (50, 99):
            result[f"{name}_p{p}_ns"] = percentile(values, p / 100) if complete else None
    return result
