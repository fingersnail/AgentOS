"""D57 checks against ordered checkpoints from a single guest boot."""
import json

from d55.checks import expect, natural

PAGE = 4096
HEAP_SLACK = 8 * 2 * PAGE  # Two allocator pages per active vCPU.
RECLAIM_FIELDS = ("heap_bytes", "store_bytes", "store_versions", "store_blocks", "context_blocks", "context_block_bytes")
COUNT = {
    "before_reclaim": ("d57 before-reclaim ", RECLAIM_FIELDS),
    "after_reclaim": ("d57 after-reclaim ", RECLAIM_FIELDS),
    "heap": ("d57 heap-usage ", ("used_bytes",)),
    "activity": ("d55 activity-usage ", ("records", "children")),
    "store": ("d57 store-usage ", ("versions", "blocks", "bytes")),
    "swap": ("d55 swap-usage ", ("used_bytes",)),
    "delivery": ("d57 delivery-usage ", ("peers", "connection", "messages", "versions", "ranges",
                                          "queued", "bytes", "pending", "replays")),
    "harness": ("d57 harness-usage ", ("turns", "writers")),
    "garbage": ("d57 garbage-usage ", ("old_versions", "unreferenced_blocks")),
}


def samples(serial, case, phases, counters):
    """A repeated/missing counter must not get paired with the next checkpoint."""
    rows = []
    current = None
    done = False
    marker = f"d57 begin {case}"
    lines = serial.splitlines()
    expect(lines.count(marker), 1, marker)
    for line in lines[lines.index(marker) + 1:]:
        if line.startswith("d57 checkpoint "):
            if current is not None:
                expect(set(current["usage"]), set(counters), f'{case} {current["phase"]} counters')
            case_name, phase = line.removeprefix("d57 checkpoint ").split()
            expect(case_name, case, "checkpoint case")
            if done or len(rows) >= len(phases):
                raise ValueError(f"unexpected checkpoint {line}")
            expect(phase, phases[len(rows)], f"{case} checkpoint {len(rows) + 1}")
            current = {"phase": phase, "usage": {}}
            rows.append(current)
        elif line.startswith("d57 workload "):
            if current is None or done or "work" in current:
                raise ValueError(f"unexpected workload record: {line}")
            current["work"] = json.loads(line.removeprefix("d57 workload "))
            if not isinstance(current["work"], dict):
                raise ValueError(f'{case} {current["phase"]}: invalid workload record')
        elif line == f"d57 {case}: ok":
            if current is None or done:
                raise ValueError(f"unexpected completion: {line}")
            expect(set(current["usage"]), set(counters), f'{case} {current["phase"]} counters')
            done = True
        else:
            for key, (prefix, fields) in COUNT.items():
                if not line.startswith(prefix):
                    continue
                if current is None or done or key not in counters or key in current["usage"]:
                    raise ValueError(f"unexpected {key} counter: {line}")
                if key == "after_reclaim" and "before_reclaim" not in current["usage"]:
                    raise ValueError("gateway reclaim sample precedes its before-reclaim census")
                raw = json.loads(line[len(prefix):])
                if not isinstance(raw, dict):
                    raise ValueError(f"invalid {key} counter: {raw!r}")
                current["usage"][key] = {field: natural(raw, field) for field in fields}
    expect([row["phase"] for row in rows], phases, f"{case} checkpoints")
    expect(done, True, f"d57 {case}: ok")
    for row in rows:
        if case != "gateway-batches" and "work" not in row:
            raise ValueError(f'{case} {row["phase"]}: missing workload record')
    return rows


def upper(value, limit, label):
    if value > limit:
        raise ValueError(f"{label}: expected <= {limit}, got {value}")


def bounded(rows, name, field, slack=0):
    values = [row["usage"][name][field] for row in rows]
    for row, value in zip(rows[1:], values[1:]):
        upper(value, values[0] + slack, f'{row["phase"]} {name}.{field} (baseline {values[0]})')
    if slack and len(rows) >= 3 and all(b > a for a, b in zip(values, values[1:])):
        raise ValueError(f"{name}.{field}: grows at every checkpoint: {values}")


def repeated(serial, case, report):
    if case == "gateway-batches":
        return gateway_batches(serial, report)
    phases = [str(i) for i in range(1, 6)]
    rows = report["samples"] = samples(serial, case, phases, ("heap", "activity", "store"))
    expected = sum(min(64, 10000 - ((17 + g) % 157) * 64) for g in range(1024))
    for row in rows:
        for key, value in {"agents": 10000, "groups": 1024, "fanout": 64, "wakes": expected}.items():
            expect(natural(row["work"], key), value, f'{case} {row["phase"]} {key}')
    bounded(rows, "heap", "used_bytes", HEAP_SLACK)
    for key in ("activity", "store"):
        for field in COUNT[key][1]:
            bounded(rows, key, field)


def gateway_batches(serial, report):
    phases = ["1", "2", "3"]
    counters = ("before_reclaim", "after_reclaim", "heap", "activity", "store", "delivery", "harness", "garbage")
    rows = report["samples"] = samples(serial, "gateway-batches", phases, counters)
    expect(len(report["batches"]), len(rows), "gateway batches")
    baseline = rows[0]["usage"]
    errors = []
    growth = report["growth"] = []
    for index, (row, batch) in enumerate(zip(rows, report["batches"], strict=True)):
        for field in ("submitted", "replied"):
            expect(natural(batch, field), 128, f'batch {row["phase"]} {field}')
        usage = row["usage"]
        if index:
            previous = rows[index - 1]["usage"]
            delta = {"batch": index + 1, "new_messages": batch["submitted"]}
            for field in ("store_bytes", "heap_bytes"):
                added = usage["after_reclaim"][field] - previous["after_reclaim"][field]
                delta[field] = added
                delta[f"{field}_per_message"] = added / batch["submitted"]
            growth.append(delta)
        peer = usage["delivery"]
        if peer["peers"] != 1 or not peer["connection"]:
            errors.append(f'batch {index + 1}: expected one connected browser, got {peer}')
        for field in ("messages", "versions", "queued", "bytes", "pending", "replays"):
            if peer[field]:
                errors.append(f'batch {index + 1} delivery.{field}: expected 0, got {peer[field]}')
        for key in ("activity", "delivery", "harness"):
            if usage[key] != baseline[key]:
                errors.append(f'batch {index + 1} {key}: baseline {baseline[key]}, got {usage[key]}')
        for field, retained in usage["garbage"].items():
            if retained:
                errors.append(f'batch {index + 1} garbage.{field}: expected 0, got {retained}')
    for field in ("store_bytes", "heap_bytes"):
        limit = max(0, growth[0][field] * 6 // 5)
        if growth[1][field] > limit:
            errors.append(f'batch 3 {field} growth: expected <= {limit}, got {growth[1][field]}')
    if errors:
        raise ValueError(" / ".join(errors))


def page_loop(serial, report):
    totals = [1, 100, 1000, 10000]
    rows = report["samples"] = samples(serial, "stream-page", list(map(str, totals)), ("heap",))
    first = rows[0]["work"]
    if not isinstance(first.get("region"), str) or not first["region"]:
        raise ValueError("missing page region identity")
    for row, count in zip(rows, totals):
        work = row["work"]
        expect(natural(work, "value"), count, "word read back from the page")
        expect(work.get("region"), first["region"], "region under test")
        expect(natural(work, "revision"), natural(first, "initial_revision") + count, "published revision")
        retained = natural(work, "versions")
        if not 1 <= retained <= 2:
            raise ValueError(f"step {count}: expected 1..2 retained page versions, got {retained}")
    bounded(rows, "heap", "used_bytes", HEAP_SLACK)


def linux_loop(serial, report):
    rows = report["samples"] = samples(serial, "linux-process", ["before", "1", "2", "3"], ("heap", "activity"))
    for round_index, row in enumerate(rows):
        expect(natural(row["work"], "waited"), round_index * 1000, "successful fork/exit/wait cycles")
        expect(natural(row["work"], "results"), 0, "remaining linux-result objects")
    for row in rows[1:]:
        expect(row["usage"]["activity"], rows[0]["usage"]["activity"], f'{row["phase"]} reaped activities')
    bounded(rows[1:], "heap", "used_bytes", HEAP_SLACK)


def swap_run(serial, disk, report):
    phases = ["warm", "idle", "awake"]
    case = "swap-release" if disk else "swap-no-disk"
    rows = report[case] = samples(serial, case, phases, ("heap", "swap") if disk else ("swap",))
    before, idle, awake = rows
    for row in rows:
        expect(natural(row["work"], "agents"), 16, "swap cohort")
    sizes = [natural(before["work"], field) for field in ("image_bytes", "context_bytes")]
    if not all(sizes):
        raise ValueError(f"empty image or context byte count: {sizes}")
    charged = natural(before["work"], "resident_bytes")
    if not charged:
        raise ValueError("zero warm working-set charge")
    expect(natural(before["work"], "resident"), 16, "warm resident agents")
    expect(natural(idle["work"], "resident"), 0 if disk else 16, "inactive resident agents")
    expect(natural(idle["work"], "evicted"), 16 if disk else 0, "cohort evictions")
    expect(natural(awake["work"], "verified"), 16, "woken agents with verified state and context")
    usage = [row["usage"]["swap"]["used_bytes"] for row in rows]
    if disk:
        if usage[1] <= usage[0]:
            raise ValueError(f"swap occupancy did not increase on eviction: {usage}")
        drop = before["usage"]["heap"]["used_bytes"] - idle["usage"]["heap"]["used_bytes"]
        report["released_bytes"] = drop
        minimum = (9 * max(charged, sum(sizes)) + 9) // 10
        report["required_bytes"] = minimum
        if drop < minimum:
            raise ValueError(f"heap release: expected >= {minimum} bytes, got {drop}")
    else:
        expect(usage, [0, 0, 0], "no-device swap occupancy")


def depth(serial, report):
    row, = samples(serial, "stream-depth", ["fault"], ())
    work = report["result"] = row["work"]
    if work.get("paused") is not True:
        raise ValueError(f"expected recursive activity waiting on StreamFault, got {work}")
    expect(natural(work, "faults"), 1, "matching stream.fault events")
    if "call stack overflow" not in work.get("reason", ""):
        raise ValueError(f"expected call stack overflow fault, got {work}")
    expect(natural(work, "heartbeat"), 42, "independent stream result after fault")
