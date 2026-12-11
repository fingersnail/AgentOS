#!/usr/bin/env python3
"""PATH entry for run-qemu.sh. wait4 accounts only for the real emulator."""
import json
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]/"tools/linux-ext"))
from process_account import run as account_child


def main():
    emulator = os.environ["AGENT_BENCH_EMULATOR"]
    args = sys.argv[1:]
    child = account_child([emulator, *args])
    usage = child.usage
    machine = args[args.index("-machine") + 1] if "-machine" in args else ""
    accel = next((v[6:] for v in machine.split(",") if v.startswith("accel=")), None)
    if "-accel" in args:
        accel = args[args.index("-accel") + 1].split(",")[0]
    result = {"pid": child.pid, "accel": accel, "memory_arg": args[args.index("-m") + 1] if "-m" in args else None,
              "wall_ns": child.reaped_ns - child.started_ns, "user_ns": round(usage.ru_utime * 1e9),
              "system_ns": round(usage.ru_stime * 1e9), "peak_rss_bytes": usage.ru_maxrss * 1024}
    Path(os.environ["AGENT_BENCH_RUSAGE"]).write_text(json.dumps(result))
    return child.returncode


if __name__ == "__main__":
    sys.exit(main())
