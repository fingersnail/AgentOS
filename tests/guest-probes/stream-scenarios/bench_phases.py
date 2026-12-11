"""Collect guest-clock phase spans using the Q3/Q4 workloads and their validators."""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import shlex
from statistics import median
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tests"))
from bench import arguments, experiments, launcher_help, prepare_images, run_guest


def windows(rows):
    for r in rows:
        if r["kind"] == "env-iteration":
            for key in ("create", "rebind", "cross_call", "env_miss"):
                yield key, *r[key]
        elif r["kind"] == "mechanism":
            for key in ("rebind", "fragment", "cross_call"):
                yield "pure_" + key, *r[key]
        elif r["kind"] == "recovery":
            yield "missing_to_finish", r["missing_ns"], r["finished_ns"]
            yield "repair", r["missing_ns"], r["patched_ns"]
            yield "wake", r["patched_ns"], r["resumed_ns"]
            yield "finish", r["resumed_ns"], r["finished_ns"]
        elif r["kind"] == "step":
            yield "step", r["begin_ns"], r["end_ns"]
        elif r["kind"] == "edit":
            yield "edit", r["requested_ns"], r["applied_ns"]
        elif r["kind"] == "code-wait":
            yield "code_wait", r["missing_ns"], r["resumed_ns"]


def distribution(rows):
    spans = [span for r in rows if r["kind"] == "phase-trace" for span in r["spans"]]
    if not spans:
        raise ValueError("build the supplied ELF with AGENT_STREAM_TIMING=1")
    observations = defaultdict(list)
    for key, start, end in windows(rows):
        # Concurrent generation is intentional in Q3. Only the synchronous
        # producer on the code-miss path belongs to that operation.
        active = [(name, a, b) for name, a, b in spans if a < end and start < b
                  and (name != "Generate" or key == "code_wait")]
        marks = sorted({start, end, *(max(start, a) for _, a, _ in active),
                        *(min(end, b) for _, _, b in active)})
        costs = defaultdict(int)
        for lo, hi in zip(marks, marks[1:]):
            # Assign nested intervals to the innermost service once.
            cover = [(b-a, name) for name, a, b in active if a <= lo and hi <= b]
            costs[min(cover)[1] if cover else "Other"] += hi - lo
        ready = [b for name, _, b in active if name == "Signal" and start <= b < end]
        dispatch = [b for name, _, b in active if name == "Dispatch" and start < b <= end]
        observations[key].append({"total": end - start, "exclusive": costs,
                                  "signal_to_dispatched": min(dispatch) - min(ready)
                                  if ready and dispatch and min(ready) <= min(dispatch) else None})
    return observations


def summary(observations):
    result = {}
    for key, samples in observations.items():
        ordered = sorted(samples, key=lambda r: r["total"])
        tail = ordered[math.ceil(.99 * len(ordered)) - 1:]

        def shares(group):
            total = sum(r["total"] for r in group)
            sums = defaultdict(int)
            for r in group:
                for phase, duration in r["exclusive"].items():
                    sums[phase] += duration
            return {k: round(100*v/total, 2) for k, v in
                    sorted(sums.items(), key=lambda pair: -pair[1])}

        wakes = [r["signal_to_dispatched"] for r in samples if r["signal_to_dispatched"] is not None]
        result[key] = {"count": len(ordered), "median": median(r["total"] for r in ordered),
                       "p99": tail[0]["total"], "shares_pct": shares(ordered),
                       "tail_shares_pct": shares(tail),
                       "signal_to_dispatched_median": median(wakes) if wakes else None}
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--elf", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--steps", type=int, default=64)
    parser.add_argument("--iterations", type=int, default=128)
    parser.add_argument("cases", nargs="+", choices=("q4-mechanisms", "q4-operations", "q4-missing", "q3-stream", "q5-no-native-q3-stream"))
    opts = parser.parse_args()
    args = arguments(["--accel", "kvm"])
    args.launcher_help = launcher_help(args.runner)
    args.ablation_cases = {"q3-stream"} if "q5-no-native-q3-stream" in opts.cases else set()
    opts.out.mkdir(parents=True, exist_ok=True)
    entries = {s.name: s for s in experiments()}
    with tempfile.TemporaryDirectory() as wd:
        wrapper = Path(wd) / "run"
        wrapper.write_text("#!/bin/sh\nexec " + shlex.quote(args.runner) + " --kernel "
                           + shlex.quote(str(opts.elf.resolve(strict=True))) + ' "$@"\n')
        wrapper.chmod(0o700)
        args.runner = str(wrapper)
        for case in opts.cases:
            spec = entries[case]
            if case in ("q4-operations", "q4-mechanisms"):
                points = [(case, {"iterations": opts.iterations})]
            elif case == "q4-missing":
                points = [(f"{case}-{kind}", {"failure": kind, "blocks": 8, "work": 1024})
                          for kind in ("command", "dependency", "interface")]
            else:
                points = [(case, {"emit_us": 300, "steps": opts.steps, "work": 1024})]
            for label, params in points:
                all_samples = defaultdict(list)
                for i in range(opts.trials):
                    seed = 17 + i
                    with tempfile.TemporaryDirectory(dir=wd) as volume:
                        args.volume_dir = Path(volume)
                        prepare_images(args)
                        records, _ = run_guest(spec, params, seed, args)
                    spec.analyze(records, params, seed)
                    (opts.out / f"{label}-{seed}.json").write_text(json.dumps(records, separators=(",", ":")))
                    for key, values in distribution(records).items():
                        all_samples[key].extend(values)
                (opts.out / f"{label}-summary.json").write_text(json.dumps(summary(all_samples), indent=2))
                print(label, opts.out, flush=True)


if __name__ == "__main__":
    main()
