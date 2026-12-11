"""Run paired D68 subscription-dispatch trials in the wAgent kernel."""

import argparse
from contextlib import nullcontext
import json
import os
from pathlib import Path
import subprocess
import sys

from joint.cpu_groups import GROUPS
from joint.timing_locks import reserve_group as reserved

from d68 import guest
from d68.metrics import RULES, measure, summarize
from d68.topology import FIXTURE, project, sha, synthetic, workload

ROOT = guest.ROOT
FUNCTIONAL = [8, 9, *range(18, 24)]
TIMING = {**GROUPS, "8-15": list(range(8, 16))}


def save(path, obj):
    path.write_text(json.dumps(obj, indent=2, ensure_ascii=False) + "\n")


def binaries(out, kernel):
    prefix = ["taskset", "-c", "18-23", "nice", "-n", "19", "ionice", "-c", "3"]
    if kernel is None:
        cmd = [*prefix, sys.executable, "-B", "tests/guest-probes/build.py"]
        with (out / "build.log").open("w") as log:
            kernel = Path(subprocess.check_output(cmd, cwd=ROOT, text=True, stderr=log).strip()).resolve()
    worker = out / "d68-sum"
    subprocess.run([*prefix, "cc", "-nostdlib", "-static", "-no-pie", "-Wl,--build-id=none",
                    "-o", worker, ROOT / "tests/guest-probes/d68-sum.S"], check=True)
    return kernel.resolve(strict=True), worker


def host_inventory():
    # Processor is the CPU of last execution. Per-trial placement reports contain
    # each running guest's actual vCPU mapping and scheduler wait deltas.
    rows = subprocess.check_output(["ps", "-eLo", "pid=,tid=,psr=,stat=,comm="], text=True)
    result = []
    timing_cpus = set().union(*TIMING.values())
    for line in rows.splitlines():
        pid, tid, cpu, state, name = line.split(None, 4)
        if int(cpu) in timing_cpus and (state.startswith("R") or "/KVM" in name):
            result.append(dict(pid=int(pid), tid=int(tid), cpu=int(cpu), state=state, name=name))
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="new directory for the registration and all receipts")
    parser.add_argument("--kernel", type=Path, help="prebuilt guest-probes kernel")
    parser.add_argument("--topology", choices=("trace", "synthetic"), default="trace")
    parser.add_argument("--publication", type=Path, help="project the trace topology from the pinned D31 publication")
    parser.add_argument("--fanout", type=int, default=4, help="synthetic direct subscribers")
    parser.add_argument("--depth", type=int, default=4, help="synthetic hub-to-tail edges")
    parser.add_argument("--engine", choices=("both", "stream", "linux"), default="both")
    parser.add_argument("--cores", type=int, choices=range(1, 9), default=4)
    parser.add_argument("--loads", default="1,4", help="comma-separated distinct initial ready/vCPU ratios from 1,2,4,8")
    parser.add_argument("--waves", type=int, default=1)
    parser.add_argument("--wave-us", type=int, default=10000, help="target spacing from first admission")
    parser.add_argument("--iterations", type=int, default=10000, help="integer additions per activation")
    parser.add_argument("--seed", type=int, default=327)
    parser.add_argument("--pairs", type=int, help="paired repetitions per load and engine")
    parser.add_argument("--timeout", type=int, default=90)
    parser.add_argument("--mode", choices=("smoke", "formal"), default="smoke")
    parser.add_argument("--cpu-group", choices=TIMING, help="reserved host group for formal batches")
    args = parser.parse_args(argv)
    smoke = args.mode == "smoke"
    if smoke == bool(args.cpu_group):
        parser.error("choose a timing --cpu-group only for --mode formal")
    pairs = args.pairs if args.pairs is not None else (1 if smoke else 4)
    try:
        loads = [int(x) for x in args.loads.split(",")]
    except ValueError:
        parser.error("expected numeric load ratios")
    if not loads or set(loads) - {1, 2, 4, 8} or len(loads) != len(set(loads)):
        parser.error("expected distinct load ratios from 1,2,4,8")
    if not (pairs >= 1 and args.waves >= 1 and args.wave_us >= 0 and args.timeout > 0
            and 1 <= args.iterations <= 100_000_000 and args.fanout >= 1 and args.depth >= 1):
        parser.error("invalid work, topology or scheduling parameter")
    if args.topology == "trace":
        if args.publication is None and not FIXTURE.is_file():
            parser.error("trace topology requires --publication or the registered trace-topology.json")
        topo = project(args.publication) if args.publication else json.loads(FIXTURE.read_bytes())
    else:
        topo = synthetic(args.fanout, args.depth)
    engines = ["stream", "linux"] if args.engine == "both" else [args.engine]
    cpus = FUNCTIONAL if smoke else TIMING[args.cpu_group]
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    kernel, worker = binaries(out, args.kernel)
    schedule = []
    for rep in range(pairs):
        for ei, engine in enumerate(engines):
            for li, load in enumerate(loads):
                plan = workload(topo, args.cores, load, args.waves, args.wave_us, engine, args.iterations, args.seed + rep)
                directory = f"{engine}-{load}x-p{rep+1}"
                (out / directory).mkdir()
                path = out / directory / "input.json"
                save(path, plan)
                order = ["off", "on"] if (li + ei + rep) % 2 == 0 else ["on", "off"]
                schedule.append(dict(directory=directory, engine=engine, load=load, seed=plan["seed"],
                                     order=order, input_sha256=sha(path.read_bytes())))
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    registration = dict(schema=1, mode=args.mode, source_revision=revision, rules=RULES, cores=args.cores,
                        host_cpus=cpus, waves=args.waves, wave_us=args.wave_us, iterations=args.iterations,
                        kernel_sha256=sha(kernel.read_bytes()), worker_sha256=sha(worker.read_bytes()), topology=topo,
                        fixed_config={"SCHEDULER_POLICY": "dependency"}, switch="agentos.wait_sched", schedule=schedule)
    save(out / "registration.json", registration)
    results = []
    with (nullcontext() if smoke else reserved(args.cpu_group, cpus=cpus)):
        os.sched_setaffinity(0, cpus)
        if not smoke:
            inventory = host_inventory()
            save(out / "host-inventory.json", inventory)
            if any(row["cpu"] in cpus and "/KVM" in row["name"] for row in inventory):
                raise SystemExit("another guest occupies the reserved CPUs; see host-inventory.json")
        for entry in schedule:
            pair = {**entry, "arms": {}}
            results.append(pair)
            path = out / entry["directory"] / "input.json"
            for arm in entry["order"]:
                directory = path.parent / arm
                directory.mkdir()
                try:
                    if sha(path.read_bytes()) != entry["input_sha256"]:
                        raise ValueError("registered input changed")
                    plan = json.loads(path.read_bytes())
                    raw, cpu, noise = guest.run(directory, path, kernel, worker, args.cores,
                                                arm == "on", args.timeout, None if smoke else cpus)
                    metrics = measure(plan, raw, cpu, arm == "on")
                    receipt = dict(d38=noise, metrics=metrics)
                except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError) as error:
                    receipt = dict(error=f"{type(error).__name__}: {error}")
                pair["arms"][arm] = receipt
                save(directory / "receipt.json", receipt)
                print(f"{entry['directory']}/{arm}  {receipt.get('error') or receipt['metrics']['counter_state']}", flush=True)
            save(out / "pairs.json", results)
    verdicts = summarize(results, smoke)
    save(out / "summary.json", verdicts)
    return int(any(v["verdict"] == "incomplete-or-invalid" for v in verdicts))


if __name__ == "__main__":
    raise SystemExit(main())
