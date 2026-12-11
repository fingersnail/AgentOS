"""Expand a verified experiment into contemporaneous comparisons."""
import csv
import json
from pathlib import Path
import sys

from benchmarks.core import ROOT
from q1.session_clocks import model_batch_command

PY = [sys.executable, "-B"]
BENCH = [*PY, str(ROOT / "tests/bench.py")]
MOTIVE = [*PY, str(ROOT / "tests/q1_motivation.py")]


def comparable_native(pack):
    steps = pack.get("native_steps", {}).values()
    if not any(step["kind"] == "compute" for step in steps):
        return False
    if any(step.get("algorithm_replacement") or step.get("algorithm_change") or
           step.get("classification") in ("algorithm-replacement", "算法替换") for step in steps):
        return False
    if pack["provider_source"] == "reference_solution":
        from q1.campaign_inputs import NATIVE
        with (NATIVE / "compute-smoke.csv").open() as stream:
            return not any(row["task"] == pack["task"] and row["algorithm"] == "算法替换"
                           for row in csv.DictReader(stream))
    return True


def jobs(a, spec, *, terminal_points=None):
    points = spec["points"]
    smoke = a.smoke
    name = a.experiment
    repeat = 1 if smoke else points.get("pairs", points.get("repeats", 1))
    seed = points.get("seed", 17)
    single = ["--repeat", "1", "--warmup", "0", "--accel", "kvm"]
    def bench(case, *opts):
        return [*BENCH, case, *opts, *single]
    def pair(key, left, right, n):
        return key, [left, right] if n % 2 == 0 else [right, left]
    def terminal(side, point, width, extra):
        task, source, mode, bundle, sha, volume = point
        cmd = [*PY, "-m", "q1.bundle_gateway", "--bundle", str(bundle), "--sha256", sha,
               "--kernel", str(a.paper_kernel), "--width", str(width), "--delay", "none", "--mechanism-counts", *extra]
        if volume:
            cmd.extend(["--tool-volume", str(volume)])
        return side, model_batch_command(cmd)
    if name == "E0":
        counts = "1" if smoke else ",".join(map(str, points["waiting_cli"]))
        yield "waiting", [("linux", [*MOTIVE, "waiting", "--cli-counts", counts, "--repeat", str(repeat)])]
        yield "recovery", [("linux", [*MOTIVE, "recovery", "--repeat", str(repeat)])]
        yield "population", [("publication", [*PY,"-m","experiments.population","--source",str(a.publication)])]
    elif name == "E1":
        from q1.stage_terminal import registered_points
        cfg = dict(modes=points["mode"], sources=["reference_solution", "recorded"])
        bundles, _ = registered_points(a.terminal_inputs, cfg, smoke)
        for task, source, mode, directory, sha, volume in bundles:
            if a.recorded_delay and "recorded_ns" not in json.loads((directory / "bundle.json").read_bytes()):
                yield f"{task}-{mode}-unavailable-recorded-timing", []
                continue
            delays = ["recorded"] if a.recorded_delay else (["none"] if smoke else points["delay"])
            for width in ([1] if smoke else points["width"]):
                for delay in delays:
                    for n in range(1 if smoke else points["pairs_by_width"][str(width)]):
                        cmd = [*PY, "-m", "q1.stage_terminal", "--bundle", str(directory), "--sha256", sha,
                               "--kernel",str(a.paper_kernel), "--mode",mode, "--width",str(width), "--delay",delay,
                               "--pair",str(n+1), "--cpu-group",a.cpu_group,"--task-vm"]
                        if smoke:
                            cmd.append("--smoke")
                        if volume:
                            cmd.extend(["--tool-volume",str(volume)])
                        yield f"{task}-{mode}-{width}-{delay}-{n+1}", [("terminal-pair",cmd)]
    elif name == "E3":
        for size, rate in ([(2,1)] if smoke else [(n,1) for n in points["agents"]]
                           + [(points["compressed_agents"],r) for r in points["arrival_scale"] if r != 1]):
            for n in range(repeat):
                src = ["--trace",str(ROOT/"tests/fixtures/t0317/smoke-input.json"),"--tool-cap-ms","20"] if smoke else [
                       "--source",str(a.publication),"--window-min",str(points["window_minutes"])]
                base = [*BENCH,"q1","trace","--kernel",str(a.paper_kernel),"--size",str(size),"--arrival-scale",
                        str(rate),"--seed",str(seed+n),"--repeat","1","--warmup","0",*src]
                for j, cli in enumerate(("codex","claude")):
                    yield pair(f"n{size}-x{rate}-{cli}-{n+1}",("guest",[*base,"--side","guest"]),
                               (cli,[*base,"--side",cli]),n+j)
    elif name == "E4":
        yield "subscription-order", [("switch-pair", [*BENCH, "q5-no-wait-q2-subscription-order", "--axis",
              "agents=" + ("100" if smoke else "100,1000"), "--repeat",str(repeat),"--warmup","0","--accel","kvm"])]
        cmd = [*BENCH,"d68","--engine","stream","--kernel",str(a.probe_kernel),"--topology",
               "synthetic" if smoke else "trace","--loads","1,4","--cores","2" if smoke else "8","--pairs",str(repeat),
               "--seed",str(seed),"--iterations","10000","--mode","smoke" if smoke else "formal"]
        if not smoke:
            cmd.extend(["--cpu-group", a.cpu_group])
            if a.publication:
                cmd.extend(["--publication", str(a.publication)])
        yield "idle-and-crowded", [("graph-pair",cmd)]
    elif name == "E5":
        for n in range(repeat):
            trial_seed = ["--seed",str(seed+n)]
            def linux(kind, count, *opts):
                return "linux-"+kind, [*PY,"-m","baselines.e5",kind,"--count",str(count),*trial_seed,*opts]
            for count in ([100] if smoke else points["sleeping"]):
                yield pair(f"wake-{count}-{n+1}",("guest",bench("q2-agents","--axis",f"agents={count}",*trial_seed)),
                           linux("eventfd",count),n)
            for count in ([1] if smoke else [1,16,128]):
                yield pair(f"sleep-memory-{count}-{n+1}",("guest",bench("q2-waiting-memory","--axis",f"agents={count}",*trial_seed)),
                           ("linux-clis",[*MOTIVE,"waiting","--cli-counts",str(count),"--repeat","1"]),n)
            yield pair(f"call-{n+1}",("guest",bench("q4-mechanisms",*trial_seed)),linux("socket",points["calls"]),n)
            yield pair(f"stream-edit-{n+1}",("guest",bench("q3-stream","--axis",f"steps={points['steps']}",*trial_seed)),
                       linux("python",points["steps"],"--work","1024"),n)
            yield pair(f"missing-{n+1}",("guest",bench("q4-missing",*trial_seed)),
                       ("linux-restart",bench("q4-linux-retry",*trial_seed)),n)
            for cpu in ([1] if smoke else points["vcpus"]):
                yield f"throughput-{cpu}-{n+1}", [("guest",bench("q2-cpus","--smp",str(cpu),"--axis",f"cpus={cpu}",*trial_seed))]
    else:
        yield "index", [("switch-pair",[*BENCH,"q5-no-index-q2-index-scale","--axis",
                         "agents="+str(100 if smoke else points["index_agents"]),"--repeat",str(repeat),"--warmup","0"])]
        trace = (["--trace",str(ROOT/"tests/fixtures/t0317/smoke-input.json"),"--tool-cap-ms","20"] if smoke else
                 ["--source",str(a.publication),"--window-min","15"])
        yield "context", [("switch-pair",[*BENCH,"q1","trace","--side","guest","--context-pair",*trace,"--kernel",
                 str(a.paper_kernel),"--size",str(2 if smoke else points["shared_context_trace_agents"]),
                 "--repeat",str(repeat),"--warmup","0","--seed",str(seed)])]
        if terminal_points is None:
            from q1.stage_terminal import registered_points
            terminal_points, _ = registered_points(a.terminal_inputs, dict(
                modes=["A","B"], sources=["reference_solution","recorded"]), smoke)
        by_task = {}
        for point in terminal_points:
            by_task.setdefault(point[0],{})[point[2]] = point
        width = 1 if smoke else points["model_io_width"]
        for task, modes in by_task.items():
            for n in range(1 if smoke else points["terminal_pairs"]):
                yield pair(f"model-io-{task}-{width}-{n+1}",terminal("on",modes["A"],width,["--model-io","1"]),
                           terminal("off",modes["A"],width,["--model-io","0"]),n)
                if "B" in modes:
                    pack = json.loads((modes["B"][3]/"bundle.json").read_bytes())
                    if comparable_native(pack):
                        yield pair(f"native-{task}-{n+1}",terminal("B",modes["B"],width,[]),
                                   terminal("A",modes["A"],width,[]),n)
        for n in range(repeat):
            yield pair(f"environment-{n+1}",("guest",bench("q4-missing","--seed",str(seed+n))),
                       ("linux-restart",bench("q4-linux-retry","--seed",str(seed+n))),n)
