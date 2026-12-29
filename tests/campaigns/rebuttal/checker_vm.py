"""Grade an immutable capture in a private networkless Linux VM on the helper cores."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

def guest():
    from benchmarks.artifacts import digest_file
    from q1.bundle_gateway import finish
    from q1.bundle_task import checked_task
    from q1.deferred import grade_files
    root = Path("/out/data")
    spec = json.loads(Path("/m7/input.json").read_bytes())
    if "quality_side" in spec:
        from campaigns.rebuttal.quality_check import guest_grade
        return guest_grade(root, spec)
    if spec.get("series"):
        from q1.terminalbench import CACHE
        CACHE.mkdir(parents=True, exist_ok=True)
        (CACHE / "verifier").symlink_to("/tmp/offline/cache/verifier")
        index = json.loads((root / "bundle-index.json").read_bytes())
        if len(index) != 1:
            raise ValueError("expected one task bundle in the Linux arm")
        item, = index.values()
        if item["sha256"] != spec["bundle_sha256"] or item["volume"] != spec.get("volume_path"):
            raise ValueError("Linux capture differs from registered bundle or volume")
        if item["volume"]:
            path = Path(item["volume"])
            if not path.is_absolute() or path.parts[1] not in ("tmp", "data", "home") or ".." in path.parts:
                raise ValueError("unsupported volume mount path")
            path.parent.mkdir(parents=True, exist_ok=True)
            path.symlink_to("/m7/volume.img")
        return subprocess.call(["/usr/bin/python3", "-B", "/tmp/offline/src/tools/linux-ext/terminal-series.py",
                                "--out", str(root), "--grade-only", "--delay", spec["delay"]])
    trial = json.loads((root / "capture.json").read_bytes())
    if any(trial[k] != spec[k] for k in ("elf_sha256", "bundle_sha256")):
        raise ValueError("captured inputs differ from the selected pair")
    if digest_file(root / "delay.jsonl") != trial["delay_sha256"]:
        raise ValueError("captured provider wire differs")
    bundle = Path("/m7/bundle")
    volume = Path("/m7/volume.img")
    with checked_task(bundle, spec["bundle_sha256"], volume if volume.exists() else None,
                      Path("/tmp/offline/cache")) as (task, _):
        plan = json.loads((root / "logical-plans.json").read_bytes())[task.name]
        if plan["sha256"] != trial["script_sha256"]:
            raise ValueError("replay script differs")
        task.workspace_metadata = "workspace_archive.py" in trial["bundle_adapter_sha256"]
        trial["rows"] = grade_files(root, [task] * spec["width"], trial["rows"], trial["outputs_sha256"])
        for row in trial["rows"]:
            if row.get("check_record"):
                row["check_record"] = str(Path(row["check_record"]).relative_to(root))
        return finish(root, trial, plan, spec["width"])


def run(a, *, quality=None):
    from campaigns.rebuttal.slots import grade_lease, kit
    from benchmarks.artifacts import save_json
    boundary = os.environ.get("REBUTTAL_COORDINATOR_PID")
    with grade_lease(int(boundary) if boundary else None) as (lease, info):
        if getattr(a, "image_sha256", None):
            from campaigns.rebuttal.quality_check import image_identity
            info["checker_image_sha256"] = image_identity(a.image)
            if info["checker_image_sha256"] != a.image_sha256:
                raise ValueError("checker image changed before grading")
        path = a.arm / "grading-resource.json"
        save_json(path, info)
        try:
            return run_reserved(a, quality, kit() / "vm", lease, info)
        finally:
            info["ended_ns"] = time.monotonic_ns()
            save_json(path, info)


def checker_index(bundle, bundle_sha):
    """Resolve the registered inputs needed to reopen this bundle in the offline guest."""
    from q1.bundle_task import delivery_paths
    from q1.reference_plan import INDEX
    from q1.replay_bundle import validate

    pack = validate(bundle, bundle_sha)
    task = pack["task"]
    index = dict(commit=pack["commit"], deliveries={}, solutions={})
    if pack["provider_source"] == "recorded":
        script = json.loads((bundle / "blobs" / pack["script"]).read_bytes())
        index["deliveries"][task] = delivery_paths(pack, script)
    if pack.get("reference_argv0_sha256"):
        # validate() also checks the upstream Git blob when reopening this kind of bundle.
        index["solutions"][task] = json.loads(INDEX.read_bytes())["solutions"][task]
    return index


def run_reserved(a, quality, vm, lease, info):
    root = Path(__file__).resolve().parents[3]
    # The native checker and its workload libraries can be installed with the developer suite.
    suite = importlib.util.find_spec("q1")
    if suite is not None and not (root / "tests/q1/bundle_task.py").is_file():
        for package in suite.submodule_search_locations or ():
            if (Path(package) / "bundle_task.py").is_file():
                root = Path(package).resolve().parents[1]
                break
    with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"), prefix="grading-") as tmp:
        job = Path(tmp)
        shutil.copytree(a.bundle, job / "bundle")
        if a.volume:
            shutil.copyfile(a.volume, job / "volume.img")
        shutil.copyfile(a.image / "grade-job/system.tar", job / "system.tar")
        shutil.copyfile(a.image / "grade-job/check.sh", job / "check.sh")
        shutil.copyfile(__file__, job / "grade-in-guest.py")
        spec = dict(elf_sha256=a.kernel_sha, bundle_sha256=a.bundle_sha, width=a.width)
        if getattr(a, "series", None):
            spec.update(series=True, delay=a.series, volume_path=str(a.volume) if a.volume else None)
        if quality is not None:
            spec.update(quality)
        (job / "input.json").write_text(json.dumps(spec))
        index = job / "terminal-bench-solutions.json"
        index.write_text(json.dumps(checker_index(job / "bundle", a.bundle_sha)))
        index_name = "tests/fixtures/" + index.name
        with tarfile.open(job / "adapter.tar", "w") as archive:
            paths = subprocess.check_output(["git", "ls-files", "-z", "--", "tests", "components", "tools"], cwd=root)
            for name in os.fsdecode(paths).split("\0"):
                if name and name != index_name:
                    archive.add(root / name, "src/" + name, recursive=False)
            archive.add(index, "src/" + index_name)
            archive.add(a.cache / "verifier", "cache/verifier")
        cmd = [str(vm / "bin/qemu-system-x86_64"), "-L", str(vm / "firmware"),
               "-add-fd", f"fd={lease.fileno()},set=1,opaque=grading-lease",
               "-enable-kvm", "-cpu", "host", "-smp", "2", "-m", str(info["vm_mib"]),
               "-nodefaults", "-no-reboot", "-display", "none", "-serial", "stdio", "-net", "none",
               "-kernel", a.image / "grade-boot/kernel", "-initrd", a.image / "grade-boot/initrd",
               "-append", "console=ttyS0 rdinit=/init panic=-1"]
        for tag, path, mode in (("system", a.image / "grade-system", ",readonly=on"),
                                ("job", job, ",readonly=on"), ("results", a.arm, "")):
            cmd.extend(["-virtfs", f"local,path={path},mount_tag={tag},security_model=none{mode}"])
        env = dict(os.environ, LD_LIBRARY_PATH=os.pathsep.join(filter(None, (str(vm / "lib"),
                            os.environ.get("LD_LIBRARY_PATH")))), QEMU_MODULE_DIR=str(vm / "modules"))
        env.pop("AGENT_OS_VM_RESERVED", None)
        # The controller, staging helpers and QEMU launcher share the host
        # monotonic clock. Preparation and earlier arms have spent part of the
        # cell budget. The per-VM limit remains an independent upper bound.
        deadline = os.environ.get("REBUTTAL_GRADE_DEADLINE_NS")
        if deadline is not None:
            info["cell_deadline_ns"] = int(deadline)
            if time.monotonic_ns() >= info["cell_deadline_ns"]:
                info["cell_timeout"] = "before-launch"
                return 124
        with (a.arm / "checker-serial.log").open("wb") as log, subprocess.Popen(
                cmd, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, env=env,
                close_fds=True, pass_fds=(lease.fileno(),)) as proc:
            try:
                info.update(qemu_pid=proc.pid, qemu_cpus=sorted(os.sched_getaffinity(proc.pid)),
                            qemu_started_ns=time.monotonic_ns())
                from benchmarks.artifacts import save_json
                save_json(a.arm / "grading-resource.json", info)
                timeout = a.timeout
                if deadline is not None:
                    remaining = (info["cell_deadline_ns"] - time.monotonic_ns()) / 1_000_000_000
                    timeout = min(timeout, max(0, remaining))
                rc = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                if timeout < a.timeout:
                    info["cell_timeout"] = "waiting"
                else:
                    info["qemu_timeout_s"] = a.timeout
                return 124
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                info["qemu_ended_ns"] = time.monotonic_ns()
            if rc:
                raise subprocess.CalledProcessError(rc, cmd)
        # The initrd transports the original checker process's status over virtio-9p.
        return int((a.arm / "guest-exit").read_text().strip())


if __name__ == "__main__":
    if Path(__file__) == Path("/m7/grade-in-guest.py"):
        raise SystemExit(guest())
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
    p = argparse.ArgumentParser(description=__doc__)
    for arg in ("image", "arm", "bundle", "cache", "volume"):
        p.add_argument("--" + arg, type=Path, required=arg != "volume")
    p.add_argument("--series", choices=("none", "uniform", "recorded"))
    p.add_argument("--capture-dir", type=Path, help="grade a capture whose directory name is chosen by the caller")
    p.add_argument("--image-sha256")
    p.add_argument("--kernel-sha", required=True)
    p.add_argument("--bundle-sha", required=True)
    p.add_argument("--width", type=int, required=True)
    p.add_argument("--timeout", type=int, default=7200)
    args = p.parse_args()
    if not args.capture_dir:
        raise SystemExit(run(args))
    # Isolate this guest's writable export from its sibling Linux arm.
    capture = args.capture_dir
    with tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"), prefix="checker-capture-") as tmp:
        args.arm = Path(tmp)
        shutil.copytree(capture, args.arm / "data")
        try:
            status = run(args)
        finally:
            for name in ("command.log", "checker-serial.log", "guest-exit", "grading-resource.json"):
                if (args.arm / name).is_file():
                    shutil.copyfile(args.arm / name, capture / ("offline-" + name))
            products = ["answers", "trial.json"]
            if args.series:
                products = ["series.json", "formal.csv"]
                for folder in (args.arm / "data").glob("round-*"):
                    if folder.is_dir():
                        products.extend(str(p.relative_to(args.arm / "data")) for p in folder.iterdir()
                                        if p.name == "checks" or p.suffix in (".csv", ".json"))
            for name in products:
                result = args.arm / "data" / name
                if result.is_dir():
                    shutil.copytree(result, capture / name, dirs_exist_ok=True)
                elif result.is_file():
                    shutil.copyfile(result, capture / name)
    raise SystemExit(status)
