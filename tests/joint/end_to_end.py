"""Run the fixed four-task gateway and eight real Linux controls, then apply Q366."""

from collections import Counter
from itertools import product
import json
import os
from pathlib import Path
import shlex
import shutil
from statistics import median
import subprocess
import sys

from benchmarks import host_state
from benchmarks.artifacts import digest_file
from m8.peers import gateway_toolbox
from m8.release import check_placement
from paper_eval.export import same_round
from q1 import terminal_sources as sources
from q1.compare_file_runs import compare, native_timing_failures
from q1.grading import timing_digest
from q1.terminalbench import CACHE, SUITE, catalog, fetch
from .host import snapshot
from .images import PREP, ROOT, save

CONFIGS = ["-".join(c) for c in product(("codex", "claude"), ("off", "on"), ("default", "resident"))]


def read(path):
    return json.loads(path.read_bytes())


def prepare_tasks(work):
    if not (CACHE / "index.json").is_file():
        fetch(CACHE)
    catalog(CACHE)
    if not (work / "toolbox.json").exists():
        gateway_toolbox(work)
    pack = read(work / "toolbox.json")
    return dict(
        cache=str(CACHE),
        index_sha256=digest_file(CACHE / "index.json"),
        toolbox=str(Path(pack["linux-tools.pack"]["path"]).parent),
        configs=CONFIGS,
        original_tasks=list(SUITE),
        adapter_sha256=digest_file(ROOT / "tests/q1/file-decision.mjs"),
    )


def run_child(cmd, log, env, allowed=(0,), *, inherit_cpu=False):
    placement = [] if inherit_cpu else PREP
    with log.open("w") as stream:
        result = subprocess.run(
            [*placement, *map(str, cmd)], cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT
        )
    if result.returncode not in allowed:
        raise ValueError(f"{log}: exit {result.returncode} from {shlex.join(list(map(str, cmd)))}")


def control(root, delay, size, cpus, timeout, env):
    manifest = root / "control.json"
    if root.exists():
        receipt = read(manifest)
        if receipt["status"] != "OK":
            raise ValueError(f"{root}: {receipt['reason']}")
        return receipt
    root.mkdir()
    vms = root / "vms"
    vms.mkdir()
    binary = root / "bin"
    binary.mkdir()
    shim = binary / "qemu-system-x86_64"
    shim.write_text(
        "#!/bin/sh\nexec "
        + shlex.join([sys.executable, "-B", str(Path(__file__).with_name("linux_qemu.py"))])
        + ' "$@"\n'
    )
    shim.chmod(0o755)
    emulator = shutil.which("qemu-system-x86_64", path=env["PATH"])
    result = {"status": "MISSING", "before": snapshot(root)}
    try:
        if not emulator:
            raise ValueError("qemu-system-x86_64 unavailable")
        cmd = [
            sys.executable,
            "-B",
            ROOT / "tools/linux-ext/terminal-series.py",
            "--out",
            root / delay,
            "--delay",
            delay,
            "--sessions",
            size,
            "--seed",
            17,
            "--repeat",
            1,
            "--warmup",
            1,
            "--file-interface-v2",
            "--collect-only",
            "--trial-timeout",
            timeout,
        ]
        run_child(
            list(map(str, cmd)),
            root / "driver.log",
            dict(
                env,
                PATH=str(binary) + os.pathsep + env["PATH"],
                JOINT_EMULATOR=emulator,
                JOINT_VMS=str(vms),
                JOINT_CPUS=json.dumps(cpus),
            ),
        )
        hosts = [read(p) for p in sorted(vms.glob("*.json"))]
        if not hosts or any("vcpus" not in r or len(r["vcpus"]) != 8 for r in hosts):
            raise ValueError("missing Linux vCPU scheduler and placement receipts")
        result.update(status="OK", command=list(map(str, cmd)), d38=[r["status"] for r in hosts],
                      d71_causes=[c for r in hosts for c in r["host"].get("d71", {}).get("causes", [])])
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        result["reason"] = str(exc)
        raise
    finally:
        result["after"] = snapshot(root)
        save(manifest, result)
    return result


WITNESSES = ROOT / "tests/results/t0329/checker-timing"


def checker_timing_hashes():
    proofs = {timing_digest(WITNESSES/side/"check.json") for side in ("A", "B", "linux")}
    if len(proofs) != 1 or None in proofs:
        raise ValueError("Q396 requires matching original and recheck receipts on both arms and Linux")
    return proofs


def checked_inputs(guest_root, linux_root, delay, size, elf, timing_hashes, registered):
    guests = {}
    for r in sources.gateway(guest_root):
        if (r.get("round"), r.get("size"), r.get("delay")) == (1, size, delay):
            if r["title"] in guests:
                raise ValueError("duplicate gateway cohort for " + r["title"])
            guests[r["title"]] = r
    linux = list(sources.linux(linux_root))
    titles = list(SUITE) if size == 1 else [sources.MIX]
    if set(guests) != set(titles):
        raise ValueError(f"expected gateway {titles}, observed {list(guests)}")
    groups = {}
    for title, guest in guests.items():
        if guest["elf"] != elf["sha256"] or not guest["eligible"]:
            raise ValueError(f"{title}: gateway ELF, fixed workload or checker evidence differs")
        trial = Path(guest["trial_directory"])
        checked = compare(trial, linux_root / delay, round_number=1, timing_hashes=timing_hashes)
        failures = [r for r in read(trial/"tasks.json") if not r["passed"]]
        if any(timing_digest(Path(r["check_record"])) not in timing_hashes for r in failures):
            raise ValueError(f"{title}: uncorroborated first-check failure")
        if checked["guest_adapter_sha256"] != registered["tests/q1/file-decision.mjs"] or checked[
            "linux_adapters_sha256"
        ] != {
            p: registered["tools/linux-ext/" + p]
            for p in ("bench.py", "replay.py", "terminal_tasks.py")
        }:
            raise ValueError(f"{title}: file adapter differs from the registered driver")
        exceptions = {r["batch"]: r["checker_timing"] for r in checked["linux_cohorts"]}
        names = {f"{size}-{c}-{title}" for c in CONFIGS}
        if {c["batch"] for c in checked["linux_cohorts"]} != names:
            raise ValueError(f"{title}: eight matching Linux file cohorts required")
        floor = max(sum(row["logical_delay_ns"]) for row in checked["tasks"].values())
        baselines = {}
        for native in linux:
            if native.get("title") != title or not same_round(guest, native):
                continue
            config = "-".join(native[k] for k in ("cli", "scheduler", "interpreter"))
            if (
                config in baselines
                or not native["eligible"]
                or guest["calls"] != native["calls"]
                or guest["first"] + len(failures) != size
                or native["first"] + exceptions[f"{size}-{config}-{title}"] != size
                or any(
                    r["equal"] != size
                    or not r["cpu_ns"]
                    or not r["wall_ns"]
                    or r["wall_ns"] < floor
                    for r in (native, guest)
                )
            ):
                raise ValueError(f"{title}/{config}: incomplete, different or duplicate workload")
            baselines[config] = {k: native[k] for k in ("wall_ns", "cpu_ns", "source", "first")}
            baselines[config]["checker_timing"] = exceptions[f"{size}-{config}-{title}"]
        if set(baselines) != set(CONFIGS):
            raise ValueError(f"{title}: missing checked configurations {set(CONFIGS) - baselines.keys()}")
        groups[title] = dict(
            first=guest["first"], checker_timing=len(failures),
            wall_ns=guest["wall_ns"],
            cpu_ns=guest["cpu_ns"],
            calls=guest["calls"],
            source=guest["source"],
            floor_ns=floor,
            tasks=checked["tasks"],
            linux=baselines,
        )
    return groups


def measure_tasks(case, folder, elf, cpus, timeout, fixtures):
    _, delay, width = case["name"].split("-")
    size = int(width)
    pair = folder.name.split("-")[1]
    linux = folder.parent / ("linux-" + folder.name.split("-")[0] + "-" + pair)
    env = dict(os.environ, AGENT_OS_LINUX_TOOLS=fixtures["task_inputs"]["toolbox"])
    control_receipt = control(linux, delay, size, cpus, timeout, env)
    guest = folder / "gateway"
    maps = folder / "vms"
    maps.mkdir()
    wrapper = folder / "run-qemu"
    real = shlex.quote(str(ROOT / "tools/run-qemu.sh"))
    mask = ",".join(map(str, cpus))
    wrapper.write_text(
        f'#!/bin/sh\nif [ "$1" = "--help" ]; then exec {real} "$@"; fi\n'
        + f'exec taskset -c {mask} {real} "$@" --vcpu-map {mask} --placement-log '
        + shlex.quote(str(maps))
        + "/guest-$$.json\n"
    )
    wrapper.chmod(0o755)
    cmd = [
        sys.executable,
        "-B",
        "tests/bench.py",
        "q1",
        "tasks",
        "--task-set",
        "scale",
        "--fixed-provider",
        "--file-interface-v2",
        "--collect-only",
        "--cache",
        fixtures["task_inputs"]["cache"],
        "--side",
        "guest",
        "--size",
        width,
        "--model-delay",
        delay,
        "--repeat",
        "1",
        "--warmup",
        "1",
        "--seed",
        "17",
        "--timeout",
        str(timeout),
        "--kernel",
        elf["path"],
        "--out",
        guest,
    ]
    before = host_state.snapshot(folder)
    run_child(cmd, folder / "gateway.log", dict(env, AGENT_OS_TEST_QEMU_RUNNER=str(wrapper)))
    after = host_state.snapshot(folder)
    classes = list(control_receipt["d38"])
    guest_hosts = []
    telemetry = [(path, read(path)["contention"]) for path in sorted(maps.glob("guest-*.json"))]
    # The snapshots span every guest in this series, including the warmup.
    own_ns = sum(data["qemu_user_ns"] + data["qemu_system_ns"] for _, data in telemetry)
    for path, data in telemetry:
        check_placement(data, cpus)
        assessed = host_state.assess(before, after, dict(data, qemu_cpu_ns=own_ns), 8, host_state.LIMITS)
        guest_hosts.append(dict(placement=path.name, assessment=assessed))
        classes.append(assessed["status"])
    if not guest_hosts:
        raise ValueError("no gateway placement receipt")
    save(folder / "gateway-host.json", dict(before=before, after=after, guests=guest_hosts))
    return dict(status="COLLECTED", semantics=[], bins={},
                d71_causes=control_receipt.get("d71_causes", []) +
                           [c for h in guest_hosts for c in h["assessment"]["d71"]["causes"]],
                host_class="disturbed" if "disturbed" in classes else "unknown" if "unknown" in classes else "clean")


def grade_tasks(case, folder, elf, fixtures, checker_window=None):
    from q1.deferred import grade_fixed_series

    _, delay, width = case["name"].split("-")
    stage, pair = folder.name.split("-")[:2]
    linux = folder.parent / f"linux-{stage}-{pair}"
    done = linux / "graded.json"
    hashes = checker_timing_hashes()
    if not done.is_file():
        cmd = [sys.executable, "-B", ROOT / "tools/linux-ext/terminal-series.py", "--grade-only",
               "--out", linux / delay, "--delay", delay]
        run_child(cmd, linux / "grade.log", os.environ.copy(), allowed=(0, 1), inherit_cpu=True)
        if checker_window:
            # The fixed Linux control has exited before the first wAgent capture.
            for path in (linux / delay).glob("round-*/checks/*/*/check.json"):
                if read(path)["task"] == "cancel-async-tasks":
                    save(path.parent / "checker-window.json", checker_window)
        series = read(linux/delay/"series.json")
        if len(series["rounds"]) != series["repeat"] + series["warmup"]:
            raise ValueError("incomplete Linux series")
        for entry in series["rounds"]:
            if (entry["collect_rc"] or entry.get("export_rc") != 0 or not entry.get("wire_verified")
                    or not entry.get("file_rounds_verified") or (not entry.get("fixed_path_complete")
                    and not native_timing_failures(linux/delay/entry["directory"], entry, hashes))):
                raise ValueError(f"{linux}/{entry['directory']}: incomplete or unqualified original checks")
        save(done, dict(series_sha256=digest_file(linux / delay / "series.json")))
    if read(done)["series_sha256"] != digest_file(linux / delay / "series.json"):
        raise ValueError(f"{linux}: shared graded control changed")
    guest = folder / "gateway"
    grade_fixed_series(guest, Path(fixtures["task_inputs"]["cache"]), timing_hashes=hashes, checker_window=checker_window)
    files = read(folder.parent.parent/"registration.json")["driver_files"]
    groups = checked_inputs(guest, linux, delay, int(width), elf, hashes, files)
    return dict(status="OK", semantics=[], groups=groups,
                bins={"wall_ns": sorted(Counter(r["wall_ns"] for r in groups.values()).items())})



def compare_tasks(rows, case):
    _, delay, width = case["name"].split("-")
    titles = SUITE if width == "1" else (sources.MIX,)
    details, pass_all = {}, True
    votes = Counter(wins=0, ties=0, losses=0)
    for title in titles:
        sides = {arm: [r["groups"][title] for r in rows if r["arm"] == arm] for arm in "AB"}
        a, b = sides["A"], sides["B"]
        if not a or len(a) != len(b) or any(set(r["linux"]) != set(CONFIGS) for r in a + b):
            raise ValueError("incomplete registered Linux matrix")
        paired = Counter(wins=0, ties=0, losses=0)
        for x, y in zip(a, b, strict=True):
            if x["linux"] != y["linux"] or x["floor_ns"] != y["floor_ns"]:
                raise ValueError("A and B did not share the same control and model schedule")
            paired[
                "wins" if y["wall_ns"] < x["wall_ns"] else "losses" if y["wall_ns"] > x["wall_ns"] else "ties"
            ] += 1
        votes.update(paired)
        fastest = min(CONFIGS, key=lambda cfg: (median(r["linux"][cfg]["wall_ns"] for r in b), cfg))
        wall, cpu = [median(r["linux"][fastest][k] for r in b) for k in ("wall_ns", "cpu_ns")]
        floors = {r["floor_ns"] for r in a + b}
        witnesses = set(case.get("checker_witnesses", ()))
        witnesses.update(arm for arm, data in sides.items() if any(r.get("checker_timing") for r in data))
        exceptions = any(r.get("checker_timing") or any(c.get("checker_timing") for c in r["linux"].values())
                         for r in a + b)
        qualified = not exceptions or witnesses == {"A", "B"}
        if case.get("protocol") == "T0338":
            # checked_inputs verified every delivered hash against the frozen file
            # and each shared native configuration; require the same file on both arms.
            qualified = all(x["tasks"] == y["tasks"] for x,y in zip(a,b,strict=True))
            if exceptions:
                from .quality import host_after_exit
                qualified = qualified and all(host_after_exit(row) for row in rows)
        if len(floors) != 1:
            raise ValueError("different logical waits across registered pairs")
        floor = floors.pop()
        if (delay == "none") != (floor == 0):
            raise ValueError("logical floor does not match delay mode")
        serial_floors = {task: sum(plan["logical_delay_ns"]) for task, plan in b[0]["tasks"].items()}
        if max(serial_floors.values()) != floor or any(
            serial_floors != {task: sum(plan["logical_delay_ns"]) for task, plan in r["tasks"].items()}
            for r in a + b
        ):
            raise ValueError("per-task logical schedule changed")
        group = dict(
            checker_witnesses=sorted(witnesses), qualified_original_checks=qualified,
            fastest=fastest,
            linux_wall_ns=wall,
            linux_cpu_ns=cpu,
            floor_ns=floor,
            task_floors_ns=serial_floors,
            attainable_speedup=wall / floor if floor else None,
            paired=dict(paired),
        )
        for arm, data in sides.items():
            gw, gc = [median(r[k] for r in data) for k in ("wall_ns", "cpu_ns")]
            if not (0 < gw and 0 < gc and 0 < cpu and wall > 0 and min(wall, gw) >= floor):
                raise ValueError("missing or impossible workload window")
            outside = (gw - floor) / (wall - floor) if wall > floor else None
            target = 3 if delay == "none" else 2
            limited = floor > 0 and wall / floor < target
            passed = (3 * (gw - floor) <= wall - floor if limited else gw * target <= wall) and 3 * gc <= cpu
            group[arm] = dict(
                first_checks=[r.get("first") for r in data],
                checker_timing=[r.get("checker_timing", 0) for r in data],
                wall_ns=gw,
                cpu_ns=gc,
                wall_speedup=wall / gw,
                cpu_speedup=cpu / gc,
                outside_ratio=outside,
                floor_limited=limited,
                target_wall_speedup=target,
                raw_wall_pass=gw * target <= wall,
                outside_pass=3 * (gw - floor) <= wall - floor,
                cpu_pass=3 * gc <= cpu,
                passed=passed,
            )
            if arm == "B":
                pass_all &= passed and qualified
        details[title] = group
    return dict(
        state="达标" if pass_all else "未达",
        tasks=details,
        **votes,
        **{arm: {name: d[arm] for name, d in details.items()} for arm in "AB"},
    )
