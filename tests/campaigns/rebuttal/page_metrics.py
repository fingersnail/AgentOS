"""Read the Linux mapping census and the tool-volume barrier at their original sampling points."""

import hashlib
import json
from collections import defaultdict
from pathlib import Path
from statistics import median


BATCH = ("launch_guest_bytes", "text_mappings", "text_frames", "shared_text_bytes")
VOLUME = ("used_bytes", "frame_bytes", "heap_bytes", "address_spaces", "volume_rx_spaces", "rx_mappings",
          "file_pages", "distinct_backings", "mismatched_pages", "projected_mappings", "max_spaces_per_page")


def observations(path):
    if path.suffix == ".json":
        yield json.loads(path.read_bytes())
        return
    with path.open(errors="replace") as log:
        for line in log:
            if "tool-volume-sample {" in line:
                yield json.loads(line.split("tool-volume-sample ", 1)[1])
            elif line.startswith("linux-compat: {"):
                record = json.loads(line.removeprefix("linux-compat: "))
                if "processes" in record:
                    yield record


def measurements(record):
    if "processes" in record:
        scope = f"process-batch/{len(record['processes'])}proc/{record['environments']}env/{record['cpus']}cpu"
        mappings, frames = record.get("text_mappings"), record.get("text_frames")
        shared = (mappings - frames) * 4096 if mappings is not None and frames is not None else None
        if shared is not None and "shared_text_bytes" in record and record["shared_text_bytes"] != shared:
            raise ValueError("shared_text_bytes differs from the measured mapping and frame counts")
        record = dict(record, shared_text_bytes=shared)
        fields, reason = BATCH, record.get("page_census_unavailable")
    elif "used_bytes" in record and any(k in record for k in VOLUME[3:]):
        scope, fields, reason = "tool-volume-barrier", VOLUME, record.get("unavailable_reason")
    else:
        raise ValueError("expected a Linux process batch or a tool-volume barrier measurement")
    for metric in fields:
        value = record.get(metric)
        if value is not None and type(value) is not int:
            raise ValueError(f"{scope}/{metric}: expected a measured integer or null")
        missing = reason if metric not in ("launch_guest_bytes", "used_bytes", "frame_bytes", "heap_bytes") else None
        yield scope, metric, value, (missing or "absent from source receipt") if value is None else None


def write_pages(stage, samples, table):
    rows, grouped = [], defaultdict(list)
    for label, filename in samples:
        path = Path(filename).resolve(strict=True)
        with path.open("rb") as stream:
            sha = hashlib.file_digest(stream, "sha256").hexdigest()
        count = 0
        for count, sample in enumerate(observations(path), 1):
            for scope, metric, value, reason in measurements(sample):
                rows.append(dict(label=label, scope=scope, metric=metric, value=value, reason=reason,
                                 receipt=str(path), receipt_sha256=sha, sample=count))
                grouped[label, scope, metric].append(value)
        if not count:
            raise ValueError(f"{path}: no process batch or tool-volume barrier sample")
    summary = []
    for (label, scope, metric), values in sorted(grouped.items()):
        n = sum(v is not None for v in values)
        summary.append(dict(label=label, scope=scope, metric=metric, observed=n, total=len(values),
                            median=median(values) if n == len(values) else None))
    table(stage / "page-samples.csv",
          ["label", "scope", "metric", "value", "reason", "receipt", "receipt_sha256", "sample"], rows)
    table(stage / "page-summary.csv", ["label", "scope", "metric", "observed", "total", "median"], summary)
    plot_sharing(stage, summary)
    with (stage / "TABLES.md").open("a") as report:
        report.write("\n## Linux page sharing\n\n")
        report.write("Page counts and bytes are reported at their original sampling points. "
                     "An empty median or a gap in the figure identifies a group with missing observations.\n")
        missing = sorted({(r["label"], r["scope"]) for r in summary if r["median"] is None})
        for label, scope in missing:
            report.write(f"\n- {label} ({scope}) has unavailable metrics. See page-samples.csv for the reasons.\n")


def plot_sharing(stage, summary):
    import matplotlib
    matplotlib.use("Agg")
    from matplotlib import pyplot as plt

    series = defaultdict(list)
    for row in summary:
        if row["metric"] in ("shared_text_bytes", "distinct_backings"):
            series[row["scope"], row["metric"]].append(row)
    fig, axes = plt.subplots(len(series), 1, figsize=(7, 2.8 * len(series)), squeeze=False, constrained_layout=True)
    for ax, ((scope, metric), records) in zip(axes[:, 0], sorted(series.items())):
        for i, row in enumerate(records):
            if row["median"] is None:
                ax.text(i, .5, "unavailable", color="dimgray", ha="center", transform=ax.get_xaxis_transform())
            else:
                ax.plot(i, row["median"], "o", color="tab:blue")
        ax.set(xlim=(-.5, len(records) - .5), title=scope, ylabel=metric, xticks=range(len(records)),
               xticklabels=[r["label"] for r in records])
        if all(r["median"] is None for r in records):
            ax.set_yticks([])
    fig.savefig(stage / "page-sharing.pdf")
    plt.close(fig)
