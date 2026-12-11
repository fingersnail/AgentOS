"""Run the five M6 acceptance items and keep independent, reproducible receipts."""
import argparse
from collections import Counter
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import shlex
import statistics
import subprocess
import sys
import tempfile

from benchmarks.censoring import paired_ratio
from benchmarks.core import nearest_rank
from benchmarks.artifacts import read_json as read, save_json as save
from benchmarks.host_state import LIMITS, assess, qemu_host, snapshot
from q1.tasks import instances, select

ROOT = Path(__file__).resolve().parents[1]
PY = sys.executable
CPUS = (1, 2, 4, 8)
ORACLE = ("false_wakes", "missed_wakes", "duplicate_wakes", "excess_wakes")
MECHANISMS = ("segments", "code_missing", "environment_missing", "rebinds", "shell_calls", "file_calls")
PROBES = ("statistics", "debug", "decimal", "batch", "external")


def distribution(values):
    ordered = sorted(values)
    return dict(n=len(ordered), median=statistics.median(ordered) if ordered else None,
                p99=nearest_rank(ordered, .99) if ordered else None,
                stdev=statistics.stdev(ordered) if len(ordered) > 1 else None)


def command(directory, argv, vcpus=1):
    directory.mkdir(parents=True, exist_ok=True)
    argv = list(map(str, argv))
    start = snapshot(directory)
    with (directory/"command.log").open("w") as log:
        try:
            rc = subprocess.run(argv, cwd=ROOT, stdin=subprocess.DEVNULL,
                                stdout=log, stderr=subprocess.STDOUT).returncode
        except OSError as error:
            print(error, file=log)
            rc = 127
    end = snapshot(directory)
    receipt = dict(command=shlex.join(argv), returncode=rc, started_ns=start["monotonic_ns"],
                   ended_ns=end["monotonic_ns"], seconds=(end["monotonic_ns"]-start["monotonic_ns"])/1e9,
                   before=start, after=end, quality=assess(start, end, None, vcpus, LIMITS))
    save(directory/"command.json", receipt)
    return receipt


class Item:
    def __init__(self, directory):
        self.path = directory
        directory.mkdir()
        self.samples, self.metrics, self.failures, self.pending = [], {}, [], []
        self.details = {}

    def sample(self, name, receipt, quality=None):
        quality = quality or receipt["quality"]
        self.samples.append(dict(name=name, seconds=receipt["seconds"], quality=quality["status"],
                                 exceeded=quality["exceeded"], unavailable=quality["unavailable"]))

    def issue(self, reason, pending=False):
        (self.pending if pending else self.failures).append(reason)

    def result(self, skip=None):
        counts = Counter(r["quality"] for r in self.samples)
        return dict(status="SKIP" if skip else "FAIL" if self.failures else "PENDING" if self.pending else "PASS",
                    reason=skip or " | ".join(self.failures+self.pending) or "all requested checks passed",
                    failures=self.failures, pending=self.pending, samples=self.samples,
                    interference={k: counts[k] for k in ("clean", "disturbed", "unknown")} |
                    dict(disturbed_fraction=counts["disturbed"]/len(self.samples) if self.samples else None),
                    metrics=self.metrics, details=self.details)


def window_reading(folder, cpu, seed, returncode, smoke):
    steal_error = "window steal exceeds available CPU time"
    if returncode:
        log = folder / "command.log"
        if not (smoke and returncode == 1 and log.read_text().splitlines()[-1:] == [f"ValueError: {steal_error}"]):
            raise ValueError(f"scale driver exited {returncode} ({folder.name}/command.log)")

    raw = read(folder/f"trial-window-c{cpu}-f64-s{seed}.json")
    table = "rates.csv" if returncode else "window.csv"
    with (folder / table).open() as stream:
        row, = csv.DictReader(stream)
    if returncode:
        # The scale driver writes all-sample wall rates before exporting the
        # optional steal adjustment. Verify the primary row against the trace.
        cap, = (r for r in raw["records"] if r["kind"] == "capacity-window")
        elapsed = cap["end_ns"] - cap["start_ns"]
        wakes = sum(r["kind"] == "wake" for r in raw["records"])
        lanes = raw["window"]["cpus"]
        stolen = sum(c["steal_ns"] for c in lanes)
        if (elapsed <= 0 or wakes != cap["wakes"] or wakes != int(row["wakes"])
                or len(lanes) != cap["cpus"] or cap["cpus"] != cpu or stolen < cpu * elapsed
                or row["mode"] != "window" or int(row["elapsed_ns"]) != elapsed
                or (raw["cpu"], raw["seed"], raw["params"]["events"]) != (cpu, seed, int(row["events"]))
                or not math.isclose(float(row["wall_wakes_s"]), wakes * 1e9 / elapsed)):
            raise ValueError("wall rate or steal interval disagrees with the capacity trace")
        row.update(groups=row["events"], steal_core_ns=stolen, adjusted_wakes_s=None,
                   adjusted_unavailable=steal_error)
    return raw, row


def multicore(item, args, elf):
    rates = {}
    attempts = item.details["trials"] = []
    for trial in range(args.trials):
        seed = args.seed + trial
        for cpu in (CPUS if trial % 2 == 0 else reversed(CPUS)):
            name = f"c{cpu}-s{seed}"
            folder = item.path/name
            measured = command(folder, [PY, "tests/guest-probes/runtime-scenarios/host/bench_scale.py", "--elf", elf, "--out", folder,
                "--modes", "window", "--agents", args.agents, "--fanout", 64, "--events", args.events, "--smp", cpu,
                "--seed", seed, "--trials", 1], cpu)
            try:
                raw, row = window_reading(folder, cpu, seed, measured["returncode"], getattr(args, "smoke", False))
            except (OSError, ValueError, KeyError) as error:
                log = (folder / "command.log").read_text(errors="replace")[-4096:].lower()
                timeout = measured["returncode"] == 124 or any(x in log for x in ("timeoutexpired", "timed out", "exceeded timeout"))
                attempts.append(dict(cpus=cpu, seed=seed, status="TIMEOUT" if timeout else "FAIL", reason=str(error)))
                if timeout:
                    for metric in ("wall_wakes_s", "adjusted_wakes_s"):
                        rates.setdefault((cpu, metric), []).append(0)
                item.sample(name, measured)
                item.issue(f"{name}: {error}")
                continue
            errors = {k: raw["errors"][k] for k in ORACLE}
            wall = float(row["wall_wakes_s"])
            adjusted = float(row["adjusted_wakes_s"]) if row.get("adjusted_wakes_s") else None
            if adjusted is not None and not (math.isfinite(adjusted) and adjusted > 0):
                adjusted = None
            if ((raw["params"]["agents"], raw["fanout"], int(row["groups"]), int(row["cpus"]), int(row["seed"]))
                    != (args.agents, 64, args.events, cpu, seed) or any(errors.values()) or int(row["wakes"]) <= 0
                    or not (math.isfinite(wall) and wall > 0)):
                item.issue(f"{name}: invalid workload, delivery counters or rates")
                item.sample(name, measured, raw["quality"])
                attempts.append(dict(cpus=cpu, seed=seed, status="INVALID"))
                continue
            quality = raw["quality"]
            item.sample(name, measured, quality)
            attempts.append(dict(cpus=cpu, seed=seed, status="MEASURED", wakes=int(row["wakes"]), errors=errors,
                                 steal_core_ns=int(row["steal_core_ns"]) if row.get("steal_core_ns") not in (None, "") else None,
                                 quality=quality["status"], adjusted_unavailable=row.get("adjusted_unavailable"),
                                 wall_wakes_s=wall, adjusted_wakes_s=adjusted))
            for metric, value in (("wall_wakes_s", wall), ("adjusted_wakes_s", adjusted)):
                if value is not None:
                    rates.setdefault((cpu, metric), []).append(value)
    for metric in ("wall_wakes_s", "adjusted_wakes_s"):
        for cpu in CPUS:
            item.metrics[f"c{cpu}.all.{metric}"] = distribution(rates.get((cpu, metric), []))
            item.metrics[f"c{cpu}.all.{metric}"].update(attempts=sum(t["cpus"] == cpu for t in attempts),
                timeouts=sum(t["cpus"] == cpu and t["status"] == "TIMEOUT" for t in attempts))
        paired = {}
        for t in attempts:
            if t["status"] == "TIMEOUT":
                value = 0
            elif t["status"] == "MEASURED" and t.get(metric) is not None:
                value = t[metric]
            else:
                continue
            paired.setdefault(t["seed"], {})[t["cpus"]] = value
        matches = [v for v in paired.values() if 1 in v and 8 in v]
        item.details[f"all.{metric}.paired_8_over_1"] = dict(
            attempted_seeds=len({t["seed"] for t in attempts}), pairs=len(matches),
            completed_pairs=sum(bool(v[1] and v[8]) for v in matches),
            timeout_pairs=sum(not (v[1] and v[8]) for v in matches),
            **paired_ratio([(v[8], v[1]) for v in matches], throughput=True))
        one, eight = (item.metrics[f"c{n}.all.{metric}"]["median"] for n in (1, 8))
        ratio = eight / one if one and eight is not None else None
        item.details[f"all.{metric}.8_over_1"] = ratio
        if metric == "wall_wakes_s":
            if ratio is None:
                item.issue("1/8-core wall medians unavailable", pending=True)
            elif getattr(args, "smoke", False):
                item.details["throughput_threshold"] = "规模不适用"
            elif ratio < 3:
                item.issue(f"all-sample 8/1 wall throughput {ratio:.3f} < 3")


def task_quality(item, args, elf):
    catalog, _ = instances(args.seed)
    tasks = select(catalog, ["smoke"])
    if len({t.family for t in tasks}) != 5:
        raise ValueError("expected one task in each of five families")
    pilots = {}
    rows = item.details["trials"] = []
    for repeat in range(3):
        for task in tasks:
            if repeat and not pilots.get(task.name):
                continue
            label = f"{task.name}-{repeat+1}"
            folder = item.path/label
            receipt = command(folder, [PY, "tests/q1_tasks.py", "--side", "guest", "--forward-config", args.config,
                "--kernel", elf, "--out", folder, "--seed", args.seed, "--repeat", 1, task.name])
            outputs = list(folder.glob("q1-tasks-*/quality.json"))
            if len(outputs) != 1:
                item.sample(label, receipt)
                item.issue(f"{label}: missing task result ({label}/command.log)")
                continue
            row, = read(outputs[0])["trials"]
            host = outputs[0].parent/f"{task.name}-0"/"process"/"qemu-host.json"
            host_stats = read(host) if host.exists() else None
            quality = assess(receipt["before"], receipt["after"], host_stats, 1, LIMITS)
            item.sample(label, receipt, quality)
            passed = receipt["returncode"] == 0 and row["task"] == task.name and row["status"] == "PASS"
            if repeat == 0:
                pilots[task.name] = passed
            counters = {k: (row.get("mechanisms") or {}).get(k) for k in MECHANISMS}
            rows.append(dict(task=task.name, family=task.family, trial=repeat+1, passed=passed, mechanisms=counters))
            if not passed:
                item.issue(f"{label}: task oracle did not pass ({outputs[0].relative_to(item.path)})")
            elif any(type(v) is not int or v < 0 for v in counters.values()):
                item.issue(f"{label}: missing task-mechanisms counters", pending=True)
    for task in tasks:
        item.metrics[task.name+".seconds"] = distribution([s["seconds"] for s in item.samples
                                                         if s["name"].rsplit("-", 1)[0] == task.name])
    demo = command(item.path/"scripted", ["node", "tests/run-scenarios.mjs", "--kernel", elf, "m4-demo"])
    item.sample("m4-demo", demo)
    if demo["returncode"]:
        item.issue("scripted gateway scenario failed (scripted/command.log)")


def streams(item, args, elf):
    trials = item.details["trials"] = []
    for task in PROBES:
        folder = item.path/task
        receipt = command(folder, [PY, "tests/guest-probes/workloads/probe.py", "--config", args.config,
            "--kernel", elf, "--out", folder, "--task", task, "--trials", 1, "--repairs", 2])
        item.sample(task, receipt)
        rows = read(folder/"records.json") if (folder/"records.json").exists() else []
        if len(rows) != 1 or rows[0].get("task") != task or "ungraded" in rows[0] or "rounds" not in rows[0]:
            item.issue(f"{task}: ungraded probe ({task}/command.log)", pending=True)
            continue
        row = rows[0]
        trials.append({key: row.get(key) for key in ("task", "trial", "rounds", "tests", "errors")})
        if receipt["returncode"] or type(row["rounds"]) is not int or not row.get("tests"):
            item.issue(f"{task}: guest program did not pass its checks within two repairs")
    item.details["first_pass_fraction"] = sum(r["rounds"] == 0 for r in trials)/len(trials) if trials else None
    item.details["graded"] = len(trials)
    item.metrics["repairs_until_pass"] = distribution([r["rounds"] for r in trials if type(r["rounds"]) is int])
    item.metrics["probe.seconds"] = distribution([r["seconds"] for r in item.samples])


def scale(item, args, elf):
    folder = item.path/"model"
    burst = command(folder, ["node", "tests/m6-model-load.mjs", elf, folder/"result.json"])
    item.metrics["model.seconds"] = distribution([burst["seconds"]])
    if burst["returncode"]:
        item.sample("model", burst)
        item.issue(f"10k model burst exited {burst['returncode']} (model/command.log)")
    else:
        result = read(folder/"result.json")
        item.sample("model", burst, assess(burst["before"], burst["after"], result.get("host"), 1, LIMITS))
        item.details["model"] = {k: result[k] for k in ("n", "admitted", "completed", "rejected", "provider_ids",
            "connections", "provider_peak_connections", "limit", "elapsed_ns", "latency_p50_ns", "latency_p99_ns")}
    folder = item.path/"context"
    folder.mkdir(exist_ok=True)
    ctx = command(folder, [PY, "tests/guest-probes/runtime-scenarios/host/bench_context.py", "--elf", elf,
        "--agents", 10000, "--share", 1, "--max-rounds", 20, "--out", folder], 4)
    log = folder/"n10000-share1.log"
    host = None
    if log.is_file():
        with log.open("rb") as stream:
            host = qemu_host(stream)
    item.sample("context", ctx, assess(ctx["before"], ctx["after"], host, 4, LIMITS))
    item.metrics["context.seconds"] = distribution([ctx["seconds"]])
    if ctx["returncode"]:
        item.issue(f"context driver exited {ctx['returncode']} (context/command.log)")
        return
    result = read(folder/"n10000-share1.json")
    setup, *rows = result["results"]
    final, = (r for r in rows if r.get("depth") == 20 and "sleeping" in r)
    restored = [r for r in rows if r.get("depth") == 20 and "owner" in r and type(r.get("in_ns")) is int]
    owners = {r["owner"] for r in restored}
    item.details["context"] = dict(sleeping=final["sleeping"], restored=len(owners), rounds=20,
                                   prefix_bytes=setup["prefix_bytes"], prefix_blocks=result["prefix_blocks"])
    item.metrics["context.restore_ns"] = distribution([r["in_ns"] for r in restored])
    if (setup["agents"], setup["share"], setup["prefix_bytes"], setup["round_bytes"],
            final["sleeping"], result["prefix_blocks"]) != (10000, True, 32000, 2000, 10000, 1):
        item.issue("context workload, sleeping count or prefix copy count differs")
    if len(restored) != len(owners) or len(owners) != final["samples"] or not owners <= set(range(10000)):
        item.issue("invalid or duplicate context readback receipts")
    elif len(owners) < 10000:
        item.issue(f"20-round readback covers {len(owners)}/10000 distinct owners", pending=True)


def bind_toolchain():
    raw = subprocess.check_output(["bash", "-c", "source scripts/env.sh && env -0"], cwd=ROOT)
    env = dict(field.split(b"=", 1) for field in raw.split(b"\0") if b"=" in field)
    for key in ("PATH", "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"):
        if key.encode() in env:
            os.environ[key] = os.fsdecode(env[key.encode()])


def kernel(profile, supplied, dest, manifest):
    if profile in manifest["kernels"]:
        entry = manifest["kernels"][profile]
        if "error" in entry:
            raise ValueError(entry["error"])
        return Path(entry["path"])
    entry = manifest["kernels"][profile] = {}
    if supplied:
        path = supplied.resolve()
        entry["source"] = "supplied ELF"
    else:
        build = [sys.executable, "-B", "tests/guest-probes/build.py"]
        if profile == "debug":
            build.append("--debug")
        build_dir = dest/("build-"+profile)
        result = command(build_dir, build, 0)
        if result["returncode"]:
            entry["error"] = f"kernel build failed (build-{profile}/command.log)"
            raise ValueError(entry["error"])
        path = Path((build_dir/"command.log").read_text().splitlines()[-1])
        entry["source"] = manifest["commit"]
    if not path.is_file():
        entry["error"] = f"missing {profile} ELF: {path}"
        raise ValueError(entry["error"])
    # Keep the tested binary stable even if another campaign rebuilds this checkout.
    import shutil
    pinned = dest/("agent-kernel-"+profile)
    shutil.copyfile(path, pinned)
    entry.update(path=str(pinned), original=str(path), sha256=hashlib.sha256(pinned.read_bytes()).hexdigest())
    return pinned


def selected(text):
    try:
        values = sorted(set(map(int, text.split(","))))
    except ValueError:
        values = []
    if not values or not set(values) <= set(range(1, 6)):
        raise argparse.ArgumentTypeError("choose comma-separated items 1 to 5")
    return values


def main(argv):
    parser = argparse.ArgumentParser(prog="python3 tests/bench.py m6", description=__doc__)
    parser.add_argument("--item", type=selected, default=[1, 2, 3, 4, 5])
    parser.add_argument("--out", type=Path, default=ROOT/"tests/results", help="parent of a fresh m6-* directory")
    parser.add_argument("--config", type=Path, help="guest configuration generated by the D34 host forwarder")
    parser.add_argument("--kernel", type=Path, help="prebuilt workload ELF (default: build release)")
    parser.add_argument("--scenario-kernel", type=Path, help="prebuilt suite ELF (default: build debug)")
    parser.add_argument("--trials", type=int, default=3, help="Q2 seeds per CPU count")
    parser.add_argument("--smoke", action="store_true", help="item 1: record the reduced-size throughput ratio")
    parser.add_argument("--agents", type=int, default=10000, help="Q2 identity count (formal 10000)")
    parser.add_argument("--events", type=int, default=1024, help="continuous Q2 groups per trial (128 for a quick run)")
    parser.add_argument("--seed", type=int, default=17, help="first Q2 seed and Q1 task data seed")
    parser.add_argument("--suite-seeds", default="17,23,91")
    parser.add_argument("--jobs", type=int, default=3, help="workers in each parallel scenario suite")
    args = parser.parse_args(argv)
    if min(args.events, args.trials, args.jobs) < 1 or args.agents < 64 or args.seed < 0 or args.jobs < 2 and 5 in args.item:
        parser.error("positive workload sizes and at least two parallel suite workers required")
    if args.smoke and args.item != [1]:
        parser.error("--smoke applies to --item 1 only")
    args.out.mkdir(parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="m6-", dir=args.out.resolve()))
    print(directory, flush=True)
    bind_toolchain()
    if args.config:
        args.config = args.config.resolve()
    manifest = dict(schema=1, commit=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                    text=True).strip(), command=shlex.join(["python3", "tests/bench.py", "m6", *argv]),
                    thresholds=LIMITS, kernels={}, items={})
    actions = {1: multicore, 2: task_quality, 3: streams, 4: scale}
    for index in args.item:
        if str(index) in manifest["items"]:
            continue
        item = Item(directory/f"item-{index}")
        skip = None
        print(f"RUN item {index}", flush=True)
        try:
            if index in (2, 3) and not args.config:
                skip = "no D34 forwarder configuration supplied"
            elif index in (2, 3) and not valid_forward(args.config):
                item.issue("supplied file is not a D34 guest forwarder configuration", pending=True)
            else:
                elf = kernel("debug" if index == 5 else "release",
                             args.scenario_kernel if index == 5 else args.kernel, directory, manifest)
                if index == 5:
                    from m6_suite import suite
                    suite(item, args, elf)
                else:
                    actions[index](item, args, elf)
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
            item.issue(f"incomplete entry or result: {error}", pending=True)
        result = item.result(skip)
        save(item.path/"result.json", result)
        manifest["items"][str(index)] = result
        save(directory/"run.json", manifest)
        print(f"item {index} {result['status']}  {result['reason']}", flush=True)
    with (directory/"metrics.csv").open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["item", "metric", "n", "median", "p99", "stdev", "disturbed_fraction"])
        for index, result in manifest["items"].items():
            for name, values in (result["metrics"] or {"no measurements": distribution([])}).items():
                writer.writerow([index, name, *(values[k] for k in ("n", "median", "p99", "stdev")),
                                 result["interference"]["disturbed_fraction"]])
    return int(any(r["status"] in ("FAIL", "PENDING") for r in manifest["items"].values()))


def valid_forward(path):
    import re
    if not path.is_file():
        return False
    fields = dict(line.split("=", 1) for line in path.read_text().splitlines() if "=" in line)
    port = fields.get("TLS_PROXY_PORT", "")
    return bool(re.fullmatch(r"[0-9]{1,5}", port) and 0 < int(port) < 65536 and
                fields.get("MODEL_BASE_URL") == f"https://10.0.2.2:{port}/v1")
