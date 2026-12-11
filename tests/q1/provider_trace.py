"""Publish and verify the chronological order of a fixed provider's JSONL trace."""
import json
from pathlib import Path
from shutil import copymode
from tempfile import TemporaryDirectory


def arrival_order(row):
    if not isinstance(row, dict):
        raise ValueError("provider.jsonl requires JSON objects")
    begin = row.get("begin_ns")
    session = row.get("index", row.get("session", -1))
    sequence = row.get("sequence", -1)
    if type(begin) is not int:
        raise ValueError("provider.jsonl requires an integer begin_ns")
    if type(session) is not int or type(sequence) is not int:
        raise ValueError("provider.jsonl requires integer session and sequence values when present")
    return begin, session, sequence


def sort_provider_trace(path):
    # Encoder shards append independently. After they have closed, publish one
    # ordered file and preserve each original JSON record, including duplicates.
    with path.open("rb") as stream:
        lines = sorted((line for line in stream if line.strip()),
                       key=lambda line: arrival_order(json.loads(line)))
    with TemporaryDirectory(dir=path.parent) as folder:
        pending = Path(folder)/path.name
        with pending.open("wb") as stream:
            stream.writelines(line if line.endswith(b"\n") else line + b"\n" for line in lines)
        copymode(path, pending)
        pending.replace(path)


def read_provider_trace(path):
    rows = []
    previous, previous_line = None, 0
    with path.open("rb") as stream:
        for number, line in enumerate(stream, 1):
            if not line.strip():
                continue
            row = json.loads(line)
            key = arrival_order(row)
            if previous is not None and key < previous:
                raise ValueError(f"{path}:{number}: provider trace out of order by "
                                 f"(begin_ns, session, sequence): {key} follows {previous} on line {previous_line}")
            rows.append(row)
            previous, previous_line = key, number
    return rows
