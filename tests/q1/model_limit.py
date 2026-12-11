"""D47 boot policy for fixed-provider workloads."""
from collections import Counter
from itertools import accumulate
import os
import re


def fixed_model_policy(width, switches=None, *, timeout=120):
    """Size the fixed gateway for a burst at the registered width, retaining explicit limits."""
    settings = dict(switches or {})
    settings.setdefault("MODEL_TIMEOUT_MS", max(120_000, (timeout or 0) * 1000))
    settings.setdefault("HTTP_LISTEN_BACKLOG", max(12, width))
    settings.setdefault("HTTP_MAX_CONNECTIONS", max(12, width))
    settings.setdefault("HTTP_MAX_WEBSOCKETS", max(1024, width + 16))
    override = os.environ.get("AGENT_OS_TEST_MODEL_IN_FLIGHT")
    if override is not None:
        if "MODEL_IN_FLIGHT" in settings:
            raise ValueError("two sources of MODEL_IN_FLIGHT")
        if not re.fullmatch(r"[1-9][0-9]*", override):
            raise ValueError("invalid AGENT_OS_TEST_MODEL_IN_FLIGHT")
        return settings, int(override)
    limit = settings.setdefault("MODEL_IN_FLIGHT", max(16, width))
    return settings, int(limit)


def provider_backlog(width):
    return max(256, 2 * width) if width > 256 else 256


def peak_in_flight(intervals):
    """Peak overlapping provider requests on half-open monotonic time intervals."""
    edges = []
    for start, end in intervals:
        if type(start) is int and type(end) is int and 0 <= start < end:
            edges.extend(((start, 1), (end, -1)))
    return max(accumulate(delta for _, delta in sorted(edges)), default=None)


def trace_limit(plan):
    """Peak of the planned model intervals across copies, on the plan's millisecond clock."""
    edges = Counter()
    for copy in plan["copies"]:
        for turn in plan["groups"][copy["template"]]["turns"]:
            arrival = turn["at_ms"] + copy["offset_ms"]
            recorded = turn.get("recorded_at_ms", turn["at_ms"])
            cursor = arrival
            for phase in turn["phases"]:
                start = phase.get("at_ms")
                if start is not None:
                    cursor = max(cursor, arrival + start - recorded)
                duration = phase.get("duration_ms") or 0
                if phase["kind"] == "model":
                    # A call with no recorded wait still occupies a slot on dispatch.
                    duration = max(1, duration)
                    edges[cursor] += 1
                    edges[cursor + duration] -= 1
                cursor += duration
    active, peak = 0, 1
    for at in sorted(edges):
        active += edges[at]
        peak = max(peak, active)
    return peak


def account_limit(config):
    for line in config.read_text().splitlines():
        key, sep, value = line.partition("=")
        if sep and key == "MODEL_IN_FLIGHT":
            return int(value)
    return 16
