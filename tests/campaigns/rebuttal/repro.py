"""Read capture diagnostics and grade a sealed pair against its original checker."""
from contextlib import nullcontext
import json
import os
from pathlib import Path
import sys
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tests"))
from slots import grade_lease, timing_cpus
from progress import monitored
from benchmarks.artifacts import digest_file
from q1.clock_fields import compare_gateway_deliveries
from q1.replay_bundle import validate

def read(path):
    return json.loads(path.read_bytes())


def save(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def arm_load_windows(folder, experiment, command):
    if experiment == "E3":
        path = folder / "load.json"
    elif "baselines.e5" in command:
        path = folder / "data/load.json"
    elif experiment == "E5" and "--require-complete" in command:
        reports = list((folder / "data").glob("*/run.json"))
        points = read(reports[0]).get("points", []) if len(reports) == 1 else []
        return [t.get("quality", {}).get("d71", {}) for point in points for t in [*point.get("trials", []), *point.get("retries", [])]]
    else:
        return None
    return [read(path)] if path.is_file() else []


def load_issue(windows, cpus):
    if not windows or any(load.get("timing_cpus") != list(cpus) for load in windows):
        return "timing window unavailable for the registered CPUs"


def timing_issues(group, experiment, arms, cpus):
    """Check traced VMs, native probes, and the retained microbenchmark trials against their timed CPUs."""
    issues = {}
    for side, command in arms:
        folder = group / side
        windows = arm_load_windows(folder, experiment, command)
        if windows is None:
            continue
        # Some early native and VM receipts contain the actual CPU mask but no host telemetry.
        if not windows or any(not w.get("timing_cpus") for w in windows):
            observed = None
            if "baselines.e5" in command and (folder / "data/result.json").is_file():
                observed = read(folder / "data/result.json").get("cpu_affinity")
            elif (folder / "placement.json").is_file():
                observed = read(folder / "placement.json").get("assigned")
            if observed is not None:
                windows = [dict(w, timing_cpus=w.get("timing_cpus") or observed) for w in windows or [{}]]
        if problem := load_issue(windows, cpus):
            issues[side] = problem
    return issues


def diagnostics(folder, width):
    data = folder / "data"
    trial = read(data / "trial.json") if (data / "trial.json").exists() else {}
    captured = read(data / "capture.json") if (data / "capture.json").exists() else {}
    capture = trial or captured
    rows = capture.get("rows", [])
    lanes = {r["id"]: r for r in rows}
    if len(lanes) != len(rows) or set(lanes) - set(range(width)):
        raise ValueError("duplicate or unregistered lane")
    answers = [lanes.get(i, {}).get("answer_sha256") for i in range(width)]
    missing = [i for i, answer in enumerate(answers) if not answer]
    failed = [i for i, row in lanes.items() if trial and answers[i]
              and row.get("original_checker_passed", row.get("passed")) is False]
    valid = sum(row.get("passed") is True for row in rows) if trial else None
    spans = [(r["start_ns"], r["end_ns"]) for r in rows if r.get("start_ns") is not None and r.get("end_ns") is not None]
    wall = None
    if len(spans) == width and all(end >= start for start, end in spans) and not capture.get("timing_unavailable"):
        wall = max(end for _, end in spans) - min(start for start, _ in spans)
    return dict(status=trial.get("status"), reason=trial.get("reason") or capture.get("timing_unavailable"),
                received=len(lanes), delivered=width-len(missing), valid=valid,
                missing_delivery=missing, failed_checker=failed, answers_sha256=answers, wall_ns=wall,
                session_ns={i:r.get("session_elapsed_ns") for i,r in lanes.items()},
                elf_sha256=capture.get("elf_sha256"), script_sha256=capture.get("script_sha256"),
                model_io=capture.get("model_io"), bundle_sha256=capture.get("bundle_sha256"))


def attempt(args, root, kernel_sha, bundle, pack, width, side, stage, lease_env):
    folder = root / side
    folder.mkdir(exist_ok=stage == "checker")
    sha = digest_file(bundle / "bundle.json")
    env = dict(os.environ, PYTHONPATH=str(ROOT / "tests"), PYTHONDONTWRITEBYTECODE="1",
               TMPDIR=str(root), REBUTTAL_CPUS=",".join(map(str, timing_cpus(args.slot))), REBUTTAL_ARM=str(folder),
               AGENT_OS_TEST_QEMU_RUNNER=str(Path(__file__).with_name("launch.py").resolve()))
    env.update(lease_env)
    cmd = [sys.executable, "-Bm", "q1.bundle_gateway", "--kernel", str(args.kernel),
           "--bundle", str(bundle), "--sha256", sha, "--cache", str(args.cache),
           "--separate-shell-deadlines", "--record-session-times", "--mechanism-counts",
           "--guest-memory-mib", "32768", "--width", str(width), "--delay", args.delay,
           "--timeout", str(pack.get("replay_budget", {}).get("total_s", args.timeout)),
           "--out", str(folder / "data")]
    if side in ("on", "off"):
        cmd += ["--model-io", str(int(side == "on"))]
    if pack["tool_volume_sha256"]:
        cmd += ["--tool-volume", str(args.volumes / pack["tool_volume_sha256"])]
    stages = {} if stage == "capture" else read(folder / "capture-stage.json")
    if stage == "capture" or (folder / "data/capture.json").is_file():
        flag = "--collect-only" if stage == "capture" else "--grade-only"
        argv = [*cmd, flag]
        if stage == "checker" and args.checker_image:
            argv = [sys.executable, "-B", str(Path(__file__).with_name("checker_vm.py")),
                    "--image", str(args.checker_image), "--kernel-sha", kernel_sha, "--bundle-sha", sha,
                    "--arm", str(folder), "--cache", str(args.cache), "--bundle", str(bundle),
                    "--width", str(width), "--timeout", str(args.timeout)]
            if pack["tool_volume_sha256"]:
                argv += ["--volume", str(args.volumes / pack["tool_volume_sha256"])]
        start = time.monotonic_ns()
        local_grader = stage == "checker" and not args.checker_image
        with grade_lease() if local_grader else nullcontext():
            rc = monitored(argv, folder, stage, env, ROOT, args.idle_timeout, args.timeout + 120)
        end = time.monotonic_ns()
        stages[stage] = dict(rc=rc, wall_ns=end-start, started_ns=start, ended_ns=end)
    if stage == "capture":
        save(folder / "capture-stage.json", stages)
        return stages["capture"]["rc"] == 0 and (folder / "data/capture.json").is_file()
    result = diagnostics(folder, width)
    result.update(stages=stages, missing_stage=next((s for s in ("capture","checker") if s not in stages or stages[s]["rc"]), None))
    result["valid_trial"] = (not result["missing_stage"] and result["status"] == "complete"
                             and result["valid"] == width and result["delivered"] == width
                             and result["elf_sha256"] == kernel_sha and result["bundle_sha256"] == sha)
    placement = folder / "placement.json"
    result["timing_eligible"] = bool(result["valid_trial"] and placement.is_file()
        and read(placement).get("assigned") == list(timing_cpus(args.slot)))
    save(folder / "diagnostic.json", result)
    return result


def finish_pair(args, root, plan):
    bundle = Path(plan["bundle"])
    sha = plan["bundle_sha256"]
    pack = validate(bundle, sha)
    width = plan["width"]
    arms = {side: attempt(args, root, plan["kernel_sha256"], bundle, pack, width, side, "checker", {})
            for side in plan["sides"]}
    ok = all(r["valid_trial"] for r in arms.values())
    result = dict(arms=arms, passed=ok, bundle_sha256=sha, task=plan["task"], width=width)
    if len(arms) == 2:
        on, off = arms["on"], arms["off"]
        matched = ok and on["script_sha256"] == off["script_sha256"] and (on["model_io"], off["model_io"]) == (1, 0)
        if matched:
            try:
                clocks = compare_gateway_deliveries(root, plan["task"], on["script_sha256"],
                                                    on["answers_sha256"], off["answers_sha256"])
                if clocks:
                    result["clock_fields"] = clocks
            except (KeyError, TypeError, ValueError, OSError) as exc:
                result["reason"] = str(exc)
                matched = False
        ratio = off["wall_ns"]/on["wall_ns"] if matched and on["timing_eligible"] and off["timing_eligible"] and on["wall_ns"] and off["wall_ns"] else None
        result.update(answers_matched=matched, off_over_on=ratio,
                      passed=bool(ratio and (args.category != "inversion" or ratio >= 1)))
    save(root / "result.json", result)
    return result["passed"]
