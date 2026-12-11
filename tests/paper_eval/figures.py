"""Paper figure transforms, using the units and aggregation of extract_eval_data.py."""

import json
import statistics as st
from collections import defaultdict

from benchmarks.artifacts import csv_rows as rcsv
from benchmarks.core import nearest_rank as pct
from benchmarks.coordination import recipients


def background_population(write, T155, T0131):
    pub = rcsv(T155 / "chapter/coordination-82oq05bj/publication.csv")[0]
    rows = [
        ["registered_agents", int(pub["registered_agents"])],
        ["ever_active_agents", int(pub["active_agents"])],
        ["time_weighted_mean_active_agents", float(pub["timed_mean_active_agents"])],
        ["registered_per_mean_active", float(pub["registered_per_timed_mean_active"])],
        ["watch_subscriptions", int(pub["watch_subscriptions"])],
        # derived: subscriptions / ever-active agents
        ["subscriptions_per_ever_active_agent", int(pub["watch_subscriptions"]) / int(pub["active_agents"])],
        ["events_24h", int(pub["events"])],
        ["events_per_s", float(pub["events_per_s"])],
    ]
    write("fig2-workload-a-trace", ["metric", "value"], rows)
    runs = rcsv(T0131)
    out = []
    for r in runs:
        out.append(
            [
                r["task"],
                int(r["attempt"]),
                r["evaluation_pass"],
                int(r["model_calls"]),
                int(r["shell_calls"]),
                int(r["file_calls"]),
                int(r["env_missing"]),
                int(r["code_missing"]),
                int(r["fragments"]),
                int(r["rebinds"]),
                float(r["seconds"]),
            ]
        )
    write(
        "fig2-workload-b-realmodel-runs",
        [
            "task",
            "attempt",
            "evaluation_pass_original_grading",
            "model_calls",
            "shell_calls",
            "file_calls",
            "env_missing_faults",
            "code_missing_faults",
            "stream_fragments",
            "rebinds",
            "seconds",
        ],
        out,
    )


# ------------------------------------------------------------------ Fig. 3: cost on Linux [2f]
def waiting_source(repo, history):
    measured = repo / "tests/results/measurements/t0165/linux/waiting.csv"
    return measured if measured.is_file() else history / "chapter/coordination-82oq05bj/waiting-cli.csv"


def waiting_rows(path):
    for row in rcsv(path):
        if row["status"] != "MEASURED" or row.get("batch", "formal") != "formal":
            continue
        yield row


def background_linux(write, T155, T0156, waiting=None):
    rows = []
    for r in waiting_rows(waiting or T155 / "chapter/coordination-82oq05bj/waiting-cli.csv"):
        if r["status"] != "MEASURED":
            continue
        rows.append(
            [
                r["cli"],
                int(r["size"]),
                int(r["pss_bytes"]) / 1e9 if r.get("pss_bytes") else None,
                int(r["rss_bytes"]) / 1e9,
                int(r["threads"]),
                int(r["pss_bytes"]) / int(r["size"]) / 1e6 if r.get("pss_bytes") else None,
                int(r["rss_bytes"]) / int(r["size"]) / 1e6,
                int(r["threads"]) / int(r["size"]),
            ]
        )
    write(
        "fig3-mismatch-a-memory",
        ["cli", "waiting_clis", "total_pss_gb", "total_rss_gb", "threads", "pss_mb_per_cli", "rss_mb_per_cli", "threads_per_cli"],
        rows,
    )
    # Per-step medians over the 4 sessions x 20 steps of each configuration (warm-up rows dropped).
    # other = round trip - (dispatch + restore + compute): tool frame transport and CLI handling.
    g = defaultdict(list)
    for r in rcsv(T0156):
        if r["warmup"] == "True":
            continue
        g[r["group"]].append(r)
    out = []
    for grp in (
        "codex lazy off/default",
        "claude lazy off/default",
        "codex lazy off/resident",
        "claude lazy off/resident",
        "codex lazy on/resident",
        "claude lazy on/resident",
        "codex warm off/default",
        "claude warm off/default",
    ):
        v = g[grp]
        med = {
            c: st.median(float(x[c]) for x in v) / 1e6
            for c in ("dispatch_ns", "restore_ns", "compute_ns", "round_trip_ns")
        }
        other = med["round_trip_ns"] - med["dispatch_ns"] - med["restore_ns"] - med["compute_ns"]
        out.append(
            [
                grp,
                len(v),
                len({x["trial"] for x in v}),
                med["dispatch_ns"],
                med["restore_ns"],
                med["compute_ns"],
                other,
                med["round_trip_ns"],
            ]
        )
    write(
        "fig3-mismatch-b-steps",
        [
            "group",
            "steps",
            "sessions",
            "start_ms_median",
            "reload_ms_median",
            "compute_ms_median",
            "other_ms",
            "round_trip_ms_median",
        ],
        out,
    )
    sched = [
        [
            r["mode"],
            int(r["rounds"]),
            float(r["p50_ns"]) / 1e6,
            float(r["p99_ns"]) / 1e6,
            int(r["useless_wakes"]),
        ]
        for r in rcsv(T155 / "chapter/coordination-82oq05bj/default-scheduler.csv")
    ]
    write("bg-linux-default-scheduler", ["load", "rounds", "p50_ms", "p99_ms", "useless_wakes"], sched)
    rec = rcsv(T155 / "chapter/recovery-45r32uay/recovery.csv")
    out = []
    for r in rec:
        out.append(
            [
                r["trial"],
                r["failure"],
                int(r["error_exit_ns"]) / 1e6,
                int(r["modify_ns"]) / 1e6,
                int(r["retry_ns"]) / 1e6,
                int(r["after_failure_ns"]) / 1e6,
                int(r["retained"]),
                int(r["recomputed"]),
            ]
        )
    write(
        "bg-linux-recovery",
        [
            "trial",
            "failure",
            "error_exit_ms",
            "modify_ms",
            "retry_ms",
            "after_failure_ms",
            "blocks_retained",
            "blocks_recomputed",
        ],
        out,
    )


CFGNAME = {
    ("full", "", "", ""): "wAgent",
    ("direct", "", "", ""): "wAgent direct",
    ("linux", "codex", "off", "default"): "Codex",
    ("linux", "claude", "off", "default"): "Claude Code",
    ("linux", "codex", "on", "resident"): "Linux+ Codex",
    ("linux", "claude", "on", "resident"): "Linux+ Claude Code",
    ("linux", "codex", "off", "resident"): "Codex resident only",
    ("linux", "claude", "off", "resident"): "Claude Code resident only",
    ("linux", "codex", "on", "default"): "Codex sched_ext only",
    ("linux", "claude", "on", "default"): "Claude Code sched_ext only",
}


def resource_median(values, divisor=1):
    samples = list(values)
    if any(value is None for value in samples):
        return None
    return st.median(samples) / divisor


def file_wait_row(point):
    """Q366 compares the medians of the same rounds under one Linux configuration."""
    first = point[0][0]
    floor = first["model_floor_ns"]
    linux = defaultdict(list)
    for guest, matches in point:
        if guest["model_floor_ns"] != floor or floor <= 0:
            raise ValueError("logical model wait changed within a uniform task")
        for row in matches:
            linux[row["cli"], row["scheduler"], row["interpreter"]].append(row)
    rounds = sorted(guest["round"] for guest, _ in point)
    if len(rounds) != len(set(rounds)) or any(sorted(r["round"] for r in rows) != rounds for rows in linux.values()):
        raise ValueError("Linux configurations have different paired rounds")
    medians = {
        config: st.median(r["wall_ns"] for r in rows)
        for config, rows in linux.items()
        if all(r["first"] == r["size"] for r in rows)
    }
    if not medians:
        raise ValueError("no Linux configuration passed the original checks in every paired round")
    config = min(medians, key=lambda key: (medians[key], key))
    native = medians[config]
    gateway = st.median(g["wall_ns"] for g, _ in point)
    if min(native, gateway) < floor:
        raise ValueError("workload window is shorter than its sequential model waits")
    return dict(size=first["size"], task=first["title"], rounds=len(rounds), configs=len(linux), eligible_configs=len(medians),
                cli=config[0], scheduler=config[1], interpreter=config[2], model_floor_ns=floor,
                linux_wall_ns=native, wagent_wall_ns=gateway, attainable_speedup=native/floor,
                measured_speedup=native/gateway,
                wagent_other_over_linux_other=(gateway-floor)/(native-floor) if native > floor else None,
                first_pass_complete=all(g["first"] == g["size"] for g, _ in point)
                                    and all(r["first"] == r["size"] for r in linux[config]))


def terminal(write, cells, batches):
    out, tasks = [], []
    for (cfg, delay, size), v in sorted(cells.items(), key=lambda kv: (kv[0][1], kv[0][2], kv[0][0])):
        if size == 1:
            # one value per task: median over that task's rounds; the cell value is the median over tasks
            bt = defaultdict(list)
            for r in v:
                bt[r["title"]].append(r)
            per = []
            for t, rr in sorted(bt.items()):
                w = st.median(float(x["wall_ns"]) / 1e9 for x in rr)
                cpu = resource_median((x["cpu_ns"] for x in rr), 1e9)
                rss = resource_median((x["rss_bytes"] for x in rr), 1e9)
                calls = st.median(int(x["calls"]) for x in rr)
                per.append((w, cpu, rss, calls))
                tasks.append(
                    [
                        cfg,
                        delay,
                        t,
                        len(rr),
                        w,
                        min(float(x["wall_ns"]) / 1e9 for x in rr),
                        max(float(x["wall_ns"]) / 1e9 for x in rr),
                        cpu,
                        rss,
                        calls,
                    ]
                )
            ws = [p[0] for p in per]
            out.append(
                [
                    cfg,
                    delay,
                    size,
                    len(v),
                    f"median over {len(per)} tasks",
                    st.median(ws),
                    min(ws),
                    max(ws),
                    resource_median(p[1] for p in per),
                    resource_median(p[2] for p in per),
                    sum(p[3] for p in per),
                    v[0]["status"],
                ]
            )
        else:
            ws = [float(x["wall_ns"]) / 1e9 for x in v]
            out.append(
                [
                    cfg,
                    delay,
                    size,
                    len(v),
                    "median over runs",
                    st.median(ws),
                    min(ws),
                    max(ws),
                    resource_median((x["cpu_ns"] for x in v), 1e9),
                    resource_median((x["rss_bytes"] for x in v), 1e9),
                    st.median(int(x["calls"]) for x in v),
                    v[0]["status"],
                ]
            )
    write(
        "fig10-e2e",
        [
            "config",
            "model_latency",
            "concurrent_tasks",
            "runs",
            "statistic",
            "wall_s",
            "wall_min_s",
            "wall_max_s",
            "host_cpu_s",
            "host_peak_rss_gb",
            "model_calls",
            "status",
        ],
        out,
    )
    write(
        "fig10-e2e-tasks",
        [
            "config",
            "model_latency",
            "task",
            "rounds",
            "wall_s_median",
            "wall_s_min",
            "wall_s_max",
            "host_cpu_s_median",
            "host_peak_rss_gb_median",
            "model_calls",
        ],
        tasks,
    )
    split = []
    for batch, directory in batches.items():
        s = {
            r["metric"]: r
            for r in rcsv(directory / "summary.csv")
            if r["variant"] == "full" and r["scope"] == "all"
        }
        g = lambda m: float(s[m]["median"]) / 1e9 if s.get(m) and s[m]["median"] else None  # noqa: E731
        split.append([batch, int(s["wall_ns"]["samples"]), g("wall_ns"), g("model_wait_ns"), g("system_ns")])
    write(
        "fig10-e2e-wagent-split",
        ["batch", "runs", "wall_s_median", "model_wait_s_median", "system_s_median"],
        split,
    )


def trace(write, observations, T155, waiting=None):
    out, cdf = [], []
    pooled = defaultdict(list)
    for label, b, base, t, elapsed in observations:
        d = t["directory"]
        wakes = sorted(elapsed)
        pooled[label] += wakes
        share = sys_p50 = None
        fin = base / "finished.jsonl"
        if fin.exists():
            # derived: share = sum(system_ns) / sum(finished - delivered) over all finished turn copies
            rows = [json.loads(x) for x in open(fin)]
            share = (
                100.0 * sum(r["system_ns"] for r in rows) / sum(r["finished"] - r["delivered"] for r in rows)
            )
            sys_p50 = st.median(r["system_ns"] for r in rows) / 1e6
        from q1.metrics import qemu_resources
        window = qemu_resources(base)
        wall = float(t["wall_ns"]) / 1e9
        cpu = window["cpu_ns"] / 1e9 if window["cpu_ns"] is not None else None
        over1s = sum(1 for w in wakes if w > 1e9)
        out.append(
            [
                label,
                b,
                d,
                int(t["completed"]),
                int(t["calls"]),
                wall,
                len(wakes),
                st.median(wakes) / 1e6,
                pct(wakes, 0.99) / 1e6,
                float(t["wake_p99_ns"]) / 1e6,
                100.0 * over1s / len(wakes),
                sys_p50,
                share,
                int(t["guest_peak_bytes"]) / 1e6,
                window["peak_rss_bytes"] / 1e6 if window["peak_rss_bytes"] is not None else None,
                cpu,
                cpu * 1e9 / window["host_window_ns"] if cpu is not None else None,
                int(t["completed"]) / wall,
                int(t["calls"]) / wall,
                int(t["invalid_wakes"]),
                int(t["connections"]),
                float(t["first_token_p50_ns"]) / 1e6,
                t["interference"],
            ]
        )
    write(
        "fig11-trace",
        [
            "scale",
            "batch",
            "run",
            "turns",
            "model_calls",
            "wall_s",
            "wakes",
            "wake_p50_ms",
            "wake_p99_ms",
            "wake_p99_ms_reported",
            "wakes_over_1s_pct",
            "turn_system_p50_ms",
            "system_share_of_turn_time_pct",
            "guest_peak_mb",
            "host_qemu_peak_rss_mb",
            "host_cpu_s",
            "host_cpu_cores",
            "turns_per_s",
            "model_calls_per_s",
            "invalid_wakes",
            "connections",
            "first_token_p50_ms",
            "d38_label",
        ],
        out,
    )
    # CDF of wake latency, thinned on a log grid (all wakes of all full runs of that scale pooled)
    for label in pooled:
        v = sorted(pooled[label])
        n = len(v)
        grid = [10 ** (e / 20) for e in range(60, 225)]  # 1 us .. 31.6 s, in ns
        j = 0
        for x in grid:
            while j < n and v[j] <= x:
                j += 1
            cdf.append([label, n, x / 1e6, j / n])
        cdf.append([label, n, v[-1] / 1e6, 1.0])
    write("fig11-trace-wake-cdf", ["scale", "wakes", "latency_ms", "cdf"], cdf)
    lin = []
    for r in waiting_rows(waiting or T155 / "chapter/coordination-82oq05bj/waiting-cli.csv"):
        if r["status"] == "MEASURED":
            lin.append([r["cli"], int(r["size"]), int(r["pss_bytes"]) / 1e6 if r.get("pss_bytes") else None,
                        int(r["rss_bytes"]) / 1e6, "measured"])
    write("fig11-trace-linux-cli-rss", ["cli", "clis", "pss_mb", "rss_mb", "kind"], lin)


def due_wakes(point):
    """Recover the per-recipient scheduled-time latency from the archived group order."""
    samples = []
    fanout = point["params"]["fanout"]
    for trial in [*point.get("retries", []), *point["trials"]]:
        metrics = trial.get("metrics", {})
        wakes = metrics.get("wake_latency_ns", [])
        lateness = metrics.get("publish_lateness_ns", [])
        group_sizes = [len(recipients(point["params"]["agents"], fanout, trial["seed"], g))
                       for g in range(len(lateness))]
        if (trial.get("status", "PASS") != "PASS" or not lateness or not wakes
                or len(wakes) != sum(group_sizes)
                or any(any(metrics.get(k, [])) for k in ("false_wakes", "missed_wakes", "excess_wakes"))):
            return []
        if "publish_to_wake_ns" in metrics:
            samples.extend(wakes)
        else:
            start = 0
            for size, delay in zip(group_sizes, lateness):
                samples.extend(w + delay for w in wakes[start:start+size])
                start += size
    return samples


def footprint(write, label, pub, points=()):
    out = []
    for r in pub:
        if r["variant"] != "full" or r["experiment"] not in ("q2-agents", "q2-subscriptions"):
            continue
        if r["metric"] not in ("ram_bytes_per_agent", "volume_bytes_per_agent", "swap_bytes_per_agent"):
            continue
        p = json.loads(r["params"])
        out.append(
            [
                label,
                r["experiment"],
                p["agents"],
                p["subscriptions"],
                r["metric"],
                int(r["trials"]),
                float(r["median"]),
            ]
        )
    write(
        "fig12-sleep-wake-a-footprint",
        ["kernel", "sweep", "agents", "subscriptions", "metric", "runs", "bytes_median"],
        out,
    )
    out = []
    keys = {
        "q2-agents": "agents",
        "q2-subscriptions": "subscriptions",
        "q2-rate": "rate",
        "q2-fanout": "fanout",
    }
    archived = {(p["experiment"], json.dumps(p["params"], sort_keys=True)): p for p in points
                if p["variant"] == "full" and p["experiment"] in keys
                and any("publish_to_wake_ns" not in t.get("metrics", {}) for t in p["trials"])}
    rates = {r["params"]: float(r["median"]) for r in pub if r["experiment"] == "q2-rate"
             and r["variant"] == "full" and r["metric"] == "actual_events_hz" and r["median"] not in (None, "")}
    for r in pub:
        if r["variant"] != "full" or r["experiment"] not in keys or r["metric"] != "wake_latency_ns":
            continue
        p = json.loads(r["params"])
        median, tail = float(r["median"]), float(r["p99"])
        old = archived.get((r["experiment"], json.dumps(p, sort_keys=True)))
        if old is not None:
            recovered = due_wakes(old)
            if not recovered:
                median = tail = None
            else:
                median, tail = st.median(recovered), pct(sorted(recovered), .99)
        actual = rates.get(r["params"]) if r["experiment"] == "q2-rate" else None
        target = p["rate"] * p["burst"] if r["experiment"] == "q2-rate" else None
        out.append(
            [
                label,
                r["experiment"],
                keys[r["experiment"]],
                p[keys[r["experiment"]]],
                int(r["trials"]),
                int(r["samples"]),
                median / 1e3 if median is not None else None,
                tail / 1e3 if tail is not None else None, target, actual, actual < target if actual is not None else None,
            ]
        )
    for r in pub:
        if r["variant"] == "full" and r["experiment"] == "q2-wait" and r["metric"] == "chain_latency_ns":
            p = json.loads(r["params"])
            out.append(
                [
                    label,
                    "q2-wait",
                    "agents",
                    p["agents"],
                    int(r["trials"]),
                    int(r["samples"]),
                    float(r["median"]) / 1e3,
                    float(r["p99"]) / 1e3, None, None, None,
                ]
            )
    write(
        "fig12-sleep-wake-b-wake",
        ["kernel", "sweep", "parameter", "value", "runs", "samples", "p50_us", "p99_us", "offered_events_hz", "actual_events_hz", "below_offered_rate"],
        out,
    )
    falsew = [
        r
        for r in pub
        if r["experiment"].startswith("q2")
        and r["variant"] == "full"
        and r["metric"] in ("false_wakes", "missed_wakes")
    ]
    write(
        "fig12-sleep-wake-c-wake-errors",
        ["experiment", "metric", "max_over_points"],
        [
            [m, k, max(float(r["p99"]) for r in falsew if r["metric"] == k)]
            for m in ("q2 all points",)
            for k in ("false_wakes", "missed_wakes")
        ],
    )


def cores(write, m6):
    out = [
        [int(k[1:].split(".")[0]), v["n"], v["median"], v["stdev"]]
        for k, v in m6["metrics"].items()
        if ".all.wall_wakes_s" in k
    ]
    write("fig12-m6-cores", ["vcpus", "runs", "wakes_per_s_median", "wakes_per_s_sd"], sorted(out))


# ------------------------------------------------------------------ Fig. 12 (fig13): program streams [2e]
def streams(write, pub):
    mode = {
        "q3-stream": "native stream",
        "q3-linux-python": "Linux resident Python",
        "q3-linux-shell": "Linux shell per step",
    }
    body_timed = {r["params"] for r in pub if r["experiment"] == "q3-linux-python" and r["metric"] == "step_compile_ns"}
    out = []
    for r in pub:
        if r["experiment"] not in mode or r["variant"] not in ("full", "linux-python", "linux-shell"):
            continue
        if r["metric"] not in (
            "step_exec_ns",
            "step_compile_ns",
            "step_round_trip_ns",
            "edit_effect_ns",
            "code_wait_ns",
            "fragment_translation_ns",
            "workload_ns",
            "generation_overlap_ns",
            "generation_ns",
        ):
            continue
        p = json.loads(r["params"])
        out.append(
            [
                mode[r["experiment"]],
                p["steps"],
                "step_round_trip_ns" if r["experiment"] == "q3-linux-python" and r["metric"] == "step_exec_ns"
                and r["params"] not in body_timed else r["metric"],
                int(r["trials"]),
                int(r["samples"]),
                float(r["median"]) / 1e3,
                float(r["p99"]) / 1e3,
            ]
        )
    write("fig13-stream", ["mode", "steps", "metric", "runs", "samples", "p50_us", "p99_us"], out)


def sessions(write, label, guest_rows, linux_rows):
    # Matched 20-step sessions: wAgent release kernel (sessions-20) and Linux CLIs (T0156); step 0 excluded
    out = []
    g = defaultdict(list)
    for r in guest_rows:
        if r["warmup"] != "True" and r["step"] != "0":
            g[(label, r["group"])].append(float(r["round_trip_ns"]) / 1e6)
    for r in linux_rows:
        if r["warmup"] != "True" and r["step"] != "0" and " lazy off/" in r["group"]:
            g[("Linux T0156", r["group"])].append(float(r["round_trip_ns"]) / 1e6)
    for (src, grp), v in sorted(g.items()):
        out.append([src, grp, len(v), st.median(v), pct(sorted(v), 0.99)])
    write(
        "fig13-stream-sessions",
        ["source", "group", "steps", "round_trip_ms_median", "round_trip_ms_p99"],
        out,
    )


# ------------------------------------------------------------------ Fig. 13 (fig15): environments [2e, 2f]
def environments(write, pub, smoke):
    out = []
    for r in pub:
        if (
            r["experiment"] == "q4-operations"
            and r["variant"] == "full"
            and (smoke or json.loads(r["params"]).get("iterations") == 128)
            and r["metric"] in ("create_ns", "rebind_ns", "cross_call_ns", "env_miss_ns")
        ):
            out.append(
                [
                    "wAgent",
                    r["metric"],
                    "",
                    int(r["trials"]),
                    int(r["samples"]),
                    float(r["median"]),
                    float(r["p99"]),
                ]
            )
        if r["experiment"] == "q4-mechanisms" and r["metric"] in (
            "fragment_ns",
            "rebind_ns",
            "cross_call_ns",
        ):
            out.append(
                [
                    "wAgent",
                    "pure_" + r["metric"],
                    "",
                    int(r["trials"]),
                    int(r["samples"]),
                    float(r["median"]),
                    float(r["p99"]),
                ]
            )
        if r["experiment"] in ("q4-missing", "q4-linux-retry") and r["metric"] in (
            "missing_to_finish_ns",
            "retained_blocks",
            "recomputed_blocks",
            "linux_host_interpreter_startup_ns",
            "linux_host_recompute_ns",
            "linux_host_finish_ns",
        ):
            p = json.loads(r["params"])
            kind = p.get("missing") or p.get("kind") or p.get("failure") or json.dumps(p)
            side = "wAgent" if r["experiment"] == "q4-missing" else "Linux host retry"
            out.append(
                [
                    side,
                    r["metric"],
                    kind,
                    int(r["trials"]),
                    int(r["samples"]),
                    float(r["median"]),
                    float(r["p99"]),
                ]
            )
    write("fig15-env", ["system", "metric", "missing_kind", "runs", "samples", "median", "p99"], out)
