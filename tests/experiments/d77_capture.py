"""Collect the registered D77 arms. Each VM releases its own lease at the workload end receipt."""
from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
import time

import psutil

from benchmarks.core import ROOT
from joint.cpu_groups import E1_CPU_GROUPS, measured_group
from joint.host import TimingWindowExpired, reserve
from joint.images import save
from .e1_replay import CONFIGS, admission_for, arm, read
from .e1_window import capture


ARM_SETS = ("all", "primary", "secondary", "default", "figure8")
SUPPLEMENTS = ("secondary", "default")


def capture_phase(arm_set, root):
    if arm_set == "figure8" and (root / "timing.json").is_file():
        return "default"
    return arm_set


def linux_configs(configs, arm_set):
    if arm_set == "all":
        return configs
    if arm_set == "primary":
        return configs[:2]
    if arm_set == "secondary":
        return configs[2:]
    if arm_set not in ("default", "figure8"):
        raise ValueError(f"unknown D77 arm set {arm_set}")
    if any(tuple(c[1:]) != ("off", "resident") for c in configs[:2]):
        raise ValueError("figure 8 requires scheduler-off resident primary configurations")
    defaults = [c for c in configs if tuple(c[1:]) == ("off", "default")]
    return configs[:2] + defaults if arm_set == "figure8" else defaults


def has_primary(timing, registration_sha, primary_configs):
    labels = {"gateway", *("-".join(config) for config in primary_configs)}
    return (timing.get("decision") == "D77" and timing.get("registration_sha256") == registration_sha
            and labels.issubset(timing.get("arm_windows", {})))


def default_cpu_group(attempt, timing, primary_configs, pair):
    original = timing.get("pair_input")
    if original is None:
        # Older all-arm timings identify the pair through the original admission.
        admission = admission_for(attempt)
        if admission.get("registration_sha256") == timing["registration_sha256"]:
            original = admission.get("pair")
    fields = ("task", "mode", "pair", "width", "delay", "bundle_sha256")
    if not original or any(str(original.get(k)) != str(pair[k]) for k in fields):
        raise ValueError("default capture requires the same registered pair input")
    width = int(pair["width"])
    labels = ["gateway", *map("-".join, primary_configs)]
    groups = {measured_group(timing["arm_windows"][arm], width) for arm in labels}
    if len(groups) != 1 or not groups.issubset(E1_CPU_GROUPS[width]):
        raise ValueError("default capture requires a common measured CPU group for the three primary arms")
    return groups.pop()


def boundary(folder, side):
    paths = ([folder/"process/vcpu-window.json"] if side == "gateway" else
             folder.glob("round-1/guest/cells/*/*/vcpu-window.json"))
    for path in paths:
        try:
            data = read(path)
        except (FileNotFoundError, json.JSONDecodeError):
            continue
        end = data.get("end", {}).get("qemu", {})
        if end and all(type(end.get(k)) is int for k in ("user_ticks","system_ticks")):
            return dict(file=str(path.relative_to(folder)), user_ns=end["user_ticks"]*10**9//data["host_tick_hz"],
                        system_ns=end["system_ticks"]*10**9//data["host_tick_hz"])
    return None


def move_to_housekeeping(parent, cpus):
    # Move ancestors first so their subsequently spawned post-processing workers inherit the mask.
    try:
        descendants = parent.children(recursive=True)
    except psutil.NoSuchProcess:
        return
    for proc in [parent, *descendants]:
        try:
            for thread in proc.threads():
                try:
                    os.sched_setaffinity(thread.id,cpus)
                except ProcessLookupError:
                    pass
        except psutil.NoSuchProcess:
            pass


def run(args, root, gw, linux, env, pack, *, arm_timeout_s):
    with (root / "timing.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return collect(args, root, gw, linux, env, pack, arm_timeout_s=arm_timeout_s)


def collect(args, root, gw, linux, env, pack, *, arm_timeout_s):
    arm_set = capture_phase(getattr(args, "d77_arm_set", "all"), root)
    if arm_set not in ARM_SETS:
        raise ValueError(f"unknown D77 arm set {arm_set}")
    if arm_set != "all" and args.cpu_group not in E1_CPU_GROUPS[args.width]:
        raise ValueError(f"invalid E1 CPU group {args.cpu_group} for width {args.width}")
    registration_bytes = args.d77_registration.read_bytes()
    reg = json.loads(registration_bytes)
    if reg["decision"] != "D77":
        raise ValueError("expected a frozen D77 registration")
    configs = [tuple(c) for c in reg["configuration_order"]]
    if (len(configs) != 8 or set(configs) != set(CONFIGS) or configs[:2] !=
            [tuple(c) for c in reg["primary_configurations"]] or {c[0] for c in configs[:2]} != {"codex","claude"}):
        raise ValueError("invalid order of registered D77 configurations")
    registered = {(r["task"],r["mode"]):r for r in reg["inputs"]}
    item = registered.get((pack["task"], args.mode))
    if not item or item["sha256"] != args.sha256:
        raise ValueError("capture differs from the D77 input")
    env = dict(env, AGENT_OS_D77_SCRIPT_SHA256=item["script_sha256"])
    cutoff = min(reg["latest_start"], args.latest_start or reg["latest_start"])
    receipt = dict(decision="D77", arm_timeout_s=arm_timeout_s, registration_sha256=hashlib.sha256(registration_bytes).hexdigest(),
                   latest_start=cutoff, **{k: reg[k] for k in ("window_decision", "admission_window_sha256",
                                                               "snapshot_at", "deadline") if k in reg})
    timing_file = root/"timing.json"
    if arm_set != "all":
        pair_input = dict(task=pack["task"], mode=args.mode, pair=args.pair, width=args.width, delay=args.delay,
                          bundle_sha256=args.sha256)
    if arm_set in SUPPLEMENTS:
        previous = read(timing_file)
        if (not has_primary(previous, receipt["registration_sha256"], configs[:2])
                or any(previous.get("pair_input", pair_input).get(k) != v for k, v in pair_input.items())):
            raise ValueError(f"{arm_set} capture requires the three primary arms from the same registration and pair")
        if arm_set == "default" and args.cpu_group != default_cpu_group(root, previous, configs[:2], pair_input):
            raise ValueError("default capture must use the primary CPU group")
        receipt = previous
    else:
        if timing_file.exists():
            raise ValueError("a fresh D77 capture requires an unused attempt")
        receipt.update(steps=[], arm_windows={})
    if arm_set != "all":
        receipt["pair_input"] = pair_input
    windows = receipt["arm_windows"]
    steps = {step["arm"]: step for step in receipt["steps"]}
    housekeeping = set(os.sched_getaffinity(0))
    if not housekeeping or housekeeping - {8,9}:
        raise ValueError("D77 collector must return to the functional CPUs")
    ordered = []
    for config in linux_configs(configs, arm_set):
        cli, scheduler, interpreter = config
        label = "-".join(config)
        folder = root/("linux-"+label)
        command = list(linux)
        command[command.index("--out")+1] = str(folder)
        ordered.append((label,"linux",folder,command+["--cli",cli,"--scheduler",scheduler,"--interpreter",interpreter],config))
    if arm_set not in SUPPLEMENTS:
        ordered.insert(1 if args.linux_first else 0, ("gateway","gateway",root/"gateway",gw,None))
    elif all(label in windows for label, *_ in ordered):
        return 0
    for label, side, folder, command, config in ordered:
        if label in windows:
            continue
        if time.time() >= cutoff:
            steps[label] = dict(arm=label, status="unmeasured", reason="admission closed")
            continue
        if arm_set in SUPPLEMENTS and folder.exists():
            # Recover the VM receipt if collection stopped before the timing window was recorded.
            observed = arm(folder, side, pack["task"], args.width, args.delay, config)
            if observed["has_data"]:
                steps[label] = dict(arm=label, status="incomplete", reason="existing measurement without D71 window")
                continue
            folder.rename(folder.with_name(folder.name + "-unmeasured-" + str(time.time_ns())))
        try:
            with ExitStack() as lease, (root/(label+"-collect.log")).open("ab") as log:
                lease.enter_context(reserve("formal",args.cpu_group,latest_start=cutoff))
                start = time.time_ns()
                if start >= int(cutoff * 1_000_000_000):
                    raise TimingWindowExpired(args.cpu_group)
                def end_window(parent):
                    evidence = boundary(folder,side)
                    if evidence:
                        move_to_housekeeping(parent,housekeeping)
                    return evidence
                rc, window = capture([*command,"--collect-only"],env,log,ROOT,folder,side,1,
                                     end_window=end_window, release=lease.close)
            windows[label] = dict(window, cpu_group=args.cpu_group, arm_timeout_s=arm_timeout_s)
            steps[label] = dict(arm=label, phase="collect-only", returncode=rc, started_ns=start,
                              released_ns=window["released_ns"], closed_ns=time.time_ns(),
                              postprocess_cpus=sorted(os.sched_getaffinity(0)))
        except TimingWindowExpired:
            steps[label] = dict(arm=label,status="unmeasured",reason="admission closed")
        save(timing_file, dict(receipt, steps=list(steps.values())))
    save(timing_file, dict(receipt, steps=list(steps.values())))
    if arm_set != "all" and any(label not in windows for label, *_ in ordered):
        return os.EX_TEMPFAIL
    return 0 if windows else os.EX_TEMPFAIL
