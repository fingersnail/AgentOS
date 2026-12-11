#!/usr/bin/env python3
"""Measure one foreground process and its children using the same Linux counters on both sides."""
import json
import os
from pathlib import Path
import sys
import time


# linux-ext binds /ext into both CLI namespaces. Source-tree callers use its checked-out copy.
folder = Path(__file__).resolve().parent
helpers = Path("/ext") if folder in (Path("/driver"), Path("/runner")) else folder.parents[1]/"tools/linux-ext"
sys.path.insert(0, str(helpers))
from process_account import run as account_child


def proportional_memory(directory, rss):
    try:
        for line in (directory/"smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                return int(line.split()[1]) * 1024, None
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        pass
    # Linux releases the address space before a zombie is reaped. A live
    # process with an unreadable rollup has unknown PSS, even if statm says 0.
    try:
        state = (directory/"stat").read_bytes().rsplit(b")", 1)[1].split()[0].decode("ascii")
    except PermissionError:
        return None, None
    return (0 if rss == 0 and state in ("Z", "X", "x") else None), state


def resident_bytes(root, processes=None):
    pending, seen, size = [root], set(), 0
    page = os.sysconf("SC_PAGE_SIZE")
    while pending:
        pid = pending.pop()
        if pid in seen:
            continue
        seen.add(pid)
        directory = Path("/proc") / str(pid)
        try:
            rss = int((directory/"statm").read_text().split()[1])*page
            threads = list((directory/"task").iterdir())
            if processes is not None:
                pss, state = proportional_memory(directory, rss)
                row = dict(pid=pid, threads=len(threads), rss_bytes=rss, pss_bytes=pss)
                if state is not None:
                    row["state"] = state
                processes.append(row)
            size += rss
            for thread in threads:
                try:
                    pending.extend(map(int, (thread/"children").read_text().split()))
                except (FileNotFoundError, ProcessLookupError):
                    continue
        except (FileNotFoundError, ProcessLookupError):
            continue
    return size


def run(argv, dest):
    peak = samples = 0
    timeline = []
    request = Path(dest).with_name("sample-wait") if os.environ.get("Q1_WAIT_SAMPLE") else None

    def sample(pid):
        nonlocal request, peak, samples
        if request and request.exists():
            # A short-lived helper may exit between procfs reads. Take one
            # fresh tree snapshot while the model requests are still held.
            for _ in range(2):
                processes = []
                size = resident_bytes(pid, processes)
                if processes and all(p["pss_bytes"] is not None for p in processes):
                    break
            output = request.with_name("waiting.json")
            temp = output.with_suffix(".tmp")
            temp.write_text(json.dumps(dict(at_ns=time.monotonic_ns(), processes=processes)))
            temp.replace(output)
            request = None
        else:
            size = resident_bytes(pid)
        peak = max(peak, size)
        if os.environ.get("Q1_RSS_SERIES") == "1":
            timeline.append([time.monotonic_ns(),size])
        samples += 1

    child = account_child(argv, sample=sample, interval=0.01)
    usage = child.usage
    result = dict(wall_ns=child.reaped_ns-child.started_ns, user_ns=round(usage.ru_utime*1e9),
                  system_ns=round(usage.ru_stime*1e9), peak_rss_bytes=max(peak, usage.ru_maxrss*1024),
                  rss_samples=samples, sample_period_ns=10_000_000)
    receipt = Path(dest)
    pending = receipt.with_suffix(".json.part")
    pending.write_text(json.dumps(result))
    pending.replace(receipt)
    if timeline:
        timeline.append([time.monotonic_ns(),0])
        Path(dest).with_name("rss.json").write_text(json.dumps(timeline))
    return child.returncode


if __name__ == "__main__":
    if Path(sys.argv[0]).name == "qemu-system-x86_64":
        sys.exit(run([os.environ["Q1_EMULATOR"], *sys.argv[1:]], os.environ["Q1_USAGE"]))
    sys.exit(run(sys.argv[2:], sys.argv[1]))
