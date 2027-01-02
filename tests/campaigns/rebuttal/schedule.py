"""Expand the M11 measurements against one frozen stock and probe build."""
import sys
from types import SimpleNamespace
from pathlib import Path

from repro import ROOT, read
from experiments.plan import jobs
from q1.stage_terminal import qualified_tasks, registered_points

PY = [sys.executable, "-B"]
BENCH = [*PY, str(ROOT / "tests/bench.py")]
EXPERIMENTS = tuple(f"E{i}" for i in range(7))
CPLUS_CELLS = {
    "E1": {f"schemelike-metacircular-eval-A-{width}-none-1" for width in (1, 16, 128)},
    "E3": {"1723-asyncio", "10000-asyncio"},
    "E5": {"call-1", "wake-1000-1"},
    "E6": {"model-io-hello-world-128-1", "original-trace-ablation"},
}


def terminal_cell(experiment, key):
    return experiment == "E1" or (experiment == "E6" and key.startswith(("model-io-", "native-")))


def require_native_arms(experiment, key, arms):
    if not terminal_cell(experiment, key):
        return
    sides = ["pair"] if experiment == "E1" else (["off", "on"] if key.startswith("model-io-") else ["A", "B"])
    if sorted(side for side, _ in arms) != sides:
        raise ValueError("missing native terminal arms")
    module = "q1.stage_terminal" if experiment == "E1" else "q1.bundle_gateway"
    for _, cmd in arms:
        if (module not in cmd or cmd.count("--native-tools") != 1
                or "--boot-toolbox-receipt" in cmd
                or (experiment == "E6" and ("--native-isolation" not in cmd or cmd.index("--native-tools") < cmd.index("--")))):
            raise ValueError("native terminal path lost or replaced")


def required_inputs(a):
    if getattr(a, "profile_suite", False):
        if a.smoke or a.experiment or getattr(a, "cell", None):
            raise ValueError("--profile-suite selects its own formal experiments and cells")
        return {"inventory", "cache", "checker_image", "publication"}
    experiments = set(a.experiment or EXPERIMENTS)
    cell = getattr(a, "cell", None)
    if getattr(a, "native_tools", False) and "E2" in experiments:
        raise ValueError("native E2 uses frozen inputs only, live recording disabled")
    if cell is not None and (len(experiments) != 1 or not cell):
        raise ValueError("--cell needs one --experiment and a cell key")

    required = set()
    if experiments & {"E1", "E2"} or "E6" in experiments and (cell is None or cell.startswith(("model-io-","native-"))):
        required.update(("inventory", "cache"))
        if not getattr(a, "replay_only", False):
            required.add("checker_image")
    if "E3" in experiments or "E0" in experiments and (cell in (None, "waiting", "waiting-round", "recovery-guest")
            or cell == "recovery" and getattr(a, "replay_only", False)):
        required.add("checker_image")
    if "E5" in experiments and not a.smoke and (cell is None or cell.startswith("sleep-memory-")):
        required.add("checker_image")
    if "E2" in experiments:
        required.add("toolbox")
        if not a.smoke:
            required.add("model_config")
    if not a.smoke and ("E3" in experiments or
                         "E0" in experiments and cell in (None, "population") or
                         "E6" in experiments and cell in (None, "context", "original-trace-ablation")):
        required.add("publication")
    return required


def qualified_points(a, required):
    if "inventory" not in required:
        return []
    config = dict(modes=["A", "B"], sources=["reference_solution", "recorded"])
    targeted = bool(getattr(a, "cell", None) or getattr(a, "profile_suite", False))
    points, _ = registered_points(a.inventory, config, a.smoke, current_inputs=True, allow_pending=targeted)
    count = len({point[0] for point in points})
    if not a.smoke and not targeted and count != 37:
        raise ValueError(f"expected 37 qualified tasks, got {count}")
    return points


def quality_roster(tasks, smoke):
    # A missing recording cannot change the E2 budget or the alternating arm order.
    return sorted(qualified_tasks() if not smoke and len(tasks) < 37 else tasks)


def schedule(a, points=None, *, identity=None):
    # Only standalone schedule previews have no verified kernel identity.
    native = (getattr(a, "native_tools", False) if identity is None
              else identity.get("execution") == "native-tools")
    if points is None:
        points = qualified_points(a, required_inputs(a))
    cell = getattr(a, "cell", None)
    found = False
    profile = getattr(a, "profile_suite", False)
    pending = {(exp, key) for exp, keys in CPLUS_CELLS.items() for key in keys} if profile else set()
    for exp, key, arms in registered_jobs(a, points, native):
        if profile:
            if (exp, key) not in pending:
                continue
            if not arms:
                raise ValueError(f"C+ profile requires the registered input for {exp}/{key}")
            pending.remove((exp, key))
            for side, command in arms:
                if exp == "E1":
                    command.append("--phase-profile")
                elif exp == "E3" and side == "guest":
                    command.append("--cpu-profile")
        if cell is not None and key != cell:
            continue
        found = True
        for _, command in arms:
            if command[:len(BENCH)] == BENCH and command[len(BENCH)].startswith(("q2-", "q3-", "q4-", "q5-")):
                command.append("--require-complete")
        if native and terminal_cell(exp, key):
            for _, command in arms:
                command.append("--native-tools")
                if exp == "E6":
                    command.append("--native-isolation")
            require_native_arms(exp, key, arms)
        yield exp, key, arms
    if cell is not None and not found:
        raise ValueError(f"{a.experiment[0]}: no registered cell {cell!r} in this run")
    if pending:
        raise ValueError(f"C+ profile cells absent from the registered schedule: {sorted(pending)}")


def waiting_vm(a, experiment, counts, repeat):
    cli_timeout = getattr(a, "waiting_cli_timeout", None) or a.timeout
    return [*PY, Path(__file__).with_name("linux_vm.py"), "--experiment", experiment,
            "--image", a.checker_image, "--side", "waiting", "--timeout", str(cli_timeout),
            "--repeat", str(repeat), "--counts", *map(str, counts)]


def distinct_jobs(entries):
    missing = {tuple((s, tuple(cmd)) for s,cmd in arms): key for exp,key,arms in entries
               if exp == "E5" and key.startswith("missing-") and arms}
    jobs, aliases = [], {}
    for exp, key, arms in entries:
        if exp == "E6" and key.startswith("environment-"):
            same = missing.get(tuple((s, tuple(cmd)) for s,cmd in arms))
            if same:
                aliases[f"E6/{key}"] = f"E5/{same}"
                continue
        jobs.append((exp, key, arms))
    return jobs, aliases


def registered_jobs(a, points, native):
    inputs = {(task, mode):(bundle, sha, volume) for task, _, mode, bundle, sha, volume in points}
    tasks = sorted({task for task, _ in inputs})
    spec = lambda name: read(ROOT / "tests/experiments/register" / (name + ".json"))
    for experiment in EXPERIMENTS:
        if getattr(a, "profile_suite", False) and experiment not in CPLUS_CELLS:
            continue
        if a.experiment and experiment not in a.experiment:
            continue
        params = SimpleNamespace(smoke=a.smoke, recorded_delay=False, experiment=experiment, publication=a.publication,
                                 terminal_inputs=a.inventory, paper_kernel=a.kernel, probe_kernel=a.probe_kernel,
                                 cpu_group="0-7" if a.slot=="0" else "8-15")
        if experiment in ("E0","E4","E5"):
            for key, arms in jobs(params, spec(experiment)):
                target = getattr(a, "cell", None)
                # Run the registered recovery probe inside the offline Linux peer
                # when an image is supplied. The host can deny loopback setup
                # before bwrap even starts Python. Choose once, before timing.
                if experiment == "E0" and key == "recovery" and (
                        target == "recovery-guest" or
                        (target in (None, key) and a.checker_image is not None and not a.smoke)):
                    repeat = 1 if a.smoke else spec("E0")["points"]["repeats"]
                    yield experiment, target or key, [("linux", [*PY, Path(__file__).with_name("linux_vm.py"),
                        "--experiment", experiment, "--image", a.checker_image, "--side", "recovery",
                        "--timeout", str(a.timeout), "--repeat", str(repeat)])]
                    continue
                if experiment == "E0" and key == "waiting" and target == "waiting-round":
                    yield experiment, target, [("linux", waiting_vm(a, experiment, spec("E0")["points"]["waiting_cli"], 1))]
                    continue
                if a.smoke and key != {"E0":"waiting","E4":"subscription-order","E5":"missing-1"}[experiment]:
                    continue
                if experiment == "E0" and key == "waiting":
                    counts = [1] if a.smoke else spec("E0")["points"]["waiting_cli"]
                    arms = [("linux", waiting_vm(a, "E0", counts, 1 if a.smoke else spec("E0")["points"]["repeats"]))]
                elif experiment == "E5" and key.startswith("sleep-memory-") and not a.smoke:
                    arms = [(side, waiting_vm(a, "E5", [cmd[cmd.index("--cli-counts") + 1]], 1)
                             if side == "linux-clis" else cmd) for side, cmd in arms]
                yield experiment, key, arms
        elif experiment == "E1":
            sizes = [1] if a.smoke else [1,16,128]
            for task in tasks:
                for mode in (("A",) if a.smoke else ("A","B")):
                    for width in sizes:
                        for delay in (["none"] if a.smoke else ["none","uniform"]):
                            key = f"{task}-{mode}-{width}-{delay}"
                            if (task,mode) not in inputs:
                                # A native inventory may have no B recording for this task.
                                # Explicit requests and missing A inputs still fail closed.
                                if (native and not getattr(a, "cell", None)
                                        and mode == "B" and (task, "A") in inputs):
                                    continue
                                yield experiment, key, []
                                continue
                            bundle, sha, volume = inputs[task,mode]
                            cmd = [*PY,"-m","q1.stage_terminal","--bundle",bundle,"--sha256",sha,"--kernel",a.kernel,
                                   "--mode",mode,"--width",str(width),"--delay",delay,"--task-vm","--e1-clocks",
                                   "--arm-timeout",str(a.timeout),"--separate-shell-deadlines","--rebuttal-slot",a.slot]
                            if volume:
                                cmd += ["--tool-volume",volume]
                            if a.smoke:
                                cmd += ["--linux-configuration","codex","off","resident"]
                            count = 1 if a.smoke else spec("E1")["points"]["pairs_by_width"][str(width)]
                            for n in range(1,count+1):
                                yield experiment, f"{key}-{n}", [("pair",[*cmd,"--pair",str(n)])]
        elif experiment == "E2":
            if native:
                raise ValueError("native E2 uses frozen inputs only, live recording disabled")
            selected = quality_roster(tasks, a.smoke)
            if a.smoke:
                selected = [t for t in ("hello-world", "log-summary") if (t, "A") in inputs][:1]
                if not selected:
                    raise ValueError("E2 smoke requires a registered hello-world or log-summary bundle")
            for i, task in enumerate(selected):
                if (task, "A") not in inputs:
                    if getattr(a, "cell", None) == task:
                        raise ValueError(f"{task}: missing qualified replacement input")
                    continue
                bundle, sha, volume = inputs[task,"A"]
                common = ["--kernel", a.kernel, "--bundle", bundle, "--sha256", sha, "--cache", a.cache,
                          "--checker-image", a.checker_image, "--timeout", str(a.timeout)]
                if a.smoke:
                    linux = ["--fixture", "--fixture-budget-db", a.budget_ledger]
                    gateway = ["--fixture", "--budget-db", a.budget_ledger]
                else:
                    linux = gateway = ["--config", a.model_config, "--budget-db", a.budget_ledger,
                                       "--e2-deployment", a.deployment]
                if volume:
                    common += ["--tool-volume",volume]
                arms = [("linux",[*PY,"-m","q1.record_trial","--quality","--task",task,"--pack",a.toolbox,*linux,*common]),
                        ("gateway",[*PY,"-m","q1.quality_trial",*gateway,*common])]
                yield experiment, task, arms if i % 2 == 0 else arms[::-1]
        elif experiment == "E3":
            conditions = set()
            for n in ([2] if a.smoke else [1723,1000,10000]):
                for backend in (["asyncio"] if a.smoke else ["codex","claude","dsh","asyncio"]):
                    cmd = [*BENCH,"q1","trace","--kernel",a.probe_kernel,"--size",str(n),"--repeat","1","--warmup","0","--seed","17"]
                    if a.smoke:
                        cmd += ["--trace",ROOT/"tests/fixtures/t0317/smoke-input.json","--tool-cap-ms","20"]
                    else:
                        cmd += ["--source",a.publication,"--window-min","15"]
                    plan = "smoke-input-toolcap20.json" if a.smoke else f"input-{n}.json"
                    peer = [*PY, Path(__file__).with_name("linux_vm.py"), "--experiment", "E3", "--image",
                            a.checker_image, "--side", backend, "--plan-name", plan, "--timeout", str(a.timeout)]
                    conditions.add((n, 1.0, 17, ("guest", backend)))
                    yield experiment, f"{n}-{backend}", [("guest", [*cmd, "--side", "guest"]), (backend, peer)]
            if not a.smoke:
                for key, arms in jobs(params, spec("E3")):
                    commands = dict(arms)
                    guest = list(commands["guest"])
                    guest[guest.index("--kernel")+1] = a.probe_kernel
                    size = int(guest[guest.index("--size")+1])
                    rate = float(guest[guest.index("--arrival-scale")+1])
                    seed = int(guest[guest.index("--seed")+1])
                    order = tuple(commands)
                    if (size,rate,seed,order) in conditions and getattr(a,"cell",None) != key:
                        continue
                    peer, = (side for side in order if side != "guest")
                    commands = {"guest":guest, peer:[*PY, Path(__file__).with_name("linux_vm.py"),
                                "--experiment","E3","--image",a.checker_image,"--side",peer,
                                "--plan","{trace-plan}","--timeout",str(a.timeout)]}
                    yield experiment, key, [(side, commands[side]) for side in order]
        else:
            for key, arms in jobs(params, spec("E6"), terminal_points=points):
                if key.startswith(("index","context","model-io-","native-")):
                    if key == "context":
                        for _, cmd in arms:
                            cmd[cmd.index("--kernel") + 1] = a.probe_kernel
                            if a.smoke:
                                cmd[cmd.index("--trace") + 1] = ROOT / "tests/fixtures/t0394/context-smoke.json"
                    if key.startswith(("model-io-","native-")):
                        driver = [*PY, Path(__file__).with_name("model_pair.py")]
                        if a.checker_image:
                            driver += ["--image", a.checker_image, "--checker-timeout", str(a.timeout)]
                        arms = [(side, [*driver, "--", *cmd, "--separate-shell-deadlines",
                                        "--record-session-times", "--guest-memory-mib", "32768",
                                        "--cache", a.cache]) for side, cmd in arms]
                    yield experiment, key, arms
                elif key.startswith("environment-") and not a.smoke:
                    yield experiment, key, arms
            if not a.smoke:
                yield experiment, "original-trace-ablation", [("switch-pair", [*BENCH, "q1", "trace",
                    "--kernel", a.probe_kernel, "--source", a.publication, "--window-min", "15", "--seed", "17",
                    "--size", str(spec("E6")["points"]["shared_context_trace_agents"]), "--side", "guest",
                    "--ablate", "--warmup", "0", "--repeat", str(spec("E6")["points"]["pairs"])])]
            yield experiment, "original-trace", [("guest", [*PY,ROOT/"tests/campaigns/t0365/overlap/functional.py",
                                                             "guest","{output}","--kernel",a.probe_kernel])]
