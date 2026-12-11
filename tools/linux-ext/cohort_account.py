"""Sample the actual CLI tree inside its task namespace, including concurrent thread peaks."""

import json
from pathlib import Path
import sys
from process_account import run

sys.path.insert(0, "/runner")
from account import resident_bytes


def main(dest, argv):
    peak = threads = processes = samples = 0

    def sample(pid):
        nonlocal peak, threads, processes, samples
        rows = []
        peak = max(peak, resident_bytes(pid, rows))
        processes = max(processes, len(rows))
        threads = max(threads, sum(row["threads"] for row in rows))
        samples += 1

    child = run(argv, sample=sample, interval=0.05)
    usage = child.usage
    Path(dest).write_text(
        json.dumps(
            dict(
                wall_ns=child.reaped_ns - child.started_ns,
                spawned_ns=child.spawned_ns,
                reaped_ns=child.reaped_ns,
                user_ns=round(usage.ru_utime * 1e9),
                system_ns=round(usage.ru_stime * 1e9),
                peak_rss_bytes=max(peak, usage.ru_maxrss * 1024),
                peak_processes=processes,
                peak_threads=threads,
                rss_samples=samples,
                sample_period_ns=50_000_000,
            )
        )
    )
    return child.returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1], sys.argv[2:]))
