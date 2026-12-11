"""Record the population behind each exported row. CSV data rows are numbered from one."""

from collections import Counter


def population(paths, trials, d38, kernel, selector=None):
    return dict(
        sources=sorted(set(map(str, paths))),
        trials=trials,
        d38=d38,
        kernel_sha256=kernel,
        selector=selector or {},
    )


def terminal_population(name, row, cells, batches, sha):
    if name == "fig10-e2e-wagent-split":
        folder = batches[row["batch"]]
        source = str(folder / "run.json")
        trials = [r for group in cells.values() for r in group if r["source"] == source]
        return population(
            [folder / "summary.csv", folder / "run.json"],
            row["runs"],
            Counter(r["d38"] for r in trials),
            sha,
            {"variant": "full", "scope": "all"},
        )
    if name == "terminal-pairs":
        guest = next(
            r
            for group in cells.values()
            for r in group
            if r["source"] == row["guest"] and r["round"] == row["round"] and r["title"] == row["task"]
        )
        return population(
            [row["guest"], row["linux"]], 1, {"guest": guest["d38"], "linux": "unknown"}, sha, row
        )
    rows = cells[row["config"], row["model_latency"], int(row.get("concurrent_tasks", 1))]
    if "task" in row:
        rows = [r for r in rows if r["title"] == row["task"]]
    linux = rows[0]["side"] == "linux"
    return population(
        [r["source"] for r in rows],
        len(rows),
        Counter(r["d38"] for r in rows),
        None if linux else sha,
        {"config": row["config"], "rounds": [[r["title"], r["round"]] for r in rows]},
    )


def micro_population(name, row, points, sources, sha):
    experiment = row.get("sweep")
    if "mode" in row:
        experiment = {
            "native stream": "q3-stream",
            "Linux resident Python": "q3-linux-python",
            "Linux shell per step": "q3-linux-shell",
        }[row["mode"]]
    if name == "fig15-env":
        experiment = (
            "q4-mechanisms"
            if row["metric"].startswith("pure_")
            else "q4-linux-retry"
            if row["system"] in ("Linux retry", "Linux host retry")
            else "q4-missing"
            if row["missing_kind"]
            else "q4-operations"
        )
    selected = []
    for p in points:
        if experiment and p["experiment"] != experiment:
            continue
        if name == "fig12-sleep-wake-c-wake-errors" and not p["experiment"].startswith("q2"):
            continue
        params = p["params"]
        if "mechanism" in row:
            axis, value = row["point"].split("=", 1)
            if (
                p["case"] != row["workload"]
                or p["variant"] not in ("full", "no-" + row["mechanism"])
                or str(params.get(axis)) != value
            ):
                continue
        if (
            experiment == "q4-operations"
            and p["params"].get("iterations") != 128
            and any(x["experiment"] == experiment and x["params"].get("iterations") == 128 for x in points)
        ):
            continue
        if any(k in row and row[k] != params.get(k) for k in ("agents", "subscriptions", "steps")):
            continue
        if "parameter" in row and params.get(row["parameter"]) != row["value"]:
            continue
        if row.get("missing_kind") and row["missing_kind"] not in params.values():
            continue
        selected.append(p)
    trials = [t for p in selected for t in p["trials"]]
    selectors = [dict(experiment=p["experiment"], params=p["params"], variant=p["variant"]) for p in selected]
    return population(
        sources,
        len(trials),
        Counter(t.get("quality", {}).get("status", "unknown") for t in trials),
        None if experiment and "-linux-" in experiment else sha,
        selectors,
    )
