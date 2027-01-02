"""Register and run single-release measurements on gpusrv62."""
import argparse
import csv
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time

from repro import ROOT as SUITE_ROOT, digest_file, read, save, timing_issues
from freeze import cell_identity, identify
from campaigns.rebuttal.quality_check import image_identity, pair_evidence
from campaigns.rebuttal import waiting_memory
from benchmarks.core import measurement_gap
from schedule import (EXPERIMENTS, distinct_jobs, qualified_points, quality_roster,
                      require_native_arms, required_inputs, schedule, terminal_cell)
from model_pair import DEFAULT_CELL_TIMEOUT, replay_pair_result
from slots import HELPERS, capture_lease, pinned, timing_cpus
from worker_scratch import workspace
from phases import collection, grading_queue, seal
from progress import monitored

RESULTS = Path("/data/agent-os-results")
ROOT = Path(__file__).resolve().parents[3]


def source_revision(root):
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=root):
        raise ValueError(f"adapter checkout must be clean: {root}")
    return revision


def main(a):
    if socket.gethostname().split(".")[0] != "gpusrv62":
        raise ValueError("deploy the campaign on gpusrv62")
    if a.run_id in ("", ".", "..") or Path(a.run_id).name != a.run_id:
        raise ValueError("run-id must be one directory name")
    replay = getattr(a, "replay_only", False)
    if replay and (not a.experiment or "E2" in a.experiment or a.profile_suite):
        raise ValueError("replay-only requires an explicit recorded or mechanism experiment")
    required = required_inputs(a)
    missing = sorted("--" + name.replace("_", "-") for name in required if not getattr(a, name))
    if missing:
        raise ValueError("the selected measurements require " + ", ".join(missing))
    os.sched_setaffinity(0, HELPERS)
    manifest = a.kernel_build or a.kernel.with_name("kernel-build.json")
    build = identify(a.kernel, a.probe_kernel, manifest, native_tools=a.native_tools)
    revision = source_revision(ROOT)
    if build.get("execution") == "native-tools" and build["kernel_commit"] != revision:
        raise ValueError("native kernel and capture adapter differ")
    out = RESULTS / a.run_id
    a.budget_ledger = a.budget_ledger or out / "e2-budget.sqlite"
    identity = dict(**build, kernel_build_sha256=digest_file(manifest), adapter_commit=revision,
                    checker_image_sha256=image_identity(a.checker_image) if a.checker_image else None,
                    inventory_sha256=digest_file(a.inventory) if a.inventory else None,
                    publication_sha256=digest_file(a.publication / "manifest.json") if a.publication else None)
    if SUITE_ROOT != ROOT:
        identity["suite_commit"] = source_revision(SUITE_ROOT)
    a.deployment = hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()
    points = qualified_points(a, required)
    jobs = [(e,k,[(s,list(map(str,cmd))) for s,cmd in arms])
            for e,k,arms in schedule(a, points, identity=identity)]
    jobs, aliases = distinct_jobs(jobs)
    out.mkdir(mode=0o700, exist_ok=False)
    shutil.copyfile(manifest, out / "kernel-build.json")
    reg = dict(**identity, phase_protocol=1, clock_protocol=1, elf_sha256=build["stock_elf_sha256"], deployment=a.deployment,
               measurement_aliases=aliases,
               image_roles={f"{e}/{k}": cell_identity(build, e, k)["image_role"] for e,k,_ in jobs},
               host=socket.gethostname(), slot=a.slot, timing_reservation={"slot": "exclusive", "vm": "shared"},
               cpus=list(timing_cpus(a.slot)), helper_cpus=list(HELPERS), smoke=a.smoke,
               jobs=jobs, timeout_s=a.timeout, no_progress_s=a.idle_timeout)
    if replay:
        reg["replay_only"] = True
    waiting = waiting_memory.registration(jobs)
    if waiting:
        reg['waiting_memory'] = waiting
    if a.cell is not None:
        reg["selected_cell"] = f"{a.experiment[0]}/{a.cell}"
    if getattr(a, "profile_suite", False):
        reg["profile_suite"] = "C+"
    save(out / "registration.json", reg)
    if a.plan:
        return 0
    if not a.smoke and any(e == "E2" for e,_,_ in jobs):
        from q1.record_budget import RecordingBudget
        from q1.quality_campaign import register
        tasks = quality_roster({point[0] for point in points}, a.smoke)
        RecordingBudget(a.budget_ledger, tasks[0])
        register(a.budget_ledger,a.deployment,tasks)
    ok = True
    assets = {name: str(getattr(a, name)) if getattr(a, name) else None for name in
              ("kernel", "probe_kernel", "cache", "checker_image", "toolbox", "budget_ledger")}
    with workspace("agent-os-campaign-") as work:
        home = prepare_home(work, a.cache)
        queue = nullcontext((None, ())) if replay else grading_queue(a.capture_only)
        with queue as (submit, scores):
            for exp, key, arms in jobs:
                group = work / exp / key
                group.mkdir(parents=True)
                if any("{trace-plan}" in command for _, command in arms):
                    prepare_trace_plan(group, dict(arms)["guest"])
                dest = out / exp / key
                plan = dict(kind="campaign", experiment=exp, key=key, arms=arms, sides=[s for s,_ in arms],
                            assets=assets, identity=identity, slot=a.slot, smoke=a.smoke, timeout=a.timeout,
                            idle_timeout=a.idle_timeout, registration_sha256=digest_file(out / "registration.json"))
                if replay:
                    plan["replay_only"] = True
                phased = bool(arms) and (terminal_cell(exp, key) or exp == "E2")
                with (collection(dest, a.slot) if phased else capture_lease(a.slot)) as lease_env:
                    started = time.monotonic_ns()
                    passed = execute_cell(a, group, plan, home, work, "capture" if phased else "all", lease_env)
                    finished = time.monotonic_ns()
                    save(group / "timing-window.json", dict(started_ns=started, finished_ns=finished,
                         boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                         slot=a.slot, cpus=list(timing_cpus(a.slot)), pid=os.getpid()))
                    if phased:
                        seal(dest, group, plan, passed)
                if phased:
                    if passed and not replay:
                        submit(dest)
                else:
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copytree(group, dest)
                print(exp, key, read(group / "result.json")["status"], flush=True)
                shutil.rmtree(group)
                ok &= passed
            ok &= all(future.result() for future in scores)
    return int(not ok)


def prepare_home(work, cache):
    from q1.terminalbench import COMMIT
    home = work / "home"
    (home / ".cache").mkdir(parents=True)
    if cache:
        pinned_cache = home / ".cache/agent-os/terminal-bench" / COMMIT
        pinned_cache.parent.mkdir(parents=True)
        pinned_cache.symlink_to(cache, target_is_directory=True)
    linux_cache = Path(os.environ.get("AGENT_OS_LINUX_CACHE", Path.home() / ".cache/agent-os-linux-ext"))
    if linux_cache.is_dir():
        (home / ".cache/agent-os-linux-ext").symlink_to(linux_cache.resolve(), target_is_directory=True)
    return home


def prepare_trace_plan(group, command):
    from q1.dependencies import compress_arrivals
    from q1.trace import convert, scale
    from q1_trace import write
    def option(name):
        return command[command.index(name)+1]
    size, rate = int(option("--size")), float(option("--arrival-scale"))
    template = convert(Path(option("--source")), min(100,size), int(option("--seed")), 100, 17,
                       window_min=int(option("--window-min")))
    trace = scale(template, size)
    write(group/"paired-trace.json", compress_arrivals(trace, rate) if rate != 1 else trace)


def verify_stream_pairs(data, argv, cell):
    """Bind each D68 guest observation to its registered probe and stream workload."""
    def values(command, flag):
        return [command[i + 1] for i, arg in enumerate(command) if arg == flag]

    reg = read(data / "registration.json")
    if reg["kernel_sha256"] != cell["elf_sha256"] or reg["source_revision"] != cell["kernel_commit"]:
        raise ValueError("D68 probe differs from registration")
    probe = argv[argv.index("--kernel") + 1]
    loads = argv[argv.index("--loads") + 1].split(",")
    pairs = int(argv[argv.index("--pairs") + 1])
    data = data.resolve()
    expected = {f"stream-{load}x-p{i}" for load in loads for i in range(1, pairs + 1)}
    for pair in reg["schedule"]:
        name = pair["directory"]
        if name not in expected or pair["engine"] != "stream" or sorted(pair["order"]) != ["off", "on"]:
            raise ValueError("unexpected D68 pair")
        expected.remove(name)
        plan = data / name / "input.json"
        if digest_file(plan) != pair["input_sha256"]:
            raise ValueError("changed D68 workload")
        for arm in pair["order"]:
            folder = plan.parent / arm
            command = read(folder / "command.json")
            if (values(command, "--file") != [f"d68.json={plan}"] or "--tool-volume" in command
                    or values(command, "--kernel") != [probe] or values(command, "--accel") != ["kvm"]
                    or read(folder / "guest.json")["engine"] != "stream"):
                raise ValueError(f"{name}/{arm}: unverified native stream execution")
    if expected:
        raise ValueError("missing D68 pair")


def execute_cell(a, group, plan, home, work, phase, lease_env):
    identity = plan["identity"]
    exp, key, arms = plan["experiment"], plan["key"], plan["arms"]
    # Grade reopens a sealed plan in another process. Capture uses the
    # schedule validated at registration, without re-interpreting its argv.
    native_grade = (phase == "grade" and identity.get("execution") == "native-tools"
                    and terminal_cell(exp, key))
    if native_grade:
        require_native_arms(exp, key, arms)
    grade_deadline = time.monotonic() + a.timeout if exp == "E6" and phase == "grade" else None
    python_paths = dict.fromkeys([ROOT / "tests", SUITE_ROOT / "tests", SUITE_ROOT / "tests/campaigns/rebuttal"])
    launcher = Path(__file__).with_name("launch.py")
    if not launcher.is_file():
        launcher = SUITE_ROOT / "tests/campaigns/rebuttal/launch.py"
    receipts = []
    cell = cell_identity(identity, exp, key)
    selected = a.probe_kernel if cell["image_role"] == "probe" else a.kernel
    for side,cmd in arms:
        if cell["elf_sha256"] and digest_file(selected) != cell["elf_sha256"]:
            raise ValueError(f"{exp}/{key}: registered ELF changed")
        folder = group / side
        folder.mkdir(exist_ok=phase == "grade")
        data = folder / "data"
        if native_grade:
            from q1.native_launch import read_capture
            read_capture(data / "gateway" if exp == "E1" else data, native=True, elf=cell["elf_sha256"])
        argv = [str(data) if arg=="{output}" else arg for arg in cmd]
        trace_plan = group/"paired-trace.json"
        if exp == "E3" and trace_plan.is_file():
            if side == "guest":
                source = argv.index("--source")
                argv[source:source+2] = ["--trace", str(trace_plan)]
                rate = argv.index("--arrival-scale")
                del argv[rate:rate+2]
            else:
                argv[argv.index("{trace-plan}")] = str(trace_plan)
        if "{output}" not in cmd:
            argv += ["--out", str(data)]
        env = dict(os.environ, HOME=str(home), XDG_CACHE_HOME=str(home / ".cache"), PYTHONDONTWRITEBYTECODE="1",
                   PYTHONPATH=os.pathsep.join(map(str, python_paths)), TMPDIR=str(work),
                   AGENT_OS_KERNEL=str(selected), REBUTTAL_SLOT=a.slot, REBUTTAL_ARM=str(folder),
                   REBUTTAL_CPUS=",".join(map(str,timing_cpus(a.slot))),
                   AGENT_OS_TEST_QEMU_RUNNER=str(launcher.resolve()))
        if a.checker_image:
            env["REBUTTAL_CHECKER_IMAGE"] = str(a.checker_image)
            env["REBUTTAL_CHECKER_SHA256"] = identity["checker_image_sha256"]
        if a.toolbox:
            env["AGENT_OS_LINUX_TOOLS"] = str(a.toolbox)
        previous = read(folder / "receipt.json") if phase == "grade" else {}
        if phase in ("capture", "grade") and exp == "E6":
            separator = argv.index("--")
            options = ["--phase", phase]
            if grade_deadline is not None and a.checker_image and not any(
                    arg.partition("=")[0] == "--checker-timeout" for arg in argv[:separator]):
                options.extend(["--checker-timeout", str(a.timeout)])
            argv[separator:separator] = options
        if phase in ("capture", "grade") and exp == "E1":
            argv += ["--phase", phase]
        env.update(lease_env)
        env["REBUTTAL_PHASE"] = phase
        start = time.monotonic_ns()
        reason = None
        with (nullcontext() if phase == "grade" or exp in ("E1","E2") else pinned(timing_cpus(a.slot))):
            if phase == "grade" and exp == "E2":
                from campaigns.rebuttal.quality_check import score_submission
                from types import SimpleNamespace
                def option(name):
                    return cmd[cmd.index(name) + 1]
                options = SimpleNamespace(checker_image=a.checker_image, kernel=selected,
                        bundle=Path(option("--bundle")), sha256=option("--sha256"), cache=a.cache,
                        tool_volume=Path(option("--tool-volume")) if "--tool-volume" in cmd else None,
                        timeout=a.timeout)
                code = int(not score_submission(data, options, a.smoke))
            else:
                idle, limit = a.idle_timeout, a.timeout + 180
                if grade_deadline is not None:
                    # A checker can run silently until it publishes the guest's exit status.
                    idle = limit = grade_deadline - time.monotonic()
                    env["REBUTTAL_GRADE_DEADLINE_NS"] = str(int(grade_deadline * 1_000_000_000))
                if limit > 0:
                    code = monitored(argv, folder, "grade" if phase == "grade" else "run", env, ROOT, idle, limit)
                else:
                    code, reason = 124, "cell grading deadline elapsed before checker launch"
        files = {str(p.relative_to(folder)):digest_file(p) for p in data.rglob("*")
                 if p.is_file() and p.suffix in (".json",".csv")}
        if "--cpu-profile" in argv and code == 0 and not list(data.rglob("cpu-profile.json")):
            code, reason = 1, "guest trace produced no kernel CPU profile"
        if code == 0 and exp == "E4" and side == "graph-pair" and cell.get("execution") == "native-tools":
            try:
                verify_stream_pairs(data, argv, cell)
            except (OSError, ValueError, KeyError, TypeError, IndexError) as exc:
                code, reason = 1, f"D68 evidence: {exc}"
        if "--require-complete" in argv:
            reports = list(data.glob("*/run.json"))
            reason = "expected one benchmark report"
            if len(reports) == 1:
                report = read(reports[0])
                reason = measurement_gap(report.get("points"), int(argv[argv.index("--repeat") + 1]))
                if report.get("kernel_sha256") != cell["elf_sha256"]:
                    reason = "benchmark report ELF differs from registration"
        if exp == "E3" and trace_plan.is_file() and side == "guest" and code == 0:
            trials = [t for file in data.glob("*/run.json") for t in read(file).get("trials",[]) if not t.get("warmup")]
            if not trials or {t.get("workload_sha256") for t in trials} != {digest_file(trace_plan)}:
                code, reason = 1, "guest observations differ from the registered trace input"
        receipt = dict(experiment=exp, key=key, side=side, **identity, command=argv,
            image_role=cell["image_role"], elf_sha256=cell["elf_sha256"], collector_error=reason,
            elapsed_ns=time.monotonic_ns()-start, exit_code=code, evidence=files,
            status="complete" if code==0 and files and not reason else "failed")
        for name in ("deployment.json", "guest-tree.json", "placement.json", "load.json", "host-span.json"):
            source = folder / name
            if source.is_file():
                files[name] = digest_file(source)
        if (folder / "deployment.json").is_file():
            receipt["deployment_type"] = read(folder / "deployment.json")["deployment"]
            guest = read(folder / "guest-tree.json") if (folder / "guest-tree.json").is_file() else {}
            receipt["guest_tree"] = {k:guest.get(k) for k in ("peak_tree_rss_bytes", "peak_tree_pss_bytes", "tree_cpu_ns", "cpu_stat")}
            receipt["qemu_window"] = read(folder / "load.json")
            if guest.get("exit_code") and receipt["deployment_type"] == waiting_memory.DEPLOYMENT:
                for name in ("serial.log", "data/linux.log"):
                    if (folder / name).is_file():
                        files[name] = digest_file(folder / name)
        if exp == "E3" and trace_plan.is_file():
            receipt["trace_plan_sha256"] = digest_file(trace_plan)
        if phase == "capture":
            receipt["capture_exit_code"] = code
            if receipt["status"] == "complete":
                receipt["status"] = "captured"
        if phase == "grade":
            # The watchdog writes beside data/. Bind partial checks to the
            # exact score attempt without changing the timeout or its verdict.
            for name in ("grade-stall.json", "grade-partial-checks.zip"):
                if (folder / name).is_file():
                    files[name] = digest_file(folder / name)
            receipt.update(capture_exit_code=previous["exit_code"], capture_command=previous["command"],
                           grading_ns=receipt["elapsed_ns"], elapsed_ns=previous["elapsed_ns"])
            if previous["status"] != "captured":
                receipt["status"] = "failed"
        if (folder / "grading-resource.json").is_file():
            files["grading-resource.json"] = digest_file(folder / "grading-resource.json")
        save(folder / "receipt.json", receipt)
        receipts.append(receipt)
    if plan.get("replay_only"):
        # These are collector exits. The per-lane execution reports can contain
        # timeouts even on rc=0, or complete traces despite a diagnostic exit.
        ok = bool(receipts) and all(r["exit_code"] == 0 for r in receipts)
        save(group / "result.json", dict(status="recorded" if ok else "collector-error",
                                         key=key, experiment=exp, replay_only=True, **cell))
        return ok
    if phase == "capture":
        captured = bool(receipts) and all(r["status"] == "captured" for r in receipts)
        save(group / "result.json", dict(status="awaiting-grade" if captured else "capture-failed",
                                         key=key, experiment=exp, **cell))
        return captured
    status = "complete" if receipts and all(r["status"]=="complete" for r in receipts) else (
             "missing-mode-input" if not receipts else "failed")
    pair = {}
    issues = timing_issues(group, exp, arms, timing_cpus(a.slot))
    if issues:
        pair["timing_issues"] = issues
        if status == "complete":
            status = "timing-ineligible"
    if exp == "E2" and status == "complete":
        try:
            pair["quality"] = pair_evidence(group, key, arms, identity["checker_image_sha256"],
                                            a.smoke, a.budget_ledger)
        except (KeyError, ValueError, OSError) as exc:
            status = "failed"
            pair["reason"] = str(exc)
    if exp == "E6" and key.startswith(("model-io-", "native-")) and status == "complete":
        status, pair = replay_pair_result(group, key, arms, cell["elf_sha256"], timing_cpus(a.slot))
    if exp == "E6" and key in ("context", "original-trace-ablation") and status == "complete":
        trials = []
        for table in group.glob("*/data/*/trials.csv"):
            with table.open(newline="") as stream:
                trials.extend(csv.DictReader(stream))
        if not trials or any(row.get("switch_verified", "").lower() == "false"
                             or row.get("reason") == "trace counters did not demonstrate the disabled path"
                             for row in trials):
            status = "switch-unverified"
    if status == "complete" and exp in ("E3", "E4", "E5", "E6"):
        from campaigns.rebuttal.observed_work import review
        observed = review(group, exp, key, arms, list(timing_cpus(a.slot)), {"status": status})
        if observed and observed[0] != "complete":
            status, pair["reason"] = observed[:2]
    save(group / "result.json",dict(status=status, key=key, experiment=exp, **cell, **pair))
    return status == "complete" or (phase == "grade" and status == "timing-ineligible")


def parse_args(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--run-id", required=True)
    for name in ("kernel","probe-kernel","kernel-build","inventory","publication","cache","toolbox","model-config","budget-ledger","checker-image"):
        p.add_argument("--" + name, type=Path, required=name in ("kernel","probe-kernel"))
    p.add_argument("--slot", choices=("0","1","physical"), default="0")
    p.add_argument("--timeout", type=int, default=DEFAULT_CELL_TIMEOUT,
                   help="registered time budget in seconds, shared by both E6 scoring arms")
    p.add_argument("--waiting-cli-timeout", type=int, help="per-CLI waiting limit in the Linux guest")
    p.add_argument("--idle-timeout", type=int, default=1800)
    p.add_argument("--experiment", choices=EXPERIMENTS, action="append")
    p.add_argument("--cell", help="run one registered key in the selected experiment")
    p.add_argument("--profile-suite", action="store_true", help="run the registered C+ E1/E3/E5/E6 profiling cells")
    p.add_argument("--smoke", action="store_true")
    p.add_argument("--native-tools", action="store_true", help="require native stock and probe images, preserve Linux reference arms")
    mode = p.add_mutually_exclusive_group()
    mode.add_argument("--replay-only", action="store_true", help="execute and record only, with grading disabled")
    mode.add_argument("--capture-only", action="store_true", help="seal grading inputs for score.py")
    p.add_argument("--plan", action="store_true")
    args = p.parse_args(argv)
    if min(args.timeout, args.idle_timeout) <= 0 or (args.waiting_cli_timeout is not None and args.waiting_cli_timeout <= 0):
        p.error("timeouts must be positive")
    for key, value in vars(args).items():
        if isinstance(value,Path):
            setattr(args,key,value.resolve())
    return args


if __name__ == "__main__":
    sys.exit(main(parse_args()))
