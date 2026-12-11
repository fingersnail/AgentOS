"""Project raw measurements into the figure schemas while preserving raw file identities."""

from collections import Counter, defaultdict
import csv
import json
from pathlib import Path

from benchmarks.artifacts import digest_file as digest, read_json as read
from paper_eval import figures, provenance
from paper_eval.trace import trace, wake_parts
from q1 import terminal_sources
from q1.compare_file_runs import compare as compare_file_runs


def only(pattern):
    files = list(pattern)
    if len(files) != 1:
        raise ValueError(f"expected one raw result, found {files}")
    return files[0]


class Export:
    def __init__(self, out, sha):
        self.data = out / "figures/data"
        self.data.mkdir(parents=True, exist_ok=True)
        self.sha = sha
        self.schemas = read(Path(__file__).with_name("schemas.json"))
        self.tables = {}
        self.limits = {}
        self.sources = {}
        self.provenance = out / "row-sources.jsonl"

    def writer(self, sources, trials, d38, kernel=True, detail=None):
        def write(name, header, rows):
            if name in self.schemas and header != self.schemas[name]:
                raise ValueError(f"column mismatch in {name}")
            path = self.data / (name + ".csv")
            with path.open("w", newline="") as stream:
                writer = csv.writer(stream)
                writer.writerow(header)
                writer.writerows(rows)
            with self.provenance.open("a") as ledger:
                for i, values in enumerate(rows, 1):
                    row = dict(zip(header, values, strict=True))
                    origin = (
                        detail(name, row)
                        if detail
                        else provenance.population(sources, trials, d38, self.sha if kernel else None)
                    )
                    for source in origin["sources"]:
                        if source not in self.sources:
                            self.sources[source] = digest(Path(source))
                    ledger.write(json.dumps(dict(table=name, row=i, **origin), ensure_ascii=False) + "\n")
            self.tables[name] = dict(
                file=str(path),
                columns=header,
                rows=len(rows),
                sources=[str(p) for p in sources],
                kernel_sha256=self.sha if kernel else None,
                trials=trials,
                d38=d38,
            )

        return write


def background(e, a):
    chapter = a.history / "chapter"
    t155 = a.history
    quality = a.repo / "tests/host/agents/worker-evaluation-results.csv"
    if not quality.is_file():
        # Frozen source trees store the original measurement alongside the worker.
        quality = a.repo / "agents/install/tests/worker-evaluation-results.csv"
    publication = chapter / "coordination-82oq05bj/publication.csv"
    waiting = figures.waiting_source(a.repo, a.history)
    scheduler = publication.with_name("default-scheduler.csv")
    recovery = chapter / "recovery-45r32uay/recovery.csv"
    paths = {
        "fig2-workload-a-trace": ([publication], 1),
        "fig2-workload-b-realmodel-runs": ([quality], 15),
        "fig3-mismatch-a-memory": ([waiting], 1),
        "fig3-mismatch-b-steps": ([a.linux_steps], 4),
        "bg-linux-default-scheduler": ([scheduler], 400),
        "bg-linux-recovery": ([recovery], 3),
    }

    def write(name, header, rows):
        sources, trials = paths[name]

        def origin(name, row):
            count = row.get("sessions", row.get("rounds", 1))
            return provenance.population(sources, count, "unrecorded in historical table", None, row)

        e.writer(sources, trials, "historical; see raw source", False, detail=origin)(name, header, rows)

    figures.background_population(write, t155, quality)
    figures.background_linux(write, t155, a.linux_steps, waiting)
    e.limits["real-model"] = (
        "Original graded runs retained with their historical kernel. A live provider and the identical model are required for new model outcomes."
    )


def micro(e, a, category, raw):
    folder = only((raw / category).glob("*/run.json")).parent
    report = read(folder / "run.json")
    if report["kernel_sha256"] != e.sha:
        raise ValueError("microbenchmark ELF mismatch")
    trials = [t for p in report["points"] for t in p["trials"]]
    incomplete = [
        (p["experiment"], p["params"], p["status"], p.get("reason"))
        for p in report["points"]
        if p["status"] != "PASS"
    ]
    if incomplete:
        e.limits[category + "-points"] = incomplete
    quality = Counter(t.get("quality", {}).get("status", "unknown") for t in trials)
    sources = [folder / "run.json", folder / "dispersion.csv"]
    detail = lambda n, r: provenance.micro_population(n, r, report["points"], sources, e.sha)
    write = e.writer(sources, len(trials), quality, detail=detail)
    if category == "m5":
        population = [r for r in figures.rcsv(folder / "dispersion.csv") if r["scope"] == "all"]
        missing = [r for r in population if r["median"] in (None, "") or r["p99"] in (None, "")]
        if missing:
            e.limits["m5-incomplete-metrics"] = [{k:r.get(k) for k in ("experiment", "params", "metric", "trials",
                                                           "completed_trials", "timeouts")} for r in missing]
            population = [r for r in population if r["median"] not in (None, "") and r["p99"] not in (None, "")]
        figures.footprint(write, e.sha[:12], population, report["points"])
        figures.streams(write, population)
        figures.environments(write, population, a.smoke)
    else:
        effects = folder / "q5-effects.csv"
        rows = []
        from benchmarks.q5_effects import MECHANISMS

        scans = figures.rcsv(effects)
        if scans and "median_ratio" not in scans[0]:
            from benchmarks.core import compare
            from benchmarks.q5_effects import point_key
            paired = {(point_key(v), v["metric"]): v for v in compare(report["points"])}
            for row in scans:
                key = point_key(dict(row, params=json.loads(row["params"])))
                row.update({k: v for k, v in paired.get((key, row["metric"]), {}).items()
                            if k in ("median_ratio", "completed_pairs", "timeout_pairs", "full_attempts", "variant_attempts")})
        for mechanism, (workload, axis, _) in MECHANISMS.items():
            selected = [r for r in scans if r["variant"] == "no-" + mechanism and r["case"] == workload]
            if not selected:
                continue
            largest = max(json.loads(r["params"])[axis] for r in selected)
            for r in selected:
                if r["status"] != "MEASURED" or json.loads(r["params"])[axis] != largest:
                    continue
                full, disabled = (float(r[k]) if r[k] not in ("", None) else None for k in ("full_median", "variant_median"))
                rows.append(
                    [
                        mechanism,
                        workload,
                        f"{axis}={largest}",
                        r["metric"],
                        r["unit"],
                        full,
                        disabled,
                        float(r["median_ratio"]) if r.get("median_ratio") not in ("", None) else None,
                        *(r.get(k) for k in ("full_attempts", "variant_attempts", "completed_pairs", "timeout_pairs")),
                    ]
                )
        if not rows:
            raise ValueError("no paired ablation outcomes")
        name = "fig16-ablation-micro"
        sources.append(effects)
        write(name, e.schemas[name], rows)
    if incomplete:
        raise ValueError(f"{len(incomplete)} incomplete points; see manifest limitations and raw attempts")


def same_round(guest, linux):
    return (guest.get("file_interface", "file-interface-v1") == linux.get("file_interface", "file-interface-v1")
            and all(guest[k] == linux[k] for k in ("size", "title", "delay", "seed", "upstream", "order", "round")))


def terminal(e, a, raw):
    batches = {f.parents[1].name: f.parent for f in sorted(raw.glob("gateway-*/q1-tasks-final/run.json"))}
    guest = []
    quality = Counter()
    for directory in batches.values():
        run = read(directory / "run.json")
        if run["kernel_sha256"] != e.sha:
            raise ValueError("terminal ELF mismatch")
        labels = {
            (tuple(t.get("task_order", [])), t["trial"] + 1, t.get("model_delay", "none")): t.get("interference", "unknown")
            for t in run["trials"]
            if not t.get("warmup") and t.get("variant") == "full"
        }
        for r in terminal_sources.gateway(directory):
            guest.append(dict(r, d38=labels.get((tuple(r["order"]), r["round"], r["delay"]), "unknown")))
        quality.update(t.get("interference", "unknown") for t in run["trials"] if not t.get("warmup"))
    linux_root = a.linux_series or raw / "linux"
    linux = list(terminal_sources.linux(linux_root))
    live = [r for r in linux if r.get("eligible")]
    if not guest or not live:
        raise ValueError("missing graded Terminal-Bench cells")
    grouped = defaultdict(list)
    for r in live:
        grouped[(r["size"], r["title"], r["delay"])].append(r)
    pairs = []
    paired_linux = {}
    file_points = defaultdict(list)
    expected_interface = "file-interface-v2" if a.file_interface_v2 else "file-interface-v1"
    for g in guest:
        if not g["eligible"]:
            raise ValueError(f"ungraded wAgent cell {g['source']}")
        if g["file_interface"] != expected_interface:
            raise ValueError(f"gateway trial lacks {expected_interface} evidence: {g['trial_directory']}")
        if a.file_interface_v2:
            checked = compare_file_runs(Path(g["trial_directory"]), linux_root / g["delay"], round_number=g["round"])
            g["model_floor_ns"] = max(sum(task["logical_delay_ns"]) for task in checked["tasks"].values())
        matches = [r for r in grouped[(g["size"], g["title"], g["delay"])] if same_round(g, r)]
        if not a.smoke:
            expected = {
                (cli, scheduler, interpreter)
                for cli in ("codex", "claude")
                for scheduler in ("off", "on")
                for interpreter in ("default", "resident")
            }
            observed = {(r["cli"], r["scheduler"], r["interpreter"]) for r in matches}
            if observed != expected or len(matches) != len(expected):
                raise ValueError(f"incomplete Linux matrix for {g['source']} round {g['round']}")
        if not matches:
            raise ValueError(f"missing Linux pair for {g['source']} round {g['round']}")
        if a.file_interface_v2 and g["delay"] == "uniform":
            file_points[g["size"], g["title"]].append((g, matches))
        for r in matches:
            key = (r["source"], r["title"], r["size"], r["cli"], r["scheduler"], r["interpreter"])
            paired_linux[key] = r
        pairs.extend(
            [
                g["source"],
                r["source"],
                g["title"],
                g["size"],
                g["delay"],
                g["round"],
                r["cli"],
                r["scheduler"],
                r["interpreter"],
            ]
            for r in matches
        )
    if not a.smoke:
        rounds = defaultdict(list)
        for g in guest:
            rounds[g["delay"], g["size"], g["title"]].append(g["round"])
        if len(rounds) != 12 or any(sorted(group) != [1, 2, 3] for group in rounds.values()):
            raise ValueError("expected three rounds at both delays and all six task/size points")
    direct = list(terminal_sources.direct(raw / "direct"))
    if not direct or any(r["equal"] != r["size"] or r["checked"] != r["size"] for r in direct):
        raise ValueError("direct reference lacks byte-verified original products")
    for r in direct:
        r["d38"] = read(Path(r["source"])).get("host", {}).get("status", "unknown")
    rows = [
        dict(cli="", scheduler="", interpreter="") | row
        for row in guest + list(paired_linux.values()) + direct
    ]
    missing_windows = [
        {"source": r["source"], "size": r["size"], "task": r["title"], "round": r["round"],
         "missing": [field for field in ("cpu_ns", "rss_bytes") if r[field] is None]}
        for r in rows if r["cpu_ns"] is None or r["rss_bytes"] is None
    ]
    if missing_windows:
        e.limits["terminal-resource-windows"] = missing_windows
    sources = sorted({r["source"] for r in rows})
    cells = defaultdict(list)
    for r in rows:
        cfg = figures.CFGNAME[r["side"], r["cli"], r["scheduler"], r["interpreter"]]
        cells[cfg, "none" if r["delay"] == "shared" else r["delay"], int(r["size"])].append(r)
        r.setdefault("d38", "unknown")
    write = e.writer(
        sources,
        len(rows),
        quality,
        detail=lambda n, r: provenance.terminal_population(n, r, cells, batches, e.sha),
    )
    figures.terminal(write, cells, batches)
    if file_points:
        name = "terminal-model-wait"
        header = e.schemas[name]
        observed = [figures.file_wait_row(point) for _, point in sorted(file_points.items())]

        def file_origin(_, row):
            point = file_points[row["size"], row["task"]]
            paths = {r["source"] for _, matches in point for r in matches}
            for g, _ in point:
                paths.update((g["source"], Path(g["trial_directory"])/"file-interface-v2.json"))
            return provenance.population(paths, sum(1+len(matches) for _, matches in point),
                                         Counter(g["d38"] for g, _ in point), e.sha,
                                         {"delay": "uniform", "size": row["size"], "task": row["task"]})

        e.writer(sources, len(guest)+len(paired_linux), quality, detail=file_origin)(
            name, header, [[row[key] for key in header] for row in observed])
    grading = [
        [
            r["side"],
            r["delay"],
            r["size"],
            r["title"],
            r["round"],
            r["cli"],
            r["scheduler"],
            r["interpreter"],
            r["attempts"],
            r["first"],
            r["equal"],
            r["calls"],
            r["source"],
        ]
        for r in rows
    ]

    def graded_origin(name, data):
        return provenance.population(
            [data["source"]],
            1,
            row_quality[tuple(data[k] for k in fields[:8])],
            None if data["side"] == "linux" else e.sha,
        )

    fields = [
        "side",
        "delay",
        "size",
        "task",
        "round",
        "cli",
        "scheduler",
        "interpreter",
        "attempts",
        "first_pass",
        "byte_equal",
        "calls",
        "source",
    ]
    row_quality = {tuple(values[:8]): r["d38"] for values, r in zip(grading, rows)}
    e.writer(sources, len(rows), quality, detail=graded_origin)("terminal-grading", fields, grading)
    write(
        "terminal-pairs",
        ["guest", "linux", "task", "size", "delay", "round", "cli", "scheduler", "interpreter"],
        pairs,
    )


def other(e, a, category, raw):
    if category == "sessions":
        steps = raw / category / "steps.csv"
        records = sorted((raw / category).glob("*/finished.json"))
        if not records or any(read(f)["kernel_sha256"] != e.sha for f in records):
            raise ValueError("missing session receipt or wrong ELF")
        sessions_file = raw / category / "sessions.csv"
        quality = {r["trial"]: r["interference"] for r in figures.rcsv(sessions_file)}

        def session_origin(name, row):
            linux = row["source"] == "Linux T0156"
            path = a.linux_steps if linux else steps
            series = linux_rows if linux else guest_rows
            trials = {
                r["trial"]
                for r in series
                if r["warmup"] != "True" and r["step"] != "0" and r["group"] == row["group"]
            }
            return provenance.population(
                [path] if linux else [path, sessions_file],
                len(trials),
                Counter(quality.get(t, "unknown") for t in trials),
                None if linux else e.sha,
                {"group": row["group"], "trials": sorted(trials)},
            )

        linux_rows, guest_rows = figures.rcsv(a.linux_steps), figures.rcsv(steps)
        write = e.writer([steps, a.linux_steps, *records], len(records), "unknown", detail=session_origin)
        figures.sessions(write, e.sha[:12], guest_rows, linux_rows)
    elif category == "multicore":
        f = only((raw / category).glob("*/run.json"))
        report = read(f)
        if not any(v.get("sha256") == e.sha for v in report["kernels"].values()):
            raise ValueError("multicore ELF mismatch")
        rows = report["items"]["1"]
        if not rows["metrics"]:
            raise ValueError("missing multicore measurements")

        def core_origin(name, row):
            trials = [t for t in rows["details"]["trials"] if t["cpus"] == row["vcpus"]]
            return provenance.population(
                [f],
                len(trials),
                Counter(t["quality"] for t in trials),
                e.sha,
                {"cpus": row["vcpus"], "seeds": [t["seed"] for t in trials]},
            )

        figures.cores(e.writer([f], 1 if a.smoke else 3, "all D38 samples", detail=core_origin), rows)
    elif category == "m8":
        path = raw / category / "metrics.csv"
        report = read(raw / category / "summary.json")
        if report["elf_sha256"] != e.sha or not report["complete"]:
            raise ValueError("missing M8 summary or wrong ELF")
        rows = figures.rcsv(path)
        if set(report["cases"]) != set(report["requested"]) or any(
            c["status"] == "SKIP" for c in report["cases"].values()
        ):
            raise ValueError("incomplete M8 measurements; see trial receipts")
        if not rows or any(not r["all_p50"] for r in rows):
            raise ValueError("M8 observations missing")
        header = list(rows[0])

        def metric_origin(name, row):
            case = report["cases"][row["case"]]
            files = sorted((raw / category / row["case"]).glob("trial-*/trial.json"))
            return provenance.population(
                [path, *files],
                case["rounds"],
                case["host_classes"],
                e.sha,
                {"case": row["case"], "field": row["field"]},
            )

        e.writer(
            [path, raw / category / "summary.json"],
            1,
            "per-field disturbed_n, unknown_n",
            detail=metric_origin,
        )("m8-metrics", header, [[r[k] for k in header] for r in rows])
