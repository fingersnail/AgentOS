"""Run one registered D70 terminal pair and audit its original submissions outside the timing lock."""

import argparse
from contextlib import ExitStack
from itertools import product
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from benchmarks.artifacts import digest_file
from benchmarks.core import ROOT
from experiments.d77_capture import ARM_SETS, SUPPLEMENTS, capture_phase
from joint.host import TERMINAL_GROUPS, TimingWindowExpired, reserve, snapshot
from joint.images import save
from .bundle_compare import CONTRACT, compare
from .replay_bundle import validate
from .session_clocks import BATCH_SECONDS, arm_timeout_seconds, linux_clocks


PAIRED_MEMORY_MIB = 32768
SERIES_ADAPTER = "tools/linux-ext/terminal-series.py"
PRE_D81_SERIES_SHA256 = "55e634c35776b1085acedacde6eaf3597e72dc55aac05c6d916f6d9a0c7c0718"
D81_SERIES_SHA256 = "82a65bc58f0b2f63e14f63d507454a10a85ba37b303ee1e3d756a7f4bbc48298"


def shell_deadline_policy(requested, root, arm_set):
    if requested is not None:
        return requested
    if arm_set in SUPPLEMENTS:
        primary = json.loads((root / "provider.json").read_bytes())
        return primary["separate_shell_deadlines"]
    return True


def verify_supplement_provider(path, provider, arm_set):
    if not path.is_file():
        raise ValueError(f"D77 {arm_set} requires the primary provider.json")
    primary = json.loads(path.read_bytes())
    adapters = primary.get("adapter_sha256") if isinstance(primary, dict) else None
    # Accept the adapter transition that forwards the deadline to the guest VM.
    if (isinstance(adapters, dict) and adapters.get(SERIES_ADAPTER) == PRE_D81_SERIES_SHA256
            and provider["adapter_sha256"][SERIES_ADAPTER] == D81_SERIES_SHA256):
        adapters[SERIES_ADAPTER] = D81_SERIES_SHA256
    if json.dumps(primary, sort_keys=True) != json.dumps(provider, sort_keys=True):
        raise ValueError(f"D77 {arm_set} provider differs from the primary capture")


def qualified_tasks():
    import csv
    with (ROOT / "tests/fixtures/t0337/tasks.csv").open() as stream:
        return {r["task"] for r in csv.DictReader(stream) if r["paired_replay"] == "True"}


def registered_points(inventory, config, smoke, *, current_inputs=False, allow_pending=False):
    from .reference_volume import digest as volume_digest

    inventory = inventory.resolve(strict=True)
    entries = json.loads(inventory.read_bytes())
    points, inputs, seen = [], [inventory], set()
    volume_hashes = {}
    rejected = {}
    plain_packs = {}
    for entry in entries:
        bundle = (inventory.parent / entry["bundle"]).resolve(strict=True)
        sha = entry["sha256"]
        pack = validate(bundle, sha)
        task, source = pack["task"], pack["provider_source"]
        script = json.loads((bundle/"blobs"/pack["script"]).read_bytes())
        if current_inputs:
            from .input_qualification import input_problem
            issue = input_problem(pack, script)
            if issue:
                rejected[task] = issue
                continue
            plain = {k: v for k, v in pack.items() if k != "native_steps"}
            if plain_packs.setdefault((task, source), plain) != plain:
                raise ValueError(f"{task}/{source}: A and B have different replay inputs")
        volume = (inventory.parent / entry["volume"]).resolve(strict=True) if entry.get("volume") else None
        if volume and volume not in volume_hashes:
            volume_hashes[volume] = volume_digest(volume)
            inputs.append(volume)
        if volume_hashes.get(volume) != pack["tool_volume_sha256"]:
            raise ValueError(f"{task}: missing or different registered tool volume")
        inputs.append(bundle/"bundle.json")
        if source not in config["sources"]:
            continue
        for mode in entry["modes"]:
            key = task, source, mode
            if mode not in ("A", "B"):
                raise ValueError(f"unknown terminal mode {mode}")
            if mode not in config["modes"]:
                continue
            if key in seen:
                raise ValueError(f"invalid or duplicate registered point {key}")
            if not smoke and mode == "B":
                from .campaign_inputs import native_file
                native = native_file(task, script["script_sha256"], source == "recorded")
                registered = json.loads(native.read_bytes()) if native else {}
                if native is None or registered.get("mode_b", True) is False or registered.get("steps") != pack.get("native_steps", {}):
                    raise ValueError(f"{task}: B does not match its registered native source")
                inputs.append(native)
            seen.add(key)
            check_mode(pack, script, mode)
            points.append((task, source, mode, bundle, sha, volume))
    if not points:
        raise ValueError("empty terminal bundle inventory" + (f": {rejected}" if rejected else ""))
    if not smoke:
        from .input_qualification import WITHDRAWN
        qualified = qualified_tasks()
        supplied = {p[0] for p in points}
        pending = qualified - supplied
        allowed = WITHDRAWN.keys() if current_inputs and allow_pending else set()
        if supplied - qualified or pending - allowed:
            details = {task: rejected[task] for task in sorted(pending & rejected.keys())}
            raise ValueError(f"terminal inventory differs from the D70 ledger: {sorted(supplied ^ qualified)}"
                             + (f"; withdrawn inputs: {details}" if details else ""))
        preferred = {task: "recorded" if any(p[:2] == (task, "recorded") for p in points) else "reference_solution"
                     for task in supplied}
        points = [p for p in points if p[1] == preferred[p[0]]]
        for task, source in preferred.items():
            if "A" in config["modes"] and (task, source, "A") not in seen:
                raise ValueError(f"{task}: missing mode A")
    return points, inputs


def check_mode(pack, script, mode):
    native = pack.get("native_steps", {})
    if mode == "A" and native:
        raise ValueError("mode A needs the ordinary encoding of this logical script")
    if mode == "B":
        for row in script["rounds"]:
            for op in row["operations"]:
                if op["tool"] not in ("declare_delivery", "write_file", "message", "complete") and str(row["ordinal"]) not in native:
                    raise ValueError(f"{pack['task']} round {row['ordinal']}: register its native encoding or shell-only classification")


def run(args):
    slot = getattr(args, "rebuttal_slot", None)
    if args.smoke and not slot:
        return run_pair(args)
    previous = os.sched_getaffinity(0)
    try:
        cpus = {8, 9}
        if slot:
            from campaigns.rebuttal.slots import grade_cpus, HELPERS
            cpus = grade_cpus() if getattr(args, "phase", "all") == "grade" else HELPERS
        os.sched_setaffinity(0, cpus)
        return run_pair(args)
    finally:
        os.sched_setaffinity(0, previous)


def run_pair(args):
    memory_mib = getattr(args, "guest_memory_mib", PAIRED_MEMORY_MIB)
    if not 512 <= memory_mib <= 32768:
        raise ValueError("paired guest memory must be between 512 and 32768 MiB")
    phase = getattr(args, "phase", "all")
    if phase != "all" and not getattr(args, "rebuttal_slot", None):
        raise ValueError("separate M11 phases require a registered gpusrv62 slot")
    d77 = getattr(args, "d77_registration", None) is not None
    override = getattr(args, "arm_timeout", None)
    arm_timeout = arm_timeout_seconds(args.width, d77=d77, override=override)
    pack = validate(args.bundle, args.sha256)
    # A signed task fixes the replay window on both guests. Offline checking has its own arm budget.
    capture_timeout = pack.get("replay_budget", {}).get("total_s", arm_timeout)
    check_mode(pack, json.loads((args.bundle/"blobs"/pack["script"]).read_bytes()), args.mode)
    root = args.out.resolve()
    arm_set = capture_phase(getattr(args, "d77_arm_set", "all"), root)
    if arm_set != "all" and not getattr(args, "d77_registration", None):
        raise ValueError("a D77 arm set requires --d77-registration")
    if arm_set in SUPPLEMENTS:
        if not (root / "timing.json").is_file():
            raise ValueError(f"{arm_set} capture requires an existing D77 timing.json")
    elif phase != "grade":
        root.mkdir(parents=True, exist_ok=False)
    toolbox = getattr(args, "boot_toolbox_receipt", None)
    shell_deadlines = shell_deadline_policy(getattr(args, "separate_shell_deadlines", None), root, arm_set)
    provider = dict(linux_replay_sha256=digest_file(ROOT / "tools/linux-ext/replay.py"),
                                      token_count_rule="logical-utf8-ceil4-v1",
                                      gateway_toolbox_receipt_sha256=digest_file(toolbox) if toolbox else None,
                                      separate_shell_deadlines=shell_deadlines,
                                      adapter_sha256={f: digest_file(ROOT / f) for f in (
                                          "tests/q1/file-decision.mjs", "tests/q1/recorded_timing.py",
                                          "tests/q1/fixed_gateway.py", "tools/linux-ext/host_fixture.py",
                                          "tools/linux-ext/cohort.py", "tools/linux-ext/guest.py",
                                          SERIES_ADAPTER)})
    native_tools = getattr(args, "native_tools", False)
    if native_tools:
        provider["execution"] = "native-tools"
    if arm_set in SUPPLEMENTS:
        verify_supplement_provider(root / "provider.json", provider, arm_set)
    elif phase == "grade":
        if json.loads((root / "provider.json").read_bytes()) != provider:
            raise ValueError("E1 scoring adapter differs from capture")
    else:
        save(root / "provider.json", provider)
    env = os.environ.copy()
    env["PYTHONPATH"] = os.pathsep.join([str(ROOT / "tests"), env.get("PYTHONPATH", "")])
    volume = ["--tool-volume", str(args.tool_volume)] if args.tool_volume else []
    gw = [sys.executable, "-Bm", "q1.bundle_gateway", "--bundle", str(args.bundle),
          "--sha256", args.sha256, "--kernel", str(args.kernel), "--width", str(args.width),
          "--out", str(root/"gateway"), "--delay", args.delay, "--guest-memory-mib", str(memory_mib), *volume]
    if native_tools:
        if toolbox:
            raise ValueError("native collection cannot boot a toolbox")
        gw.extend(["--native-tools", "--native-isolation"])
    if toolbox:
        gw.extend(["--boot-toolbox-receipt", str(toolbox.resolve(strict=True))])
    if not args.smoke or getattr(args, "task_vm", False):
        gw.append("--mechanism-counts")
    linux = [sys.executable, "-B", str(ROOT/"tools/linux-ext/terminal-series.py"),
             "--task-bundle", str(args.bundle), args.sha256, "--sessions", str(args.width),
             "--out", str(root/"linux"), "--delay", args.delay, "--repeat", "1", "--warmup", "0",
             "--memory-mib", str(memory_mib), *volume]
    if shell_deadlines:
        gw.append("--separate-shell-deadlines")
        linux.append("--separate-shell-deadlines")
    if not args.smoke or getattr(args, "task_vm", False):
        linux.append("--task-vm")
    clocks = getattr(args, "e1_clocks", False)
    if d77 or clocks or override is not None or "replay_budget" in pack:
        gw.extend(["--timeout", str(capture_timeout)])
        linux.extend(["--trial-timeout", str(capture_timeout)])
    if clocks:
        gw.append("--record-session-times")
    if d77:
        from experiments.d77_capture import run as record_replay
        return record_replay(args, root, gw, linux, env, pack, arm_timeout_s=capture_timeout)
    config = getattr(args, "linux_configuration", None)
    if config:
        if args.delay != "none" or config[0] not in ("codex", "claude") or config[1] not in ("off", "on") or config[2] not in ("default", "resident"):
            raise ValueError("invalid selected Linux configuration for the zero-delay comparison")
        linux.extend(["--cli", config[0], "--scheduler", config[1], "--interpreter", config[2]])
    ordered = [("gateway", gw), ("linux", linux)]
    if getattr(args, "linux_first", False) or (not getattr(args, "gateway_first", False) and args.pair % 2 == 0):
        ordered.reverse()
    steps = []
    arm_windows = {}

    def invoke(side, command, flag):
        start = time.monotonic_ns()
        cpus = sorted(os.sched_getaffinity(0))
        log = root / f"{side}-{flag[2:]}.log"
        argv = [*command, flag]
        if side == "gateway" and flag == "--grade-only" and "--native-isolation" in argv:
            argv.remove("--native-isolation")
        with log.open("wb") as stream:
            if not args.smoke and flag == "--collect-only":
                from experiments.e1_window import capture as timed_capture
                expected_vms = 1 if side == "gateway" or config else 8
                rc, arm_windows[side] = timed_capture(
                    argv, env, stream, ROOT, root / side, side, expected_vms)
            elif (flag == "--grade-only" and getattr(args, "rebuttal_slot", None)
                  and env.get("REBUTTAL_CHECKER_IMAGE")):
                from .terminalbench import CACHE
                argv = [sys.executable, "-B", str(ROOT / "tests/campaigns/rebuttal/checker_vm.py"),
                           "--image", env["REBUTTAL_CHECKER_IMAGE"], "--arm", str(root / side),
                           "--capture-dir", str(root / side), "--kernel-sha", digest_file(args.kernel),
                           "--bundle-sha", args.sha256, "--bundle", str(args.bundle), "--cache", str(CACHE),
                           "--width", str(args.width), "--timeout", str(arm_timeout)]
                if side == "linux":
                    argv.extend(["--series", args.delay])
                if args.tool_volume:
                    argv.extend(["--volume", str(args.tool_volume)])
                from campaigns.rebuttal.slots import grade_fds
                rc = subprocess.call(argv, cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT,
                                     pass_fds=grade_fds(env))
            elif flag == "--grade-only" and getattr(args, "rebuttal_slot", None):
                from campaigns.rebuttal.slots import grade_lease
                with grade_lease():
                    rc = subprocess.call(argv, cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT)
            else:
                rc = subprocess.call(argv, cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT)
        steps.append(dict(side=side, phase=flag[2:], cpus=cpus, started_ns=start, ended_ns=time.monotonic_ns(),
                          rc=rc, command=argv))
        save(root / "steps.json", steps)
        return rc

    if phase == "grade":
        steps = json.loads((root / "steps.json").read_bytes())
        measured = [step for step in steps if step["phase"] == "collect-only"]
        if [step["side"] for step in measured] != [side for side, _ in ordered]:
            raise ValueError("sealed E1 arms differ from the registered order")
        capture = [step["rc"] for step in measured]
        if not (root / "timing.json").is_file() or any(capture):
            return 1
    else:
        mode = "smoke" if args.smoke else "formal"
        before = snapshot(root)
        started = time.monotonic_ns()
        latest_start = getattr(args, "latest_start", None)
        admission = root / "timing-admission.json"
        try:
            with ExitStack() as locks:
                if slot := getattr(args, "rebuttal_slot", None):
                    from campaigns.rebuttal.slots import capture_lease, owns_capture, pinned, timing_cpus
                    if not owns_capture(slot):
                        env.update(locks.enter_context(capture_lease(slot)))
                    locks.enter_context(pinned(timing_cpus(slot)))
                else:
                    locks.enter_context(reserve(mode, args.cpu_group, latest_start=latest_start))
                acquired = time.monotonic_ns()
                if latest_start is not None:
                    decided_at = time.time()
                    if decided_at > latest_start:
                        raise TimingWindowExpired(args.cpu_group)
                    save(admission, dict(admitted=True, latest_start=latest_start,
                                         cpu_group=args.cpu_group, decided_at=decided_at))
                capture = [invoke(side, cmd, "--collect-only") for side, cmd in ordered]
        except TimingWindowExpired:
            save(admission, dict(admitted=False, latest_start=latest_start,
                                 cpu_group=args.cpu_group, decided_at=time.time()))
            return os.EX_TEMPFAIL
        released = time.monotonic_ns()
        save(root / "timing.json", dict(before=before, after=snapshot(root), wait_ns=acquired-started,
                                        arm_windows=arm_windows, capture_ns=released-acquired, timing_lock_ns=0 if args.smoke else released-acquired))
        if phase == "capture":
            return int(any(capture) or not (root/"gateway/capture.json").is_file()
                       or not (root/"linux/series.json").is_file())
        if getattr(args, "rebuttal_slot", None):
            env.pop("REBUTTAL_CAPTURE_OWNER", None)
            env.pop("AGENT_OS_VM_RESERVED", None)
    # Even a short wire trace can contain complete submissions worth grading.
    graded = [invoke(side, cmd, "--grade-only") for side, cmd in ordered
              if (root / side / ("capture.json" if side == "gateway" else "series.json")).is_file()]
    if clocks:
        observed = linux_clocks(root / "linux")
        policy = "Q618" if arm_timeout == BATCH_SECONDS else "explicit-arm-timeout"
        if "replay_budget" in pack:
            policy = "registered-task-budget"
        save(root / "time-limits.json", dict(policy=policy, checker_timeout_s=arm_timeout,
                                             effective_session_s=None, gateway=dict(batch_s=capture_timeout, session_s=None),
                                             linux_trial_timeout_argument_s=capture_timeout, linux=observed))
        if len(observed) != (1 if config else 8) or any(
                (row["batch_s"], row["session_s"]) != (BATCH_SECONDS, capture_timeout) for row in observed):
            return 1
    # Keep the two checker exits in steps.json. A private VM timeout
    # cannot be interpreted as a negative original answer.
    if phase == "grade" and 124 in graded:
        return 124
    if any(capture) or len(graded) != 2 or any(graded):
        return 1
    memory = pair_memory(root, memory_mib, 1 if config else 8)
    trial = json.loads((root / "gateway/trial.json").read_bytes())
    if reason := trial.get("timing_unavailable"):
        print(f"Both arms were graded. Pair timing is unavailable ({reason}).", file=sys.stderr)
        return 1
    if getattr(args, "rebuttal_slot", None) and args.width == 128:
        from experiments.e1_policy import CURRENT, gateway_cohort
        cohort = gateway_cohort(args.width, trial, {})
        save(root / "boot-policy.json", dict(comparison_cohort=cohort,
             model_in_flight=trial.get("model_in_flight"), guest_memory_mib=trial.get("guest_memory_mib")))
        if cohort != CURRENT:
            raise ValueError(f"128-lane capture requires {CURRENT}, observed {cohort}")
    save(root/"pair.json", graded_pair(root, args, pack, memory, config))
    return 0


def graded_pair(root, args, pack, memory, config, *, save_reports=True):
    """Use the same acceptance rule for a live exit and a read-only replay."""
    metrics = compare(root/"gateway", root/"linux", args.width, save_reports=save_reports,
                      phase_profile=getattr(args, "phase_profile", False))
    observed = {(r["cli"], r["scheduler"], r["interpreter"]) for r in metrics}
    if config and (len(metrics) != 1 or observed != {tuple(config)}):
        raise ValueError("measurement differs from selected uniform winner")
    expected = set(product(("codex", "claude"), ("off", "on"), ("default", "resident")))
    if not config and (len(metrics) != 8 or observed != expected):
        raise ValueError("expected all eight Linux CLI configurations")
    if not all(r["task"] == pack["task"] and r["source"] == pack["provider_source"]
               and r["width"] == args.width and r["bundle_sha256"] == args.sha256
               and r["delay"] == args.delay for r in metrics):
        raise ValueError("graded metrics differ from the requested E1 input")
    return dict(comparison=CONTRACT, task=pack["task"], source=pack["provider_source"],
                mode=args.mode, pair=args.pair, guest_memory=memory, metrics=metrics)


def pair_memory(root, requested, configurations):
    """Check the running gateway VM and each Linux VM launch before comparing the arms."""
    gateway = json.loads((root / "gateway/process/vcpu-window.json").read_bytes())
    linux = json.loads((root / "linux/round-1/guest/environment.json").read_bytes())
    launched = {}
    for cell in linux["cells"]:
        command = cell["command"]
        size = int(command[command.index("--memory-mib") + 1])
        if cell["name"] in launched:
            raise ValueError("duplicate Linux memory receipt for " + cell["name"])
        launched[cell["name"]] = size
    if (gateway.get("guest_memory_mib") != requested or linux.get("guest_memory_mib") != requested
            or len(launched) != configurations or any(size != requested for size in launched.values())):
        raise ValueError(f"paired guest RAM differs: requested {requested} MiB, "
                         f"wAgent {gateway.get('guest_memory_mib')}, "
                         f"Linux {linux.get('guest_memory_mib')}, launches {launched}")
    return dict(requested_mib=requested, wagent_mib=gateway["guest_memory_mib"], linux_mib=launched)


def arguments(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--phase", choices=("all", "capture", "grade"), default="all")
    p.add_argument("--bundle", type=Path, required=True)
    p.add_argument("--e1-clocks", action="store_true", help="use the E1 batch deadline and observe session times")
    p.add_argument("--phase-profile", action="store_true", help="split the observed gateway window using logical model timestamps")
    p.add_argument("--arm-timeout", type=int, metavar="SECONDS",
                   help="E1 arm time limit (default: 900 seconds for 128-lane D77, otherwise 7200)")
    p.add_argument("--latest-start", type=float, help="latest Unix time when the complete pair can acquire its timing group")
    p.add_argument("--task-vm", action="store_true", help="also exercise the Q553 guest in a smoke pair")
    p.add_argument("--sha256", required=True)
    p.add_argument("--kernel", type=Path, required=True)
    p.add_argument("--width", type=int, choices=(1,16,128), required=True)
    p.add_argument("--guest-memory-mib", type=int, default=PAIRED_MEMORY_MIB,
                   help="memory for each sequential wAgent and Linux guest (default 32768 MiB)")
    p.add_argument("--pair", type=int, required=True)
    p.add_argument("--delay", choices=("none","uniform","recorded"), required=True)
    p.add_argument("--native-tools", action="store_true")
    p.add_argument("--mode", choices=("A","B"), required=True)
    p.add_argument("--tool-volume", type=Path)
    p.add_argument("--boot-toolbox-receipt", type=Path,
                   help="reuse the gateway boot files from the selected original run")
    p.add_argument("--separate-shell-deadlines", action=argparse.BooleanOptionalAction, default=None,
                   help="separate foreground wait and job lifetime on both arms (default for new pairs)")
    host = p.add_mutually_exclusive_group(required=True)
    host.add_argument("--cpu-group", choices=TERMINAL_GROUPS)
    host.add_argument("--rebuttal-slot", choices=("0","1","physical"), help="D84 gpusrv62 timing slot")
    p.add_argument("--d77-registration", type=Path, help="capture registered D77 arms without grading")
    p.add_argument("--d77-arm-set", choices=ARM_SETS, default="all",
                   help="collect all, primary or figure 8 arms, or append missing default or secondary Linux arms")
    p.add_argument("--linux-configuration", nargs=3, metavar=("CLI", "SCHEDULER", "INTERPRETER"))
    order = p.add_mutually_exclusive_group()
    order.add_argument("--linux-first", action="store_true")
    order.add_argument("--gateway-first", action="store_true")
    p.add_argument("--smoke", action="store_true")
    p.add_argument("--out", type=Path, required=True)
    return p.parse_args(argv)


if __name__ == "__main__":
    raise SystemExit(run(arguments()))
