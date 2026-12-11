"""Measure Q2 service windows, lock contention and wake latency on one fixed kernel."""
import argparse
from collections import defaultdict
import csv
import json
import math
from pathlib import Path
from statistics import median
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tests"))
sys.path.insert(0, str(ROOT / "tools"))
from qemu_guest import collect, command
from q2_window import run_window, write_tables
from benchmarks.coordination import BASE, coordination, pressure
from benchmarks.cpu_scaling import placement
from benchmarks.core import metadata
from benchmarks.guest import trace_batch
from benchmarks.host_state import LIMITS, assess, qemu_host, snapshot


def quantiles(values):
    ordered = sorted(values)
    return median(ordered), ordered[math.ceil(.99 * len(ordered)) - 1]


def guest_memory_mib(agents, events, fanout, cold):
    # Reserve the boot heap, identities/subscriptions and retained activity and
    # trace rows. The pressure workload also creates a 16 KiB image per owner.
    owner_kib = 12 + (16 if cold else 0)
    kib = 96 * 1024 + agents * owner_kib + events * min(agents, fanout) * 8
    return max(256, 64 * math.ceil(kib / (64 * 1024)))


def trial(opt, cpu, fanout, mode, seed):
    params = dict(BASE, agents=opt.agents, events=opt.events, rate=10**9,
                  fanout=fanout, capacity=1)
    case = "q2-fanout"
    continuous = mode.startswith("window")
    if continuous:
        params.update(continuous=1, window_profile=int(mode.endswith("-profile")),
                      pipeline=int("grouped" not in mode))
    if mode == "locks":
        params["lock_profile"] = 1
    if mode == "cold":
        case = "q2-pressure"
        params.update(working_bytes=16384, evict_percent=50)
    conf = dict(BENCH_CASE=case, BENCH_VARIANT="full", BENCH_SEED=seed,
                BENCH_PARAMS=json.dumps(params, separators=(",", ":")), BENCH_TRACE="disk")
    if mode in ("base", "base-locks"):
        conf["profile"] = "locks" if mode == "base-locks" else "cpu"
    elif mode.endswith("-profile") and opt.base_lock_profile:
        conf["profile"] = "locks"
    with tempfile.TemporaryDirectory() as temp:
        wd = Path(temp)
        disk, scratch, config = wd / "objects.img", wd / "trace.img", wd / "boot.conf"
        for path, size in ((disk, 128), (scratch, 64)):
            with path.open("wb") as stream:
                stream.truncate(size << 20)
        config.write_text("".join(f"{key}={value}\n" for key, value in conf.items()))
        extra = ["--placement-log", str(wd / "placement.json")]
        if opt.vcpu_map is not None:
            extra.extend(["--vcpu-map", opt.vcpu_map])
        cmd = command(opt.elf, "bench-q2", cpus=cpu, timeout=150, disk=disk, scratch=scratch,
                      config=config, memory=opt.memory_mib, affinity=opt.vcpu_affinity, extra=extra)
        before = snapshot(wd)
        monitor = None
        if continuous:
            lines, monitor = run_window(cmd, wd, opt.elf, cpu)
        else:
            lines = []
            try:
                collect(cmd, timeout=180, marker="bench-q2: ok", on_line=lines.append)
            except RuntimeError as error:
                raise RuntimeError("\n".join(lines[-16:])) from error
        after = snapshot(wd)
        scheduling = qemu_host([line.encode() for line in lines])
        quality = assess(before, after, scheduling, cpu, LIMITS)
        if "bench-q2: ok" not in lines:
            raise RuntimeError("\n".join(lines[-16:]))
        actual = placement(json.loads((wd / "placement.json").read_text()), cpu)
        end, = [json.loads(line[7:]) for line in lines if line.startswith("m5 end ")]
        records, _ = trace_batch(scratch, [], end, dict(case=case, params=params, seed=seed,
                                                       variant="full", switches={}), "disk")
        base = [line.split()[2:] for line in lines if line.startswith("base-profile wake ")]
    oracle = (pressure if mode == "cold" else coordination)(records, params, seed)
    errors = {k: oracle[k] for k in ("false_wakes", "missed_wakes", "duplicate_wakes", "excess_wakes")}
    if any(errors.values()):
        raise ValueError(errors)
    windows = [r for r in records if r["kind"] == "service-window"]
    if len(windows) != opt.events or not sum(r["wakes"] for r in windows):
        raise ValueError("incomplete service windows")
    host_run = [json.loads(line.removeprefix("qemu-host ")) for line in lines if line.startswith("qemu-host ")]
    return dict(host_run=host_run, window=monitor, placement=actual, mode=mode, cpu=cpu, fanout=fanout, seed=seed, errors=errors, params=params,
                records=records, base=base, before=before, after=after, quality=quality)


def host_times(trial):
    # schedstat wait is runnable vCPU time stolen by the host scheduler. Project
    # the VM-lifetime runnable fraction onto the guest window for diagnosis.
    # Halted/blocked time is outside both counters. Do not add steal twice.
    for report in trial.get("host_run", []):
        rows = report.get("vcpus", [])
        if len(rows) == trial["cpu"] and all(
                isinstance(r.get(k), int) and r[k] >= 0 for r in rows for k in ("run_ns", "wait_ns")):
            run = sum(r["run_ns"] for r in rows)
            wait = sum(r["wait_ns"] for r in rows)
            if run:
                return run, wait
    return None


def report(out, clean=False):
    groups, wake_latencies, locks, windows = (defaultdict(list) for _ in range(4))
    observed = defaultdict(lambda: [0, 0, 0])
    normalized = defaultdict(lambda: [0, 0, 0., 0, 0, 0])
    rates = []
    base = defaultdict(lambda: [0, 0])
    quality_rows = []
    coverage = defaultdict(lambda: defaultdict(int))
    wall = defaultdict(int)
    for path in sorted(out.glob("trial-*.json")):
        t = json.loads(path.read_text())
        key = t["mode"], t["cpu"], t["fanout"]
        quality = t.get("quality", {})
        status = quality.get("status", "unknown")
        attempt = t.get("attempt", 0)
        coverage[key][status] += 1
        if not clean:
            placement = next((r["placement"] for r in t.get("host_run", []) if "placement" in r), {})
            quality_rows.append((*key, t["seed"], attempt, status, *(quality.get("observed", {}).get(k) for k in LIMITS),
                                 ",".join(sorted(quality.get("exceeded", {}))), ",".join(quality.get("unavailable", [])),
                                 placement.get("requested"), placement.get("mode"), placement.get("fallback")))
        if clean and status != "clean":
            continue
        for name, *data in t["base"]:
            if name == "wall":
                wall[key] += int(data[0])
            else:
                base[key + (name,)][0] += int(data[0])
                base[key + (name,)][1] += int(data[1])
        starts = {r["group"]: r["time_ns"] for r in t["records"] if r["kind"] == "published"}
        last = defaultdict(int)
        events = wakes = elapsed = 0
        for r in t["records"]:
            if r["kind"] == "wake":
                elapsed_ns = r["time_ns"] - starts[r["group"]]
                wake_latencies[key].append(elapsed_ns)
                last[r["group"]] = max(last[r["group"]], elapsed_ns)
        for r in t["records"]:
            if r["kind"] == "service-window":
                groups[key].append(r)
                windows[key + (t["seed"], attempt, r["group"])] = r["wakes"], r["service_ns"], last[r["group"]]
                events += r["published"]
                wakes += r["wakes"]
                if r["group"] == max(starts):
                    elapsed = starts[max(starts)] + r["service_ns"] - starts[min(starts)]
            elif r["kind"] == "lock-profile":
                locks[key + (r["phase"], r["layer"])].append(r)
        if t.get("window"):
            cap, = (r for r in t["records"] if r["kind"] == "capacity-window")
            elapsed = cap["end_ns"] - cap["start_ns"]
        for i, value in enumerate((events, wakes, elapsed)):
            observed[key][i] += value
        timing = host_times(t)
        diagnostic = [None] * 5
        if timing:
            run, wait = timing
            effective = elapsed * run / (run + wait)
            diagnostic = [run, wait, 100 * wait / (run + wait), events * 1e9 / effective, wakes * 1e9 / effective]
            for i, value in enumerate((events, wakes, effective, run, wait, 1)):
                normalized[key][i] += value
        actual = t.get("placement", {})
        rates.append((*key, t["seed"], attempt, status, events, wakes, elapsed, events * 1e9 / elapsed,
                      wakes * 1e9 / elapsed, *diagnostic, *(json.dumps(actual.get(k)) for k in
                      ("assigned", "first_host_cpu", "last_host_cpu")), actual.get("fallback")))
    def table(name, headings, rows):
        dest = out / "clean" if clean else out
        dest.mkdir(exist_ok=True)
        with (dest / (name + ".csv")).open("w", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(headings.split())
            writer.writerows(rows)
    if not clean:
        table("quality", "mode cpus fanout seed attempt status " + " ".join(LIMITS) + " exceeded unavailable requested placement fallback",
              sorted(quality_rows))
        table("coverage", "mode cpus fanout all clean disturbed unknown",
              ((*k, sum(v.values()), v["clean"], v["disturbed"], v["unknown"]) for k, v in sorted(coverage.items())))
    table("base", "mode cpus fanout metric calls total_ns percent_of_wall",
          ((*k, n, ns, 100 * ns / wall[k[:3]]) for k, (n, ns) in sorted(base.items())))
    table("rates", "mode cpus fanout seed attempt status events wakes elapsed_ns wall_events_s wall_wakes_s "
          "host_run_ns host_wait_ns runnable_wait_pct adjusted_events_s adjusted_wakes_s assigned first_host_cpu last_host_cpu fallback",
          sorted(rates))
    results = []
    for key, rows in sorted(groups.items()):
        ns = sum(r["service_ns"] for r in rows)
        events, wakes, elapsed = observed[key]
        ev, wk, effective, run, wait, count = normalized[key]
        results.append((*key, len(rows), sum(r["published"] for r in rows) * 1e9 / ns,
                        sum(r["wakes"] for r in rows) * 1e9 / ns, *quantiles(wake_latencies[key]),
                        events * 1e9 / elapsed, wakes * 1e9 / elapsed, count, ev * 1e9 / effective if count else None,
                        wk * 1e9 / effective if count else None, 100 * wait / (run + wait) if count else None))
    table("service", "mode cpus fanout groups events_s wakes_s latency_p50_ns latency_p99_ns elapsed_events_s elapsed_wakes_s "
          "host_samples adjusted_events_s adjusted_wakes_s runnable_wait_pct", results)
    table("locks", "mode cpus fanout phase layer calls overlap handoffs wait_ns held_ns",
          ((*k, *(sum(r[m] for r in v) for m in ("calls", "overlap", "handoffs", "wait_ns", "held_ns")))
           for k, v in sorted(locks.items())))
    # Normalize both publication and drain counters to the wakes observed in the
    # same trials. Keep zero-call layers to distinguish measured zeros from absent trials.
    totals = defaultdict(lambda: [0, 0, 0, 0])
    for (mode, cpu, fanout, phase, layer), rows in locks.items():
        values = [sum(row[field] for row in rows) for field in ("calls", "handoffs", "wait_ns", "held_ns")]
        for label in (phase, "total"):
            amounts = totals[mode, cpu, fanout, label, layer]
            for i, value in enumerate(values):
                amounts[i] += value
    table("contention", "mode cpus fanout phase layer wakes calls_per_wake handoffs_per_wake wait_ns_per_wake held_ns_per_wake",
          ((*k, observed[k[:3]][1], *(n / observed[k[:3]][1] for n in amounts)) for k, amounts in sorted(totals.items())))
    slopes = defaultdict(list)
    for (mode, cpu, fanout, seed, attempt, g), (wakes, ns, last_ns) in windows.items():
        ref = windows.get((mode, cpu, 1, seed, attempt, g))
        if ref and wakes > ref[0]:
            slopes[mode, cpu, fanout, "drain"].append((ns - ref[1]) / (wakes - ref[0]))
            slopes[mode, cpu, fanout, "last_entry"].append((last_ns - ref[2]) / (wakes - ref[0]))
    table("increment", "mode cpus fanout endpoint paired_groups p50_ns p99_ns",
          ((*k, len(v), *quantiles(v)) for k, v in sorted(slopes.items())))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--elf", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--smp", nargs="+", type=int, default=[1, 2, 4, 8])
    p.add_argument("--fanout", nargs="+", type=int, default=[64])
    p.add_argument("--modes", nargs="+", choices=["speed", "locks", "base", "base-locks", "cold",
                   "window", "window-profile", "window-grouped", "window-grouped-profile"], default=["speed"])
    p.add_argument("--vcpu-affinity", choices=("auto", "off"), default="auto")
    p.add_argument("--vcpu-map", metavar="HOST_CPU,...", help="map each vCPU to the listed host CPU in order")
    p.add_argument("--agents", type=int, default=10000)
    p.add_argument("--memory-mib", type=int, help="override guest RAM calculated from owners and retained wakes")
    p.add_argument("--events", type=int, default=24)
    p.add_argument("--seed", type=int, default=17)
    p.add_argument("--trials", type=int, default=3)
    p.add_argument("--base-lock-profile", action="store_true",
                   help="also collect base lock caller counters in profiled windows")
    p.add_argument("--kernel-commit", help="source revision of the supplied ELF")
    opt = p.parse_args()
    if min(opt.agents, opt.events, *opt.fanout) < 1:
        p.error("--agents, --events and --fanout must be positive")
    if opt.memory_mib is not None and opt.memory_mib <= 0:
        p.error("--memory-mib must be positive")
    opt.elf = opt.elf.resolve(strict=True)
    opt.out.mkdir(parents=True, exist_ok=True)
    host = opt.out / "host.json"
    previous = json.loads(host.read_text()) if host.exists() else None
    if previous is None and any(opt.out.glob("trial-*.json")):
        p.error("existing trials require their host.json registration")
    if previous is not None and "memory_mib" not in previous:
        p.error("host.json lacks the registered guest memory")
    if opt.memory_mib is None:
        opt.memory_mib = (previous["memory_mib"] if previous is not None else
                          guest_memory_mib(opt.agents, opt.events, max(opt.fanout), "cold" in opt.modes))
    setup = dict(elf=str(opt.elf), vcpu_affinity=opt.vcpu_affinity, agents=opt.agents,
                 events=opt.events, memory_mib=opt.memory_mib)
    if opt.vcpu_map is not None:
        setup["vcpu_map"] = opt.vcpu_map
    if opt.kernel_commit:
        setup["kernel_commit"] = opt.kernel_commit
    if previous is not None:
        if previous.get("vcpu_map") != opt.vcpu_map or any(previous.get(k) != v for k, v in setup.items()):
            p.error("use a separate output directory for a different kernel, placement or workload")
    else:
        host.write_text(json.dumps(metadata() | setup | {"host_limits": LIMITS}, indent=2))
    if opt.trials < 1:
        return
    points = [(c, f, m) for c in opt.smp for f in opt.fanout for m in opt.modes]
    for i in range(opt.trials):
        seed = opt.seed + i
        for cpu, fanout, mode in (points if i % 2 == 0 else reversed(points)):
            path = opt.out / f"trial-{mode}-c{cpu}-f{fanout}-s{seed}.json"
            if path.exists():
                continue
            result = trial(opt, cpu, fanout, mode, seed)
            result["attempt"] = 0
            tmp = path.with_suffix(".tmp")
            tmp.write_text(json.dumps(result, separators=(",", ":")))
            tmp.replace(path)
            print(path.name, flush=True)
    report(opt.out)
    report(opt.out, clean=True)
    write_tables(opt.out)


if __name__ == "__main__":
    try:
        main()
    except TimeoutError as exc:
        print(exc, file=sys.stderr)
        raise SystemExit(124) from exc
