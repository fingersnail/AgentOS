#!/usr/bin/env python3
"""Decode a BLOCK_CAPTURE directory and join the guest used ring to QEMU completions."""
import argparse
import csv
import json
import math
import struct
from bisect import bisect_left
from collections import Counter, defaultdict
from decimal import Decimal
from pathlib import Path
from statistics import median

ROW = struct.Struct("<4Q")
DATA_OPS = ("read", "write")
OP = {0: "read", 1: "write", 4: "flush"}


def distribution(values):
    v = sorted(values)
    if not v:
        return {"n": 0}
    return dict(n=len(v), sum_ns=sum(v), p50_ns=median(v),
                p99_ns=v[math.ceil(.99 * len(v)) - 1], max_ns=v[-1])


def guest(path):
    data = path.read_bytes()
    magic, count, lost, width = ROW.unpack_from(data)
    if magic.to_bytes(8, "little") != b"BLKLOG01" or width != ROW.size or lost or len(data) != width * (count + 1):
        raise ValueError(f"incomplete block timeline: {count} records, {lost} lost, {len(data)} bytes")
    calls, slots, requests = {}, {}, []
    irqs = defaultdict(list)
    for ns, tag, a, b in ROW.iter_unpack(memoryview(data)[width:]):
        event, dev, cpu = tag & 255, (tag >> 8) & 65535, tag >> 24
        if event == 1:
            calls[a] = dict(id=a, device=dev, cpu=cpu, op=OP[b], begin_ns=ns,
                            yield_ns=0, irq_wait_ns=0)
        elif event == 2:
            row = dict(device=dev, slot=b, op=calls[a]["op"], caller=a, submit_ns=ns)
            requests.append(row)
            slots[dev, b] = row
        elif event == 3:
            while a:
                bit = a & -a
                slots[dev, bit.bit_length() - 1].update(notify_ns=ns, kick=b)
                a ^= bit
        elif event == 4:
            # Another CPU can collect a published descriptor before the owner
            # records Notify. Only the owner can release and reuse this slot.
            row = slots[dev, a]
            if "used_ns" in row:
                raise ValueError(f"duplicate used entry for device {dev}, slot {a}")
            row.update(used_ns=ns, irq_generation=b)
        elif event == 5:
            irqs[dev].append(ns)
        elif event == 7:
            calls[a].update(resume_ns=ns, error=b)
        elif event == 8:
            calls[a]["yield_ns"] = b
        elif event == 9:
            calls[a]["irq_wait_ns"] = b
        elif event != 6:  # Older traces included a shared-request marker.
            raise ValueError(f"unknown event {event}")
    if (any("used_ns" not in r or "notify_ns" not in r for r in requests)
            or any("resume_ns" not in c for c in calls.values())):
        raise ValueError("unfinished requests in guest trace")
    for times in irqs.values():
        times.sort()
    for row in requests:
        times = irqs[row["device"]]
        i = bisect_left(times, row["notify_ns"])
        row["first_irq_in_request_ns"] = times[i] if i < len(times) and times[i] <= row["used_ns"] else None
    return list(calls.values()), requests


def ns(stamp):
    return int(Decimal(stamp) * 10**9)


def qemu(path, requests):
    completions, pending, io = defaultdict(list), {}, []
    previous, inflight = {}, Counter()
    data_requests = set()
    with path.open() as f:
        for line in f:
            header, msg = line.split(":", 1)
            tid, timestamp = header.split("@")
            stamp = ns(timestamp)
            event, *fields = msg.split()
            predecessor = previous.pop(tid, None)
            if event in ("virtio_blk_handle_read", "virtio_blk_handle_write"):
                data_requests.add((fields[1], fields[3]))
            elif event == "virtio_blk_req_complete":
                request = (fields[1], fields[3])
                if request not in data_requests:
                    continue
                data_requests.remove(request)
                direct = predecessor if isinstance(predecessor, tuple) and fields[-1] == "0" else None
                completions[fields[1]].append((stamp, direct))
            elif event == "luring_co_submit":
                row = dict(zip(fields[::2], fields[1::2]))
                cb = row["luringcb"]
                pending[cb] = (stamp, int(row["type"]), int(row["fd"]), tid)
                if not inflight[tid]:
                    previous[tid] = cb
                inflight[tid] += 1
            elif event == "luring_process_completion":
                row = dict(zip(fields[::2], fields[1::2]))
                cb = row["luringcb"]
                start, op, fd, issuer = pending.pop(cb)
                inflight[issuer] -= 1
                completed = (start, stamp, op, fd, int(row["ret"]))
                io.append(completed)
                # Only connect an isolated submit/callback/descriptor sequence
                # on one QEMU thread. Preserve merged and ambiguous I/O separately.
                if predecessor == cb and completed[-1] >= 0:
                    previous[tid] = completed
    # QEMU completes descriptors on one used ring per device. This ordinal
    # remains valid when requests complete out of submission order.
    by_dev = defaultdict(list)
    for row in requests:
        by_dev[row["device"]].append(row)
    for rows in by_dev.values():
        matches = [k for k, v in completions.items() if len(v) == len(rows)]
        if len(matches) != 1:
            raise ValueError(f"ambiguous device match: {len(rows)} guest completions, host counts {[len(v) for v in completions.values()]}")
        host = completions.pop(matches[0])
        for row, (stamp, direct) in zip(sorted(rows, key=lambda r: r["used_ns"]), host, strict=True):
            row["host_complete_ns"] = stamp
            if direct and {1: "read", 2: "write"}.get(direct[2]) == row["op"]:
                row.update(uring_begin_ns=direct[0], uring_end_ns=direct[1], uring_fd=direct[3])
    if completions or pending or data_requests:
        raise ValueError("unmatched host block completions or io_uring submissions")
    return io


def write_csv(path, rows):
    if rows:
        fields = list(dict.fromkeys(k for row in rows for k in row))
        with path.open("w", newline="") as f:
            writer = csv.DictWriter(f, fields)
            writer.writeheader()
            writer.writerows(rows)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("directory", type=Path)
    w = p.add_mutually_exclusive_group()
    w.add_argument("--session", type=Path, help="direct session trial.json")
    w.add_argument("--turns", type=Path, help="Q1 trace finished.jsonl")
    args = p.parse_args()
    d = args.directory
    calls, reqs = guest(d / "guest.bin")
    calls = [c for c in calls if c["op"] in DATA_OPS]
    reqs = [r for r in reqs if r["op"] in DATA_OPS]
    backend = qemu(d / "qemu.log", reqs)
    if args.session:
        trial = json.loads(args.session.read_bytes())
        steps = [s for answer in trial["answers"] for s in answer["steps"]]
        lo, hi, units = min(s[1] for s in steps), max(s[2] for s in steps), len(steps)
        unit = "step"
    elif args.turns:
        turns = [json.loads(line) for line in args.turns.read_text().splitlines()]
        lo, hi, units = min(s["delivered"] for s in turns), max(s["finished"] for s in turns), len(turns)
        unit = "round"
    else:
        lo = min((c["begin_ns"] for c in calls), default=0)
        hi = max((c["resume_ns"] for c in calls), default=0)
        units, unit = len(calls), "call"
    selected = [c for c in calls if lo <= c["begin_ns"] <= hi]
    selected_ids = {c["id"] for c in selected}
    physical = [r for r in reqs if r["caller"] in selected_ids]
    stats = dict(window=[lo, hi], unit=unit, units=units, errors=sum(c["error"] for c in selected))
    for op in DATA_OPS:
        logical = [c for c in selected if c["op"] == op]
        descriptors = [r for r in physical if r["op"] == op]
        stats[op] = dict(
            calls=distribution(c["resume_ns"] - c["begin_ns"] for c in logical),
            used_before_notify=sum(r["used_ns"] < r["notify_ns"] for r in descriptors),
            notify_to_used=distribution(r["used_ns"] - r["notify_ns"] for r in descriptors
                                        if r["notify_ns"] <= r["used_ns"]),
            adjacent_uring=distribution(r["uring_end_ns"] - r["uring_begin_ns"]
                                        for r in descriptors if "uring_end_ns" in r),
        )
    write_csv(d/"requests.csv", reqs)
    write_csv(d/"calls.csv", calls)
    write_csv(d/"uring.csv",[dict(begin_ns=s,end_ns=e,op=op,fd=fd,result=ret) for s,e,op,fd,ret in backend])
    (d/"summary.json").write_text(json.dumps(stats, indent=2)+"\n")


if __name__ == "__main__":
    main()
