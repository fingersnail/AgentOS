"""Export paper trace figures, per-wake timing and paired ablations."""

from collections import Counter, defaultdict
import json
from statistics import median

from benchmarks.artifacts import read_json
from paper_eval import figures, provenance
from q1.metrics import qemu_resources, summarize, trace_paths
from q1.wake_timing import wake_parts


def trace(e, a, raw):
    waiting = figures.waiting_source(a.repo, a.history)
    dirs = {p.parents[1].name: p.parent for p in sorted(raw.glob("*/q1-trace-final/trials.csv"))}
    batches, sources, segments, ablations = [], [], [], []
    quality = Counter()
    origins = defaultdict(list)
    rate_comparisons = []
    trace_trials = {}
    for batch, directory in dirs.items():
        run = read_json(directory / "run.json")
        if run["kernel_sha256"] != e.sha:
            raise ValueError("trace ELF mismatch")
        sources.append(directory / "trials.csv")
        trace_trials[batch] = figures.rcsv(directory / "trials.csv")
        for r in trace_trials[batch]:
            if r["variant"] != "full" or r["warmup"].lower() == "true":
                continue
            if r["status"] != "MEASURED":
                e.limits.setdefault("incomplete_trace_attempts", []).append([batch, r["directory"], r["status"]])
                continue
            label = batch.replace("synthetic-", "").replace("trace-", "")
            label = {"1000": "1k", "10000": "10k"}.get(label, label)
            folder = directory / r["directory"]
            wakes = folder / "wakes.jsonl"
            paths = [directory / "trials.csv", wakes, folder / "usage.json"]
            if (folder / "vcpu-window.json").is_file():
                paths.append(folder / "vcpu-window.json")
            if (folder / "finished.jsonl").is_file():
                paths.append(folder / "finished.jsonl")
            sources.extend(paths[1:])
            origins[label].append((r["directory"], paths, r["interference"]))
            quality[r["interference"]] += 1
            elapsed = []
            with wakes.open() as stream:
                for w in map(json.loads, stream):
                    elapsed.append(w["elapsed_ns"])
                    if not {"published_ns", "previous_end_ns", "step_ns"} <= w.keys():
                        e.limits["Q241"] = f"{wakes} lacks original owner termination/publication/step timestamps"
                        continue
                    segments.append([batch, r["directory"], w["turn_id"], *wake_parts(w)])
            batches.append((label, batch, folder, r, elapsed))
        comparisons = figures.rcsv(directory / "ablation.csv")
        if comparisons and "median_ratio" not in comparisons[0]:
            for trial in run["trials"]:
                folder = directory / trial["directory"]
                receipt = folder / "guest-summary.json"
                counts = read_json(receipt).get("mechanism_counts", {}) if receipt.exists() else {}
                trial["trace_paths"] = trace_paths(counts, trial["variant"])
                trial.update(qemu_resources(folder))
            _, comparisons = summarize(run["trials"])
        for row in comparisons:
            full, disabled = (float(row[k]) if row[k] not in ("", None) else None for k in ("median_full", "median_disabled"))
            comparison = [
                row["variant"],
                row["metric"],
                row["pairs"],
                full,
                disabled,
                row.get("median_ratio"),
                row["paired_sd"], row.get("full_attempts"), row["attempts"],
                row.get("completed_pairs", row["pairs"]), row.get("timeout_pairs"),
            ]
            rate_comparisons.append([batch, *comparison])
            paper_metrics = {
                "wall_ns",
                "cpu_ns",
                "wake_p99_ns",
                "turn_system_p99_ns",
                "first_token_p50_ns",
                "connections",
                "copied_bytes",
                "peak_rss_bytes",
                "guest_peak_bytes",
            }
            if row["metric"] in paper_metrics and (a.smoke or batch == "trace-10000"):
                ablations.append(comparison)
    if not a.smoke:
        counts = {name: sum(r["variant"] == "full" and r["warmup"].lower() != "true" for r in trials)
                  for name, trials in trace_trials.items()}
        if counts != dict.fromkeys(
            ("trace-100", "trace-1000", "trace-10000", "synthetic-x4", "synthetic-x16"), 3
        ):
            raise ValueError("missing formal trace cells or rounds")
    if not dirs:
        raise ValueError("no trace trial archives")

    labels = {batch: label for label, batch, *_ in batches}

    def origin(name, row):
        if name == "fig11-trace-linux-cli-rss":
            return provenance.population(
                [waiting],
                1,
                "historical",
                None,
                {"cli": row["cli"], "size": row["clis"]},
            )
        label = row.get("scale") or labels[row["batch"]]
        selected = [entry for entry in origins[label] if "run" not in row or entry[0] == row["run"]]
        return provenance.population(
            [path for _, paths, _ in selected for path in paths],
            len(selected),
            Counter(q for _, _, q in selected),
            e.sha,
            {"scale": label, "runs": [d for d, _, _ in selected]},
        )

    write = e.writer(sources, len(batches), quality, detail=origin)
    figures.trace(write, batches, a.history, waiting)
    # Linux working set observations have a separate kernel-independent source.
    e.tables["fig11-trace-linux-cli-rss"].update(
        kernel_sha256=None,
        trials=1,
        d38="historical",
        sources=[str(waiting)],
    )
    write(
        "wake-segments",
        [
            "batch",
            "run",
            "turn",
            "published_ns",
            "previous_end_ns",
            "step_ns",
            "raw_ns",
            "owner_queue_ns",
            "mechanism_ns",
            "publish_to_inbox_ns",
            "inbox_to_ready_ns",
            "ready_to_claim_ns",
            "claim_to_step_ns",
        ],
        segments,
    )
    write_segment_summary(write, segments)
    name = "fig16-ablation-trace"

    def ablation_origin(name, row):
        batch = row.get("batch", next(iter(dirs)) if a.smoke else "trace-10000")
        directory = dirs[batch]
        trials = [
            t
            for t in trace_trials[batch]
            if t["warmup"].lower() != "true" and t["variant"] in ("full", row["variant"])
        ]
        return provenance.population(
            [directory / "ablation.csv", directory / "trials.csv", directory / "run.json",
             *(directory / t["directory"] / "guest-summary.json" for t in trials
               if (directory / t["directory"] / "guest-summary.json").exists())],
            len(trials),
            Counter(t["interference"] for t in trials),
            e.sha,
            {"batch": batch, "variant": row["variant"], "metric": row["metric"]},
        )

    write = e.writer(
        [p / "ablation.csv" for p in dirs.values()], len(batches), quality, detail=ablation_origin
    )
    write(name, e.schemas[name], ablations)
    write("trace-ablation-by-rate", ["batch", *e.schemas[name]], rate_comparisons)


def write_segment_summary(write, segments):
    per_run = defaultdict(list)
    for segment in segments:
        per_run[segment[0], segment[1]].append(segment[6:])
    summaries = []
    for (batch, trial), values in per_run.items():
        for metric, series in zip(
            (
                "raw",
                "owner_queue",
                "mechanism",
                "publish_to_inbox",
                "inbox_to_ready",
                "ready_to_claim",
                "claim_to_step",
            ),
            zip(*values),
        ):
            valid = sorted(n for n in series if n is not None)
            if valid:
                summaries.append([batch, trial, metric, len(valid), median(valid), figures.pct(valid, 0.99)])
    write("wake-segment-summary", ["batch", "run", "metric", "samples", "p50_ns", "p99_ns"], summaries)
