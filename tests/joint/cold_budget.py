"""Schedule intact AB/BA pairs within cold-capture and original-check budgets."""

import csv


# Two 128-answer arms with four single-CPU checkers, including original rechecks.
GRADE_SECONDS = {"low": 151.848 / 128, "high": 171.620 / 128}


def estimates(path):
    with path.open() as stream:
        return {row["case"]: row for row in csv.DictReader(stream)}


def pair_cost(case, row, bound):
    name = case["name"]
    pairs = len(case["orders"])
    capture = float(row[bound + "_lock_seconds"]) / pairs
    answers = 0
    if case["driver"] == "e2e":
        width = int(name.rsplit("-", 1)[1])
        answers = int(row["boots"]) * width // pairs
        # The complete width-one smoke took 1355s for a predicted 1216s.
        if bound == "high":
            capture *= 1.12
    elif name == "gateway128":
        answers = 2 * 128
    return capture, answers


def advance(clock, capture, answers, bound):
    acquired = clock[0] + capture
    # The runner can enqueue the first arm immediately. Charge both after the
    # full pair here so the budget also covers Linux's shared eight controls.
    graded = max(clock[1], acquired) + answers * GRADE_SECONDS[bound] if answers else clock[1]
    return acquired, graded


def register_segments(cases, rows, seconds):
    groups = sorted({case["cpu_group"] for case in cases})
    for case in cases:
        case["primary_segments"] = []
    segments = []
    while any(len(c["primary_segments"]) < len(c["orders"]) for c in cases):
        number = len(segments) + 1
        segment = {}
        for group in groups:
            # Cached preparation and immediate resume. Leave a further 120s of
            # each 7190s segment for the supervisor, reports and cleanup.
            overhead = {"low": 131 if number == 1 else 0, "high": 900 if number == 1 else 30}
            clocks = {bound: (start, start) for bound, start in overhead.items()}
            totals = {bound: 0.0 for bound in clocks}
            periods = {bound: [] for bound in clocks}
            pairs = answers = 0
            for case in cases:
                if case["cpu_group"] != group:
                    continue
                assigned = case["primary_segments"]
                costs = {b: pair_cost(case, rows[case["name"]], b) for b in clocks}
                while len(assigned) < len(case["orders"]):
                    next_clocks = {b: advance(clocks[b], *costs[b], b) for b in clocks}
                    if max(next_clocks["high"]) > seconds - 120:
                        break
                    assigned.append(number)
                    pairs += 1
                    answers += costs["high"][1]
                    for b, (capture, count) in costs.items():
                        totals[b] += capture
                        if count:
                            periods[b].append([max(clocks[b][1], next_clocks[b][0]), next_clocks[b][1]])
                    clocks = next_clocks
            segment[group] = dict(pairs=pairs, answers=answers, lock_seconds=totals,
                                  finish_seconds={b:max(clock) for b, clock in clocks.items()},
                                  grading_intervals=periods)
        if not any(group["pairs"] for group in segment.values()):
            raise ValueError("a complete registered pair cannot fit in the planned segment")
        segments.append(segment)
    return segments


def summarize(segments):
    summary = {}
    for bound in GRADE_SECONDS:
        wall = grading = 0.0
        locks = {}
        for segment in segments:
            wall += max(g["finish_seconds"][bound] for g in segment.values())
            end = 0.0
            for start, stop in sorted(span for g in segment.values() for span in g["grading_intervals"][bound]):
                grading += max(0, stop - max(end, start))
                end = max(end, stop)
            for group, item in segment.items():
                locks[group] = locks.get(group, 0.0) + item["lock_seconds"][bound]
        summary[bound] = dict(batch_wall_seconds=wall, grading_wall_seconds=grading, group_lock_seconds=locks)
    return summary
