#!/usr/bin/env python3
"""Extract a complete serial measurement export and write a JSON timeline."""
import argparse
import json
import sys

def object_id(field):
    if field == "-":
        return None
    kind, number = field.split(".")
    if len(number) != 32:
        raise ValueError("invalid 128-bit object ID")
    int(number, 16)
    return {"kind": bytes.fromhex(kind).decode(), "id": number}

def decode(lines):
    state = "waiting"
    records, lost = [], {}
    for line in lines:
        if not line.startswith("measure "):
            continue
        fields = line.split()[1:]
        if fields == ["begin"] and state == "waiting":
            state = "reading"
            continue
        if state != "reading":
            raise ValueError("unexpected measurement record outside export")
        match fields:
            case ["record", ns, cpu, kind, obj, activity, cause, value] if kind.startswith("x"):
                records.append(dict(time_ns=int(ns), cpu=int(cpu), kind=bytes.fromhex(kind[1:]).decode(),
                                    object=object_id(obj), activity=object_id(activity),
                                    cause=object_id(cause), value=int(value)))
            case ["lost", cpu, count]:
                lost[cpu] = lost.get(cpu, 0) + int(count)
            case ["end", count] if int(count) == len(records):
                state = "complete"
            case _:
                raise ValueError("invalid measurement line or record count")
    if state != "complete":
        raise ValueError("missing or incomplete measurement export")
    records.sort(key=lambda r: (r["time_ns"], r["cpu"]))
    return {"records": records, "lost_by_cpu": lost}

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=argparse.FileType("r", encoding="utf-8"), nargs="?", default=sys.stdin)
    args = parser.parse_args()
    try:
        json.dump(decode(args.capture), sys.stdout, ensure_ascii=False, indent=2)
        print()
    except ValueError as e:
        parser.exit(1, f"decode-measure: {e}\n")
