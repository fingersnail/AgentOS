"""Pre-register the joint M9 window, run its immutable order and collect every receipt."""

from concurrent.futures import ThreadPoolExecutor
import argparse
from copy import copy
import csv
import fcntl
import json
import multiprocessing
import os
from pathlib import Path
import subprocess
import sys
import time

from benchmarks.artifacts import digest_file
from benchmarks.host_state import LIMITS
from .catalog import CASES, SMOKE, register
from . import cold_budget
from .drivers import finish_gateway, measure, shared_m8_driver
from .disturbance import classify, needs_repeat
from . import timing
from .host import GROUPS, reserve, snapshot, start_window
from .segment import bounded, pair_paths, preserve
from .images import FROZEN, FUNCTIONAL, PREP, ROOT, git, image, save


def prepare(args, spec):
    images, fixtures, errors = {}, {}, {}
    work = args.out / "preparation"
    work.mkdir()
    for side, revision in spec["arms"].items():
        images[side] = {}
        for kind in dict.fromkeys(c["image"] for c in spec["cases"]):
            try:
                if kind == "python" and side == "A":
                    from .python_first import linux_image
                    images[side][kind] = linux_image()
                    continue
                rec = image(args.image_cache, revision, kind)
                images[side][kind] = dict(
                    rec, wait_diagnostics=b"no-switch-wait: " in Path(rec["path"]).read_bytes()
                )
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                images[side][kind] = {"error": str(exc), "commit": revision}
    for c in spec["cases"]:
        name = c["name"]
        try:
            if name == "gateway128":
                from .end_to_end import prepare_tasks

                if "task_inputs" not in fixtures:
                    fixtures["task_inputs"] = prepare_tasks(work)
                pack = json.loads((work / "toolbox.json").read_bytes())
                fixtures[name] = [
                    arg
                    for filename, item in pack.items()
                    for arg in ("--file", filename + "=" + item["path"])
                ]
            elif name == "boot-with-volume":
                disk = args.tool_volume or ROOT / "target/t0325/tools.raw"
                if not disk.is_file() and not args.tool_volume:
                    disk = work / "tools.raw"
                    subprocess.run(
                        [
                            *PREP,
                            sys.executable,
                            ROOT / "tests/campaigns/t0325/make_example.py",
                            ROOT / "target/t0324/wheels",
                            disk,
                        ],
                        check=True,
                    )
                fixtures[name] = ["--tool-volume", str(disk)]
                fixtures["volume_sha256"] = digest_file(disk)
            elif name == "idle-connections":
                gateway = Path(os.environ.get("AGENT_OS_QEMU_GATEWAY", ROOT / "target/qemu-gateway"))
                if not gateway.is_file():
                    gateway = work / "qemu-gateway"
                    subprocess.run(
                        [*PREP, "go", "build", "-mod=readonly", "-o", gateway, "."],
                        cwd=ROOT / "tools/qemu-gateway",
                        check=True,
                    )
                fixtures["gvisor_path"] = str(gateway)
                fixtures["gvisor_sha256"] = digest_file(gateway)
            elif c["driver"] == "e2e" and "task_inputs" not in fixtures:
                from .end_to_end import prepare_tasks

                fixtures["task_inputs"] = prepare_tasks(work)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            errors[name] = str(exc)
    save(work / "fixtures.json", {"fixtures": fixtures, "errors": errors})
    save(work / "images.json", images)
    return images, fixtures, errors


def prepare_worker(args, spec):
    os.sched_setaffinity(0, FUNCTIONAL)
    os.setpriority(os.PRIO_PROCESS, 0, 19)
    subprocess.run(["ionice", "-c", "3", "-p", str(os.getpid())], check=True)
    prepare(args, spec)


def collect(args, case, folder, pair, order, tag, images, fixtures, errors, cpus, enqueue):
    rows = []
    for pos, arm in enumerate(order):
        source = "A" if tag.removesuffix("D71") == "AA" else arm
        elf = images[source][case["image"]]
        path = folder / f"{tag}-{pair + 1:02d}-{pos + 1}-{arm}"
        path.mkdir()
        now = time.monotonic_ns()
        row = dict(
            arm=arm,
            source=source,
            sha256=elf.get("sha256"),
            pair=pair + 1,
            position=pos + 1,
            seed=case["seeds"][0],
            stage=tag,
            directory=str(path.relative_to(args.out)),
            host_class="unknown",
            cpu_group=case.get("cpu_group", args.cpu_group),
            measurement_cpus=list(cpus),
        )
        if case.get("m8_driver"):
            row["m8_driver"] = case["m8_driver"]
        save(path / "before.json", snapshot(path))
        try:
            if elf.get("error") or errors.get(case["name"]):
                raise ValueError(elf.get("error") or errors[case["name"]])
            original_cpus = os.sched_getaffinity(0)
            try:
                os.sched_setaffinity(0, FUNCTIONAL)
                if digest_file(Path(elf["path"])) != elf["sha256"]:
                    raise ValueError("prepared ELF differs from its registration")
            finally:
                os.sched_setaffinity(0, original_cpus)
            result = measure(case, path, elf, cpus, args.timeout, fixtures)
            row.update(result)
            if result["status"] == "COLLECTED":
                row["guest_exit_ns"] = time.monotonic_ns()
            row["bins"] = {field: sorted(hist.items()) for field, hist in result.get("bins", {}).items()}
        except (ValueError, OSError, RuntimeError, KeyError, TypeError, subprocess.SubprocessError) as exc:
            row.update(status="MISSING", reason=f"{type(exc).__name__}: {exc}", bins={})
        finally:
            save(path / "after.json", snapshot(path))
            row["capture_end_ns"] = time.monotonic_ns()
            row["duration_ns"] = row["capture_end_ns"] - now
            if "status" in row:
                row["d71"] = classify(path, row)
                row["host_class"] = row["d71"]["status"]
                save(path / "receipt.json", row)
        if row["status"] == "COLLECTED":
            enqueue(path)
        rows.append(row)
        print(
            case["name"],
            tag,
            pair + 1,
            arm,
            row["status"],
            row["host_class"],
            row.get("reason") or "",
            flush=True,
        )
    return rows


def grade_pair(root, case, paths, images, fixtures):
    from .end_to_end import grade_tasks
    from q1.grade_pool import cores

    for path in paths:
        row = json.loads((path / "receipt.json").read_bytes())
        if row["status"] != "COLLECTED":
            continue
        with timing.span(root, "grading", str(path.relative_to(root))):
            try:
                row["checker_window"] = dict(location="host", original=True, guest_exit_ns=row.get("guest_exit_ns",0),
                                             capture_end_ns=row.get("capture_end_ns",0), grading_start_ns=time.monotonic_ns())
                save(path / "grading.json", dict(window=row["checker_window"], cpus=cores(), max_workers=int(os.environ.get("AGENT_OS_CHECKERS", len(cores()))),
                                                 per_checker_cpus=1, first_and_recheck="same archived bytes"))
                if case["driver"] == "e2e":
                    updates = grade_tasks(case, path, images[row["source"]][case["image"]], fixtures, row["checker_window"])
                else:
                    updates = finish_gateway(case, path, row)
                row.update(updates)
            except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.SubprocessError) as exc:
                row.update(status="MISSING", reason=f"{type(exc).__name__}: {exc}", bins={})
            save(path / "receipt.json", row)


BUDGET = ROOT / "tests/fixtures/t0343/lock-budget.csv"
HISTORY = BUDGET.with_name("absolute-history.csv")


def assign_groups(cases, selected):
    with BUDGET.open() as stream:
        estimates = {r["case"]: float(r["high_lock_seconds"]) for r in csv.DictReader(stream)}
    groups = list(GROUPS) if selected == "both" else [selected]
    loads = {name: 0.0 for name in groups}
    # The two 128-session cases release most of the original-check work.
    # Start one on each group, then balance the remaining cold captures.
    wide = [c for c in cases if c["driver"] == "e2e" and c["name"].endswith("-128")]
    remaining = [c for c in cases if c not in wide]
    for case in sorted(wide, key=lambda c: c["name"]) + sorted(remaining, key=lambda c: -estimates[c["name"]]):
        group = min(loads, key=lambda name: (loads[name], name))
        case["cpu_group"] = group
        loads[group] += estimates[case["name"]]
    return loads


def capture_order(case, estimates):
    pair_seconds = float(estimates[case["name"]]["high_lock_seconds"]) / len(case["orders"])
    if case["driver"] == "e2e":
        return 0, -int(case["name"].rsplit("-", 1)[1]), -pair_seconds
    return (1 if case["name"] == "gateway128" else 2), 0, -pair_seconds


def run_pairs(args, spec, images, fixtures, errors):
    assigned = {c.get("cpu_group", args.cpu_group) for c in spec["cases"]}
    groups = [group for group in GROUPS if group in assigned]
    if args.mode != "formal" or len(groups) < 2:
        run_group(args, spec, images, fixtures, errors)
        return
    workers = []
    try:
        for index, group in enumerate(groups):
            group_args = copy(args)
            group_args.checker_cpus = FUNCTIONAL[index::len(groups)]
            group_args.cpu_group = group
            subset = dict(spec, cases=[c for c in spec["cases"] if c["cpu_group"] == group])
            worker = multiprocessing.get_context("fork").Process(target=run_group,
                args=(group_args, subset, images, fixtures, errors))
            worker.start()
            workers.append(worker)
        for worker in workers:
            worker.join()
            if worker.exitcode:
                raise RuntimeError(f"timing-group worker exited {worker.exitcode}")
    finally:
        for worker in workers:
            if worker.is_alive():
                worker.terminate()
            worker.join()


def run_group(args, spec, images, fixtures, errors):
    from .report import evaluate, load_rows

    checker_cpus = getattr(args, "checker_cpus", FUNCTIONAL)
    if hasattr(args, "checker_cpus") and "AGENT_OS_CHECKERS" in os.environ:
        limit = int(os.environ["AGENT_OS_CHECKERS"])
        if not 1 <= limit <= len(FUNCTIONAL):
            raise ValueError("checker count must fit the functional CPU group")
        os.environ["AGENT_OS_CHECKERS"] = str(min(limit, len(checker_cpus)))
    segment = getattr(args, "primary_segment", None)
    with ThreadPoolExecutor(max_workers=1, initializer=os.sched_setaffinity, initargs=(0, checker_cpus)) as grader:
        pending = {c["name"]: [] for c in spec["cases"]}
        for stage in (("AB",) if segment is not None else ("AB", "AA")):
            for case in spec["cases"]:
                folder = args.out / case["name"]
                folder.mkdir(exist_ok=True)
                orders = case["orders" if stage == "AB" else "aa_orders"]
                case_grades = pending[case["name"]]
                if not orders:
                    continue
                if stage == "AA" and case.get("protocol") == "T0338":
                    for work in case_grades:
                        work.result()
                    rows = load_rows(args.out, case, "AB", case["orders"], images)
                    fields = evaluate(case, rows, [])["review_fields"]
                    if fields:
                        review_pairs(args, case, folder, fields, images, fixtures, errors)
                    continue
                if stage == "AA":
                    for work in case_grades:
                        work.result()
                    rows = load_rows(args.out, case, "AB", case["orders"], images)
                    if not evaluate(case, rows, [])["needs_aa"]:
                        continue
                for i, order in enumerate(orders):
                    if segment is not None and case["primary_segments"][i] != segment:
                        continue
                    paths = pair_paths(folder, stage, i, order)

                    def enqueue(path):
                        case_grades.append(grader.submit(grade_pair, args.out, case, [path], images, fixtures))

                    for attempt in (stage, stage + "D71"):
                        if attempt != stage and not needs_repeat(paths):
                            break
                        measured = pair_paths(folder, attempt, i, order)
                        if all((p / "receipt.json").is_file() for p in measured):
                            for path in measured:
                                if json.loads((path/"receipt.json").read_bytes())["status"] == "COLLECTED":
                                    enqueue(path)
                            continue
                        leftovers = list(measured)
                        if case["driver"] == "e2e" and any(p.exists() for p in measured):
                            leftovers.append(folder / f"linux-{attempt}-{i+1:02d}")
                            if attempt == "AB":
                                leftovers.append(folder / f"linux-{i+1:02d}")
                        preserve(folder, leftovers)
                        phase = "timing-lock" if args.mode == "formal" else "functional-capture"
                        group = case.get("cpu_group", args.cpu_group)
                        timer = timing.Interval(args.out, phase, f"{case['name']}/{attempt}-{i+1:02d}", group=group)
                        with reserve(args.mode, group, timer=timer) as cpus:
                            save(folder / f"{attempt}-{i + 1:02d}-start.json", start_window(folder))
                            collect(args, case, folder, i, order, attempt, images, fixtures, errors, cpus, enqueue)
        for case_grades in pending.values():
            for work in case_grades:
                work.result()


def review_pairs(args, case, folder, fields, images, fixtures, errors):
    from .review import orders_for_review
    orders = orders_for_review(case)
    group = case.get("cpu_group", args.cpu_group)
    registration = dict(fields=sorted(set(fields)), orders=orders, cpu_group=group,
                        counts=case.get("path_counts", {}), images={k: v[case["image"]]["sha256"]
                                                                  for k,v in images.items()})
    path = folder / "review.json"
    if path.exists() and json.loads(path.read_bytes()) != registration:
        raise ValueError("review fields, counts or images changed")
    save(path, registration)
    for i in range(len(orders["AA"])):
        paths = [p for stage in orders for p in pair_paths(folder, stage, i, orders[stage][i])]
        if not all((p / "receipt.json").is_file() for p in paths):
            preserve(folder, paths)
            phase = "timing-lock" if args.mode == "formal" else "functional-capture"
            timer = timing.Interval(args.out, phase, f"{case['name']}/review-{i+1}", group=group)
            with reserve(args.mode, group, timer=timer) as cpus:
                save(folder / f"review-{i+1:02d}-start.json", start_window(folder))
                for stage in orders:
                    collect(args, case, folder, i, orders[stage][i], stage,
                            images, fixtures, errors, cpus, lambda path: None)
        grade_pair(args.out, case, paths, images, fixtures)
        for stage, choices in orders.items():
            if not needs_repeat(pair_paths(folder, stage, i, choices[i])):
                continue
            name = stage + "D71"
            extra = pair_paths(folder, name, i, choices[i])
            if not all((p / "receipt.json").is_file() for p in extra):
                preserve(folder, extra)
                with reserve(args.mode, group) as cpus:
                    save(folder / f"{name}-{i+1:02d}-start.json", start_window(folder))
                    collect(args, case, folder, i, choices[i], name, images, fixtures, errors, cpus, lambda path: None)
            grade_pair(args.out, case, extra, images, fixtures)


def next_segment(root, cases):
    pending = []
    for case in cases:
        for i, segment in enumerate(case.get("primary_segments", [])):
            paths = pair_paths(root/case["name"], "AB", i, case["orders"][i])
            if needs_repeat(paths):
                paths += pair_paths(root/case["name"], "ABD71", i, case["orders"][i])
            receipts = [p/"receipt.json" for p in paths]
            if not all(p.is_file() for p in receipts) or any(
                    json.loads(p.read_bytes())["status"] == "COLLECTED" for p in receipts):
                pending.append(segment)
    return min(pending, default=None)


def execute(args, spec, images, fixtures, errors):
    from .report import export

    args.primary_segment = next_segment(args.out, spec["cases"])
    left = max(0, args.deadline - time.monotonic())
    finished = left > 0 and bounded(run_pairs, (args, spec, images, fixtures, errors), left)
    timing.close_interrupted(args.out)
    status = export(args.out)
    more = next_segment(args.out, spec["cases"]) is not None
    if args.primary_segment is not None and not more:
        results = json.loads((args.out/"decision.json").read_bytes())["results"]
        aa_cases = {c["name"] for c in spec["cases"] if c["aa_orders"]}
        more = any(r["needs_aa"] and r["item"] in aa_cases for r in results)
    if not finished or more:
        print("本段已结束，使用 --mode resume --out 接续登记顺序。", flush=True)
        return 75
    return status


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", required=True, choices=("plan", "smoke", "formal", "report", "resume"))
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--case", action="append", choices=CASES)
    parser.add_argument("--candidate", default="main")
    parser.add_argument("--baseline", default=FROZEN)
    parser.add_argument("--path-counts", type=Path, help="field-indexed independent counter receipts (Q483)")
    parser.add_argument("--auto-resume", action="store_true", help="continue through registered segments")
    parser.add_argument("--cpu-group", choices=[*GROUPS, "both"], default="both")
    parser.add_argument("--image-cache", type=Path, default=ROOT / "target/t0328/images")
    parser.add_argument("--tool-volume", type=Path)
    parser.add_argument(
        "--aa-limit", type=int, choices=(0, 1), default=1, help="maximum eight-pair A/A blocks per item"
    )
    parser.add_argument("--timeout", type=int, default=3600, help="seconds per guest boot or workload")
    parser.add_argument("--segment-seconds", type=int, default=7190)
    args = parser.parse_args(argv)
    if not 1 <= args.segment_seconds <= 7190:
        parser.error("segment duration must be between 1 and 7190 seconds")
    args.out = args.out.resolve()
    if args.mode == "report":
        from .report import export

        return export(args.out)
    resume = args.mode == "resume"
    if resume:
        spec = json.loads((args.out / "registration.json").read_bytes())
        if spec["mode"] not in ("formal", "smoke"):
            parser.error("resume requires a registered measurement run")
        if any(digest_file(ROOT / p) != sha for p, sha in spec["driver_files"].items()):
            parser.error("resume requires the registered driver files")
        args.mode, args.cpu_group, args.timeout = spec["mode"], spec["cpu_group"], spec["timeout"]
        args.image_cache = Path(spec.get("image_cache", args.image_cache)).resolve()
        args.tool_volume = spec.get("tool_volume")
        if args.tool_volume:
            args.tool_volume = Path(args.tool_volume)
        return run_registered(args, spec, resume=True)
    names = args.case or (SMOKE if args.mode == "smoke" else CASES)
    if len(set(names)) != len(names) or args.timeout <= 0:
        parser.error("cases must be unique and timeout must be positive")
    revision = git("rev-parse", "--verify", args.candidate + "^{commit}")
    baseline = git("rev-parse", "--verify", args.baseline + "^{commit}")
    if (
        subprocess.run(["git", "merge-base", "--is-ancestor", baseline, revision], cwd=ROOT).returncode
        or subprocess.run(["git", "merge-base", "--is-ancestor", revision, "main"], cwd=ROOT).returncode
    ):
        parser.error("both revisions must be on the selected main ancestry")
    args.out.mkdir(parents=True, exist_ok=False)
    args.image_cache = args.image_cache.resolve()
    if args.tool_volume:
        args.tool_volume = args.tool_volume.resolve()
    paths = [
        *sorted(Path(__file__).parent.glob("*.py")),
        BUDGET,
        HISTORY,
        *sorted(p for p in (ROOT / "tests/results/t0329/checker-timing").rglob("*") if p.is_file() and "__pycache__" not in p.parts),
        *[ROOT / "tests/q1" / name for name in ("deferred.py","grade_pool.py","grading.py","workloads.py","row_archive.py","row-archive.mjs","terminal_fixed.py","file_plan.py","file-decision.mjs")],
        ROOT / "tests/d57/run.py",
        ROOT / "tests/d57/interactive.mjs",
        ROOT / "tests/d57/probes.rs",
        *[ROOT / name for name in git("ls-files", "tests/m8").splitlines()],
        ROOT / "tools/run-qemu.sh",
        ROOT / "tests/q1/guest.mjs",
        *[ROOT / "tests/q1" / filename for filename in
          ("clock_fields.py", "reference_guests.py", "reference_snapshot.py", "terminalbench.py", "compare_file_runs.py")],
        ROOT / "tools/qemu-placement.py",
        ROOT / "tests/q1/file_plan.py",
        ROOT / "tests/q1/file-decision.mjs",
        *(
            ROOT / "tools/linux-ext" / p
            for p in ("terminal-series.py", "guest.py", "bench.py", "replay.py", "terminal_tasks.py")
        ),
    ]
    spec = dict(
        schema=1,
        created_ns=time.time_ns(),
        mode=args.mode,
        arms={"A": baseline, "B": revision},
        driver_commit=git("rev-parse", "HEAD"),
        driver_files={str(p.relative_to(ROOT)): digest_file(p) for p in paths},
        cpu_group=args.cpu_group,
        image_cache=str(args.image_cache),
        tool_volume=str(args.tool_volume) if args.tool_volume else None,
        prep_cpus=FUNCTIONAL,
        d38_limits=LIMITS,
        timeout=args.timeout,
        controls="Each E2E pair runs one shared eight-configuration Linux series before its first arm; seed 17, one warmup and one measured round.",
        command=[sys.executable, "tests/bench.py", "m9-joint", *argv],
        cases=register(names, args.mode == "smoke", args.aa_limit),
    )
    if any(case["driver"] == "m8" for case in spec["cases"]):
        spec["m8_driver"] = shared_m8_driver()
        for case in spec["cases"]:
            if case["driver"] == "m8":
                case["m8_driver"] = spec["m8_driver"]
    with HISTORY.open() as stream:
        spec["absolute_history"] = [row for row in csv.DictReader(stream) if row["case"] in names]
    from .review import read_counts
    counts = read_counts(args.path_counts, spec["arms"], spec["cases"])
    for case in spec["cases"]:
        case["path_counts"] = counts.get(case["name"], {})
    spec["group_budget_seconds"] = assign_groups(spec["cases"], args.cpu_group)
    # Orders/seeds above follow the original case index. Only independent case
    # start times change so original checkers overlap later Q4 boots.
    if args.mode != "smoke":
        costs = cold_budget.estimates(BUDGET)
        spec["cases"].sort(key=lambda case: capture_order(case, costs))
        if args.segment_seconds == 7190:
            segments = cold_budget.register_segments(spec["cases"], costs, args.segment_seconds)
            spec["primary_budget"] = cold_budget.summarize(segments)
            spec["primary_windows"] = segments
            elapsed = 0
            window = 1
            spec["timing_windows"] = []
            for number, segment in enumerate(segments, 1):
                span = max(g["finish_seconds"]["high"] for g in segment.values())
                if elapsed + span > 8 * 3600:
                    elapsed, window = 0, window + 1
                elapsed += span
                spec["timing_windows"].append(dict(segment=number, window=window, seconds=span,
                    cases=[c["name"] for c in spec["cases"] if number in c["primary_segments"]]))
    save(args.out / "registration.json", spec)
    if args.mode == "plan":
        return 0
    return run_registered(args, spec, resume=False)


def run_registered(args, spec, resume):
    with (args.out / ".run.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        from .review import apply_saved_counts, read_counts
        apply_saved_counts(args.out, spec)
        if resume and args.path_counts:
            supplied = read_counts(args.path_counts, spec["arms"], spec["cases"])
            for case in spec["cases"]:
                counts = case.setdefault("path_counts", {})
                for field, record in supplied.get(case["name"], {}).items():
                    if field in counts and counts[field] != record:
                        raise ValueError("independent field counts cannot be replaced")
                    counts[field] = record
            save(args.out/"independent-counts.json", {c["name"]: c["path_counts"] for c in spec["cases"]})
        previous = None
        while True:
            start_segment = next_segment(args.out, spec["cases"])
            with timing.span(args.out, "segment", str(time.time_ns())):
                rc = run_prepared(args, spec, resume)
            timing.report(args.out)
            if rc != 75 or not args.auto_resume:
                return rc
            windows = {w["segment"]: w["window"] for w in spec.get("timing_windows", [])}
            following = next_segment(args.out, spec["cases"])
            if following in windows and start_segment in windows and windows[following] != windows[start_segment]:
                print("下一计时窗口从第", following, "段接续")
                return 75
            progress = sum(1 for p in args.out.glob("*/*/receipt.json"))
            if progress == previous:
                raise ValueError("segment completed without another intact pair; inspect the retained receipts")
            previous, resume = progress, True


def run_prepared(args, spec, resume):
    os.chdir(ROOT)
    args.deadline = time.monotonic() + args.segment_seconds
    records = args.out / "preparation"
    if not (resume and (records / "images.json").exists() and (records / "fixtures.json").exists()):
        preserve(args.out, [records])
        if not bounded(prepare_worker, (args, spec), max(0, args.deadline - time.monotonic())):
            return 75
    records = args.out / "preparation"
    images = json.loads((records / "images.json").read_bytes())
    inputs = json.loads((records / "fixtures.json").read_bytes())
    fixtures, errors = inputs["fixtures"], inputs["errors"]
    if "gvisor_path" in fixtures:
        os.environ["AGENT_OS_QEMU_GATEWAY"] = fixtures["gvisor_path"]
    if not (args.out / "start.json").exists():
        save(args.out / "start.json", start_window(args.out))
    return execute(args, spec, images, fixtures, errors)
