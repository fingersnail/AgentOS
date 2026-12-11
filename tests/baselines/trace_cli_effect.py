"""Execute and receipt the recorded tool timers of a native Linux CLI turn."""
import json
import os
from pathlib import Path
import resource
import sys
import time


def gate(pending, next_ms):
    """Wait for the proven offset of overlapping tools, or for their full end."""
    now = time.monotonic_ns()
    deadline = now
    for at_ms, start, end in pending:
        if at_ms is not None and next_ms is not None and next_ms >= at_ms:
            end = min(end, start + (next_ms - at_ms) * 1_000_000)
        deadline = max(deadline, end)
    if deadline > now:
        time.sleep((deadline - now) / 1e9)
    now = time.monotonic_ns()
    pending[:] = [timer for timer in pending if timer[2] > now]
    return now


def main(scope, turn, ordinal):
    work = Path.cwd()
    ticket = json.loads((work/".q1-ticket.json").read_bytes())
    if [scope, turn] != ticket["turn"] or not 0 <= ordinal < len(ticket["effects"]):
        raise ValueError("unknown trace effect")
    pending = []
    if ordinal:
        prior = json.loads((work/f".q1-spans-{ordinal-1}.json").read_bytes())
        if prior["turn"] != ticket["turn"] or prior["ordinal"] != ordinal-1:
            raise ValueError("trace timer continuation belongs to another invocation")
        pending = prior["pending"]
    tools = []
    failed = False
    with (work/f".q1-effect-{ordinal}").open("x") as receipt:
        for effect in ticket["effects"][ordinal]:
            if effect["kind"] != "work":
                continue
            duration = effect.get("duration_ms")
            at_ms = effect.get("at_ms") if duration is not None else None
            start = gate(pending, at_ms)
            end = start + (duration or 0) * 1_000_000
            if end > start:
                pending.append([at_ms, start, end])
            tools.append(dict(segment_id=effect["segment_id"], status=effect["status"],
                              start_ns=start, end_ns=end, duration_ms=duration))
            failed |= effect.get("status") == "failed"
        gate(pending, ticket["boundaries"][ordinal])
        detail = dict(turn=ticket["turn"], ordinal=ordinal, tools=tools, pending=pending)
        with (work/f".q1-spans-{ordinal}.json").open("x") as stream:
            json.dump(detail, stream, separators=(",", ":"))
        receipt.write("failed" if failed else "ok")
    print("recorded tool failure" if failed else "OK")
    return int(failed)


if __name__ == "__main__":
    lane_limit = os.environ.pop("Q1_LANE_NOFILE", None)
    if lane_limit is not None:
        soft, _, hard = lane_limit.partition(":")
        hard_limit = int(hard) if hard else resource.getrlimit(resource.RLIMIT_NOFILE)[1]
        resource.setrlimit(resource.RLIMIT_NOFILE, (int(soft), hard_limit))
    sys.exit(main(sys.argv[1], sys.argv[2], int(sys.argv[3])))
