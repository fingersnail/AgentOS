"""Observed batch limits and prompt-to-final timing for frozen Terminal-Bench pairs."""

import json
from pathlib import Path


BATCH_SECONDS = 7200
SESSION_SECONDS = 360
D77_WIDE_ARM_SECONDS = 900


def arm_timeout_seconds(width, *, d77, override=None):
    if override is None:
        return D77_WIDE_ARM_SECONDS if d77 and width == 128 else BATCH_SECONDS
    if type(override) is not int or override <= 0:
        raise ValueError("--arm-timeout must be a positive integer number of seconds")
    return override


def model_batch_command(command):
    """Make the model-I/O batch observation budget explicit for both arms."""
    if "--model-io" not in command or "--timeout" in command:
        return command
    manifest = Path(command[command.index("--bundle") + 1]) / "bundle.json"
    pack = json.loads(manifest.read_bytes())
    seconds = pack.get("replay_budget", {}).get("total_s", BATCH_SECONDS)
    return [*command, "--timeout", str(seconds)]


def linux_clocks(linux):
    """Read actual VM and CLI limits from each configuration's executed command."""
    from benchmarks.artifacts import digest_file

    rows = []
    for path in sorted(linux.glob("round-*/guest/environment.json")):
        sha = digest_file(path)
        for cell in json.loads(path.read_bytes())["cells"]:
            command = cell["command"]
            def seconds(flag):
                return int(command[command.index(flag) + 1]) if flag in command else None
            rows.append(dict(configuration=cell["name"], batch_s=seconds("--timeout"),
                             session_s=seconds("--trial-timeout"), environment_sha256=sha))
    return rows


def session_durations(path, rows, limit=None):
    """Grade the prompt-to-reply interval. An unfinished lane ends observation at VM stop."""
    events = {row["id"]: {} for row in rows}
    stopped = None
    boundary = None
    last = 0
    for line in path.read_text().splitlines():
        lane, event, timestamp = line.split()
        lane, timestamp = int(lane), int(timestamp)
        if timestamp < last or stopped is not None:
            raise ValueError("session clock events out of order")
        last = timestamp
        if event in ("stopped", "host_exit") and lane == -1:
            boundary = event
            stopped = timestamp
        elif lane in events and (
            (event == "sent" and not events[lane])
            or (event in ("reply", "history_reply", "diverged") and set(events[lane]) == {"sent"})
        ):
            events[lane][event] = timestamp
        else:
            raise ValueError("invalid session clock event")
    for row in rows:
        event = events[row["id"]]
        start = event.get("sent")
        reply = event.get("reply")
        history = event.get("history_reply")
        diverged = event.get("diverged")
        if diverged is not None and not row.get("fixed_divergence"):
            raise ValueError("diagnostic boundary lacks its verified source return")
        end = next((time for time in (reply, history, diverged, stopped) if time is not None), None)
        elapsed = end - start if start is not None and end is not None else None
        status = "not_submitted" if start is None else "incomplete"
        if history is not None:
            # History proves delivery by the observation time. The actual
            # publication may have happened at any point during the gap.
            status = "timing_unavailable" if limit is not None and elapsed > limit * 10**9 else "complete"
            elapsed = None
            boundary_event = "history_reply"
        elif limit is not None and elapsed is not None and elapsed > limit * 10**9:
            status = "timeout"
        elif diverged is not None:
            status = "fixed_divergence"
        elif reply is not None:
            status = "complete"
        if history is None:
            boundary_event = "reply" if reply is not None else "diverged" if diverged is not None else boundary
        row.update(session_sent_ns=start, session_reply_ns=reply, session_observed_until_ns=end if start is not None else None,
                   session_elapsed_ns=elapsed, session_status=status,
                   session_end_event=boundary_event if start is not None else None)
        if start is None and row.get("gateway_error") and not (row.get("file") or row.get("answer_sha256")):
            # The collector classified the missing delivery before this clock was read.
            from .grading import delivery_failure
            row["reason"] = delivery_failure(row)
