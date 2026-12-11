"""Read the mechanism switches acknowledged by the guest serving a checkpoint."""
import json
from pathlib import Path


def boot_mechanisms(checkpoint):
    path = Path(str(checkpoint) + ".mechanisms.log")
    try:
        line = path.read_text(encoding="utf-8").strip()
        if not line.startswith("m4 demo "):
            return None
        event = json.loads(line[len("m4 demo "):])
    except (FileNotFoundError, UnicodeError, json.JSONDecodeError):
        return None
    if isinstance(event, dict) and event.get("kind") == "mechanisms":
        flags = event.get("effective")
        if isinstance(flags, dict) and all(type(v) is int and v in (0, 1) for v in flags.values()):
            return flags
    return None
