"""Build a private, operation-level index without executing a recorded command."""
from collections import Counter
import csv
from hashlib import sha256
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from cases import require
from evidence import digest, read, validate_plan

TESTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TESTS))
ARMS = ("original", "native")
FORMAL = {"E0": 3, "E1": 560, "E3": 30, "E4": 2, "E5": 65, "E6": 104}


def fingerprint(value):
    raw = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    return sha256(raw).hexdigest()


def plans(pack, blobs, *, default_seconds=180):
    """Use the same fixed deadlines as the gateway CLI, including registered overrides."""
    from q1.bundle_gateway import encode
    from q1.bundle_task import delivery_paths
    from q1.task_protocol import declaration
    script = read(blobs/pack["script"])
    outputs = delivery_paths(pack, script)
    task = SimpleNamespace(name=pack["task"], delivery_paths=outputs)
    budget = pack.get("replay_budget", {})
    saved = os.environ.get("AGENT_OS_D77_SCRIPT_SHA256")
    os.environ["AGENT_OS_D77_SCRIPT_SHA256"] = script["script_sha256"]
    try:
        result = {arm: encode(task, pack, blobs, 1000*budget.get("foreground_wait_s", 30),
                              1000*budget.get("total_s", default_seconds), separate_shell_deadlines=True,
                              native_tools=arm == "native") for arm in ARMS}
    finally:
        if saved is None:
            os.environ.pop("AGENT_OS_D77_SCRIPT_SHA256")
        else:
            os.environ["AGENT_OS_D77_SCRIPT_SHA256"] = saved
    validate_plan(result["native"], script, pack, declaration(task.name)["workdir"], outputs)
    for field in ("sha256", "round_sha256", "rounds", "logical_bytes"):
        require(result["original"][field] == result["native"][field], "logical arms differ")
    return result


def triggers(plan, bundle):
    """Bind logical operations to actual call indices including implicit declarations."""
    for i, (calls, turn) in enumerate(zip(plan["guest"], bundle["turns"], strict=True)):
        turn["guest_calls"] = [dict(tool=name, args_sha256=fingerprint(args), operation=None,
                                    trigger="implicit-declaration") for name, args in calls]
        ops = turn["operations"]
        implicit = i == 0 and not any(op["tool"] == "declare_delivery" for op in ops)
        call = int(implicit)
        if implicit:
            require(calls[0][0] == "work.declare_delivery", "missing initial declaration")
        for j, op in enumerate(ops):
            tool, route = op["tool"], op["route"]
            if tool in ("message", "complete"):
                op.update(trigger="protocol", call=None)
                continue
            name, args = calls[call]
            coord = f"{i}/{call}"
            tag = name
            if coord in plan.get("pre_spawn_rejections", {}):
                require(route == "rejected", "unexpected adapter denial")
                tag = "pre-spawn-denial"
            elif coord in plan.get("recorded_sessions", {}):
                tag = "session-"+args[2].split(":")[0]
            elif coord in plan.get("image_observations", {}):
                tag = "image-metadata"
            elif name == "native_run":
                tag = "command"
            require((tag == "pre-spawn-denial") == (route == "rejected"), "denial lost")
            require((tag == "work.run_file") == (route == "flow"), "flow lost")
            op.update(trigger=tag, call=call, guest=name)
            turn["guest_calls"][call].update(trigger=tag, operation=j)
            call += 1
        require(call == len(calls), "unindexed guest calls")


def command_index(items):
    """No inferred execution. Preserve repeats, unknowns and dormant replacement edges."""
    rows = []
    for b in items:
        for i, turn in enumerate(b["turns"]):
            for j, op in enumerate(turn["operations"]):
                for source in ("dependencies", "requested", "linux_comparison"):
                    for k, dep in enumerate(op.get(source, [])):
                        role = {"requested": "replaced", "linux_comparison": "comparator"}.get(source)
                        if role is None:
                            role = ("adapter" if dep["via"][:1] == ["adapter"] else
                                    "unresolved" if dep["status"] == "unknown" else
                                    "nested" if dep["via"] else "direct")
                        rows.append(dict(line=b["line"], mode=b["mode"], turn=i, operation=j,
                                         call=op["call"], trigger=op["trigger"], source=source, edge=k,
                                         role=role, execution="unverified", **dep))
    return rows


def points():
    for repeat in (1, 2, 3):
        for width in ((1, 16, 128) if repeat == 1 else (1,)):
            for delay in ("none", "uniform"):
                yield repeat, width, delay


def formal(rows, participants):
    """Resolve by exact CSV identities. Never infer a task by splitting its name."""
    lookup = {f"{task}-{mode}-{w}-{d}-{r}": (line, r, w, d)
              for (task, mode), line in participants.items() for r, w, d in points()}
    require(Counter(row["experiment"] for row in rows) == FORMAL, "effective registration size")
    seen = set()
    result = []
    for row in rows:
        exp, cell = row["experiment"], row["cell"]
        key = exp, cell
        require(key not in seen, "duplicate registered cell")
        seen.add(key)
        entry = dict(experiment=exp, arms=row["registered_arms"].split(","), cell=cell,
                     role="mechanism", tool_credit=False)
        if exp == "E1":
            require(cell in lookup and entry["arms"] == ["pair"], "unregistered E1 coordinates")
            line, repeat, width, delay = lookup[cell]
            entry.update(role="terminal", lines=[line], repeat=repeat, width=width, delay=delay)
        elif exp == "E3" or exp == "E6" and cell in ("context", "original-trace", "original-trace-ablation"):
            entry.update(role="trace-effect")
        elif exp == "E6" and cell.startswith(("model-io-", "native-")):
            label, repeat = cell.rsplit("-", 1)
            switch = label.startswith("model-io-")
            task = label.removeprefix("model-io-").removesuffix("-128") if switch else label.removeprefix("native-")
            require((not switch or label.endswith("-128")) and repeat in ("1", "2")
                    and sorted(entry["arms"]) == (["off", "on"] if switch else ["A", "B"]),
                    "invalid E6 arms")
            entry.update(role="model-io" if switch else "native-ablation", repeat=int(repeat),
                         lines=[participants[task, mode] for mode in (["A"] if switch else entry["arms"])])
        elif exp == "E0":
            entry.update(role="baseline-or-publication")
        result.append(entry)
    require(len(lookup) == FORMAL["E1"] and Counter(e["role"] for e in result) == {
        "terminal": 560, "trace-effect": 33, "model-io": 72, "native-ablation": 28,
        "baseline-or-publication": 3, "mechanism": 68}, "formal routes incomplete")
    return result


def check_command(entry, side, argv, inputs):
    """Validate actual scheduler arguments against the independent registration."""
    def option(flag):
        require(argv.count(flag) == 1, f"missing or duplicate {flag}")
        return str(argv[argv.index(flag)+1])

    role = entry["role"]
    if role in ("terminal", "model-io", "native-ablation"):
        direct = role != "terminal"
        runner = "q1.bundle_gateway" if direct else "q1.stage_terminal"
        require(runner in argv and argv.count("--native-tools") == 1
                and "--boot-toolbox-receipt" not in argv and "--separate-shell-deadlines" in argv,
                "old guest path or changed deadlines")
        require(not direct or (argv.count("--native-isolation") == 1
                and argv.index("--") < argv.index(runner) < argv.index("--native-tools")
                and argv.index("--") < argv.index("--native-isolation")), "wrong gateway scope")
        index = entry["arms"].index(side) if role == "native-ablation" else 0
        line = entry["lines"][index]
        expected, mode, path = inputs[line]
        require(option("--bundle") == str(path) and option("--sha256") == expected
                and option("--width") == str(entry.get("width", 128))
                and option("--delay") == entry.get("delay", "none"), "wrong participant, width or delay")
        if not direct:
            require(option("--mode") == mode and option("--pair") == str(entry["repeat"])
                    and "--task-vm" in argv and "--e1-clocks" in argv, "wrong E1 mode, repeat or clocks")
        elif role == "model-io":
            require(option("--model-io") == ("1" if side == "on" else "0"), "wrong E6 switch")
        else:
            require(side == mode, "wrong E6 participant order")
        return dict(side=side, module=runner, line=line, native_requested=True)
    require("--native-tools" not in argv and "--native-isolation" not in argv,
            "non-terminal arm masquerading as native execution")
    trace = any(argv[i:i+2] == ["q1", "trace"] for i in range(len(argv)-1))
    effect = trace or any(Path(str(x)).as_posix().endswith("/overlap/functional.py") for x in argv)
    require(not effect or role == "trace-effect", "unindexed effect replay")
    return dict(side=side, effect=effect, native_requested=False)


def scheduled(cells, entries, work):
    """Dry-expand the current command builders. Never launch a campaign or a guest."""
    from inventory import canonical
    sys.path.insert(0, str(TESTS/"campaigns/rebuttal"))
    try:
        from campaign import parse_args
        from schedule import schedule, distinct_jobs
    finally:
        sys.path.pop(0)
    participants, inputs = [], {}
    for line, row, directory, pack, _, steps, _ in entries:
        if row["mode"] == "B":
            directory = work/str(line)
            directory.mkdir()
            (directory/"bundle.json").write_bytes(canonical(dict(pack, native_steps=steps)))
        inputs[line] = row["bundle_sha256"], row["mode"], directory
        participants.append((row["task"], row["source"], row["mode"], directory,
                             row["bundle_sha256"], work/"checker"))
    args = parse_args(["--run-id", "static-index", "--native-tools", "--kernel", "stock",
                       "--probe-kernel", "probe", "--publication", "publication",
                       "--cache", "cache", "--checker-image", "checker"])
    args.experiment = list(FORMAL)
    jobs, aliases = distinct_jobs(list(schedule(args, participants)))
    actual = {(exp, cell): arms for exp, cell, arms in jobs}
    require(len(actual) == len(jobs) == len(cells) and all(actual.values()), "extra, empty or missing scheduled cell")
    for entry in cells:
        arms = actual[entry["experiment"], entry["cell"]]
        require([side for side, _ in arms] == entry["arms"], "registered arm order changed")
        entry["commands"] = [check_command(entry, side, cmd, inputs) for side, cmd in arms]
        if entry["role"] == "trace-effect":
            require(any(cmd["effect"] for cmd in entry["commands"]), "missing trace driver")
    return dict(cells=len(actual), arms=sum(map(len, actual.values())), aliases=aliases)


def catalogue(root, scratch):
    from inventory import bundles, scan_bundles, summarize
    entries = list(bundles(root))
    items = list(scan_bundles(entries))
    by_task = {}
    calls = Counter()
    for b, (line, row, folder, pack, rounds, steps, _) in zip(items, entries, strict=True):
        require(b["line"] == line and b["bundle_sha256"] == row["bundle_sha256"], "input changed")
        by_task[row["task"], row["mode"]] = line
        spec = dict(pack, native_steps=steps) if row["mode"] == "B" else pack
        generated = plans(spec, folder/"blobs")
        b["plans"] = {k: fingerprint(v) for k, v in generated.items()}
        b["script_blob"] = pack["script"]
        triggers(generated["native"], b)
        calls.update(name for group in generated["native"]["guest"] for name, _ in group)
        for turn, source in zip(b["turns"], rounds, strict=True):
            turn["logical_sha256"] = source["logical_sha256"]
    with (root/"effective-registration.csv").open() as stream:
        cells = formal(list(csv.DictReader(stream)), by_task)
    with TemporaryDirectory(dir=scratch) as work:
        schedule_info = scheduled(cells, entries, Path(work))
    summary = summarize(items)
    require(Counter(b["mode"] for b in items) == {"A": 36, "B": 20} and summary["rounds"] == 410
            and sum(summary["operations"].values()) == 503,
            "missing A/B participants or turns")
    commands = command_index(items)
    summary.update(schedule=schedule_info, calls=calls,
                   edges=Counter(e["role"] for e in commands),
                   triggers=Counter(op["trigger"] for b in items for r in b["turns"] for op in r["operations"]),
                   formal=Counter(e["role"] for e in cells))
    return dict(summary=summary, bundles=items, cells=cells, commands=commands,
                registration={p: digest(root/p) for p in ("trace-inputs.csv", "effective-registration.csv")})
