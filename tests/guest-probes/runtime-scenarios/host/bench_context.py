"""Measure a context population, its sealed prefix and timed restore receipts."""
import argparse
import csv
import json
import os
from pathlib import Path
import re
import statistics
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tools"))
from qemu_guest import collect, command


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--elf", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--agents", type=int, required=True)
    p.add_argument("--share", type=int, choices=(0, 1), required=True)
    p.add_argument("--max-rounds", type=int, choices=(1, 5, 20, 50), default=50)
    p.add_argument("--quick", action="store_true", help="sample the final readback")
    p.add_argument("--memory-mib", type=int, default=2048)
    args = p.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    name = f"n{args.agents}-share{args.share}"
    with tempfile.TemporaryDirectory(prefix="agent-context-") as tmp:
        temp = Path(tmp)
        disk = temp / "volume.img"
        with disk.open("wb") as stream:
            stream.truncate(max(32 << 20, args.agents * 512 * 1024))
        config = temp / "config"
        config.write_text(f"CONTEXT_AGENTS={args.agents}\nagentos.context_sharing={args.share}\n"
                          f"CONTEXT_MAX_ROUNDS={args.max_rounds}\nCONTEXT_RESTORE_ALL={int(not args.quick)}\n")
        log = args.out / (name + ".log")
        cmd = command(args.elf, "bench-context-scale", cpus=4, timeout=7200,
                      memory=args.memory_mib, disk=disk, config=config)
        with log.open("w") as output:
            collect(cmd, timeout=7230, marker="bench-context-scale: ok",
                    on_line=lambda line: print(line, file=output))
        lines = log.read_text().splitlines()
        rows = [json.loads(s.removeprefix("context-scale ")) for s in lines if s.startswith("context-scale ")]
        setup, *measurements = rows
        assert (setup["agents"], setup["share"]) == (args.agents, bool(args.share))
        summaries = [r for r in measurements if "sleeping" in r]
        assert [r["depth"] for r in summaries] == [d for d in (1, 5, 20, 50) if d <= args.max_rounds]
        [witness] = [m for line in lines if (m := re.fullmatch(
            r"context-shared-prefix sealed_copies=(\d+) prefix_bytes=(\d+)", line))]
        copies, prefix_size = map(int, witness.groups())
        assert prefix_size == setup["prefix_bytes"]
        assert copies == 1
        final = summaries[-1]
        receipts = [r for r in measurements if "owner" in r and r["depth"] == args.max_rounds]
        owners = {r["owner"] for r in receipts}
        assert len(owners) == len(receipts) == final["restored"]
        assert owners <= set(range(args.agents))
        assert len(owners) == (min(32, args.agents) if args.quick else args.agents)
        assert all(0 <= r["in_ns"] <= r["readback_ns"] for r in receipts)
        restore = dict(restored=len(owners), elapsed_ns=final["restore_elapsed_ns"])
        for key in ("in_ns", "readback_ns"):
            times = sorted(r[key] for r in receipts)
            restore[key] = dict(p50=statistics.median(times), p99=times[(99 * len(times) - 1) // 100],
                                max=times[-1])
        with (args.out / (name + ".csv")).open("w", newline="") as report:
            writer = csv.writer(report)
            writer.writerow(["agents", "share", "rounds", "metric", "samples", "median", "p99", "max"])
            for row in summaries:
                samples = [r for r in measurements if "owner" in r and r["depth"] == row["depth"]]
                assert len({r["owner"] for r in samples}) == len(samples) == row["samples"]
                values = {k: [r[k] for r in samples if r[k] is not None]
                          for k in samples[0] if k not in ("depth", "owner")}
                values.update(ram_per_owner=[row["ram_bytes"] / row["sleeping"]],
                              swap_per_owner=[row["swap_bytes"] / row["sleeping"]], prefix_blocks=[copies])
                for key, nums in values.items():
                    writer.writerow([args.agents, args.share, row["depth"], key, len(nums),
                                     statistics.median(nums), sorted(nums)[(99 * len(nums) - 1) // 100], max(nums)])
        (args.out / (name + ".json")).write_text(json.dumps(dict(elf=str(args.elf),
            prefix_source="in-memory sealed context census",
            cpus=sorted(os.sched_getaffinity(0)), memory_mib=args.memory_mib, prefix_blocks=copies,
            restore=restore, results=rows)))
        print(json.dumps(restore))


if __name__ == "__main__":
    main()
