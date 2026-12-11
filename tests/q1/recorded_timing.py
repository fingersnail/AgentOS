"""Ordinal-specific timing for replay of a recorded task on either protocol."""
import json
from .file_plan import digest


def check_pair(pair):
    if (not isinstance(pair, (tuple, list)) or len(pair) != 2 or any(type(t) is not int for t in pair)
            or not 0 <= pair[0] <= pair[1]):
        raise ValueError("invalid recorded first/last output offsets")
    return pair


def from_tape(directory, script):
    data = (directory / "transport/calls.json").read_bytes()
    if digest(data) != script["calls_sha256"]:
        raise ValueError("timing source differs from the recorded script")
    calls = json.loads(data)["calls"]
    if len(calls) != len(script["rounds"]):
        raise ValueError("timing and logical round counts differ")
    result = []
    for i, call in enumerate(calls):
        offsets = call["delta_times_ns"]
        if call["ordinal"] != i or call["status"] != "complete":
            raise ValueError(f"timing source has a different logical round {i}")
        if not offsets:
            return None
        result.append(check_pair([offsets[0], offsets[-1]]))
    return result


def schedule(events, indices, pair):
    """Keep the encoded bytes. Unstreamed JSON has one wire write at each endpoint."""
    first, last = check_pair(pair)
    if not events:
        raise ValueError("empty encoded reply")
    if len(events) == 1 and first != last:
        data = events[0]
        if len(data) < 2:
            raise ValueError("reply too short for two distinct wire times")
        return [data[:1], data[1:]], [first, last], 0
    start = indices[0] if indices else 0
    end = indices[-1] if indices else len(events) - 1
    if end == start and first != last:
        end = len(events) - 1
        if end == start:
            # A final data frame with no trailer still needs two writes.
            frame = events[end]
            events = [*events[:end], frame[:1], frame[1:]]
            end += 1
    times = [0 if i < start else last if i >= end else first + (last-first)*(i-start)//(end-start)
             for i in range(len(events))]
    return events, times, start


def verify(receipt, pair):
    first, last = check_pair(pair)
    targets, observed = receipt["target_ns"], receipt["observed_ns"]
    index = receipt["recorded_first_frame"]
    if (receipt.get("recorded_ns") != list(pair) or len(targets) != len(observed) or not 0 <= index < len(targets)
            or targets[index] != first or targets[-1] != last
            or observed[index] < first or observed[-1] < last):
        raise ValueError("transport did not deliver the registered first/last timing for this round")
