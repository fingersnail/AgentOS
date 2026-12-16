"""Run a Linux peer with its registered CPU slot and measure the guest process tree."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile

from campaigns.rebuttal.waiting_memory import DEPLOYMENT
from campaigns.t0387.adapter import NODE, installed_toolchain
from benchmarks.host_load import assess_load, load_snapshot
from repro import ROOT, digest_file, read, save
from worker_scratch import parent as scratch_parent

sys.path.insert(0, str(ROOT / "tools/linux-ext"))
from guest import library_paths


def add_runtime_libraries(runtime, executables):
    needed = {name: source for executable in executables for name, source in library_paths(executable)}
    if not needed:
        return {}
    with tarfile.open(runtime, "r:") as base:
        for member in base:
            needed.pop(str(Path(member.name)), None)
    if not needed:
        return {}
    added = {}
    with tarfile.open(runtime, "a") as target:
        for name, source in sorted(needed.items()):
            # Stable metadata makes the derived job runtime reproducible from the recorded libraries.
            info = tarfile.TarInfo(name)
            info.mode = 0o755
            with source.open("rb") as stream:
                info.size = os.fstat(stream.fileno()).st_size
                target.addfile(info, stream)
            added[name] = digest_file(source)
    return added


def sample_qemu(launcher, peaks):
    # qemu-placement has one emulator child. Read its address space once per sample.
    proc = Path("/proc")
    try:
        children = (proc / str(launcher) / "task" / str(launcher) / "children").read_text().split()
        for pid in children:
            child = proc / pid
            if not (child / "exe").resolve(strict=True).name.startswith("qemu-system-"):
                continue
            for line in (child / "smaps_rollup").read_text().splitlines():
                field, _, value = line.partition(":")
                if field in ("Rss", "Pss"):
                    name = "peak_" + field.lower() + "_bytes"
                    size = int(value.split()[0]) * 1024
                    peaks[name] = max(peaks.get(name, size), size)
    except OSError:
        pass


def append_collectors(image, root, collectors):
    # These scripts run as UID 1000 after root extracts the archive. A private
    # checkout can use 0600, so set permissions only on the two guest copies.
    subprocess.run(["tar", "rf", str(image), "--mode=0644", "--transform", "s,^,src/,", *collectors],
                   cwd=root, check=True)


def append_launcher(image, launcher):
    with tarfile.open(image, "a") as archive:
        entry = archive.gettarinfo(str(launcher), arcname="src/tests/baselines/trace-entry")
        # The linker uses the host umask, but the guest CLI runs unprivileged.
        entry.mode = 0o755
        with launcher.open("rb") as binary:
            archive.addfile(entry, binary)


DSH_TOOLCHAIN = Path("tests/campaigns/t0387/toolchain")


def append_dsh_modules(image, modules):
    # Like the linux-ext export, make the guest copy readable after the UID
    # change without changing the private npm installation or its symlinks.
    subprocess.run(["tar", "rf", str(image), "--mode=a+rX", "-C", str(modules),
                    "--transform", f"flags=rh;s,^\\.,src/{DSH_TOOLCHAIN}/node_modules,", "."], check=True)


def run(a):
    out = a.out.parent
    cpus = os.environ["REBUTTAL_CPUS"]
    with tempfile.TemporaryDirectory(dir=scratch_parent("/tmp"), prefix="linux-peer-") as tmp:
        job = Path(tmp)
        spec = dict(experiment=a.experiment, side=a.side, timeout=a.timeout, counts=a.counts, repeat=a.repeat)
        if a.experiment == "E3":
            plans = [a.plan] if a.plan else sorted((out.parent / "guest/data").glob("*/" + a.plan_name))
            if len(plans) != 1:
                raise ValueError(f"E3 needs one paired guest trace, found {len(plans)}")
            shutil.copyfile(plans[0], job / "plan.json")
            spec["plan_sha256"] = digest_file(job / "plan.json")
        save(job / "input.json", spec)
        shutil.copyfile(a.image / "grade-job/system.tar", job / "system.tar")
        # The initrd mounts only these job files and the result directory.
        shutil.copyfile(a.image / "grade-job/check.sh", job / "check.sh")
        collectors = ("tests/campaigns/rebuttal/linux_guest.py", "tests/q1_motivation.py")
        with (job / "adapter.tar").open("wb") as stream:
            subprocess.run(["git", "archive", "--prefix=src/", "HEAD", "tests", "tools", "components",
                            *[f":(exclude){path}" for path in collectors]], cwd=ROOT, stdout=stream, check=True)
        append_collectors(job / "adapter.tar", Path(__file__).resolve().parents[3], collectors)
        (job / "cache/verifier").mkdir(parents=True)
        subprocess.run(["tar", "rf", str(job / "adapter.tar"), "-C", tmp, "cache"], check=True)
        binaries = {}
        if a.experiment == "E3" and a.side in ("claude", "codex", "dsh"):
            from baselines.trace_entry import build_entry
            launcher = build_entry(job / "trace-entry")
            append_launcher(job / "adapter.tar", launcher)
            binaries["trace-entry"] = digest_file(launcher)
        executables = []
        for name in (("codex", "claude") if a.side == "waiting" else (a.side,)):
            if name in ("codex", "claude"):
                binary = Path(shutil.which(name) or name).resolve(strict=True)
                shutil.copy2(binary, job / name)
                binaries[name] = digest_file(binary)
                executables.append(binary)
        if a.side == "dsh":
            modules, receipt = installed_toolchain(ROOT / DSH_TOOLCHAIN.parent, digest_file)
            executables.append(modules / NODE)
            binaries.update(dsh=receipt["entry_sha256"], node=receipt["node_sha256"])
            save(out / "dsh-toolchain.json", receipt)
            append_dsh_modules(job / "adapter.tar", modules)
        runtime = job / "system.tar"
        base_digest = digest_file(runtime)
        added_libraries = add_runtime_libraries(runtime, executables)
        entry = Path(__file__).with_name("linux_guest.py")
        shutil.copyfile(entry, job / "grade-in-guest.py")
        # The shared bootstrap installs the readonly runtime and adapter.
        script = (job / "check.sh").read_text()
        handoff = "exec /usr/bin/python3 -B /m7/grade-in-guest.py"
        if script.count(handoff) != 1:
            raise ValueError("unsupported Linux image entry")
        setup = ("export HOME=/tmp/home PATH=/m7:/usr/bin:/early\nmkdir -p /tmp/home /sys/fs/cgroup\n"
                 "/early/ip link set lo up\n")
        (job / "check.sh").write_text(script.replace(handoff, setup + handoff))
        image = a.image / "grade-boot"
        command = [sys.executable, str(ROOT / "tools/qemu-placement.py"), "--count", "8",
                   "--affinity", "ordered", "--vcpu-map", cpus, "--accel", "kvm", "--prealloc", "off",
                   "--socket", job / "monitor", "--log", out / "placement.json", "--scenario", "linux-peer",
                   "--", "qemu-system-x86_64", "-enable-kvm", "-cpu", "host", "-smp", "8", "-m", "32768",
                   "-nodefaults", "-no-reboot", "-display", "none", "-serial", "stdio", "-net", "none",
                   "-kernel", image / "kernel", "-initrd", image / "initrd", "-append", "console=ttyS0 rdinit=/init panic=-1"]
        for tag, folder, mode in (("system", a.image / "grade-system", ",readonly=on"),
                                  ("job", job, ",readonly=on"), ("results", out, "")):
            command += ["-virtfs", f"local,path={folder},mount_tag={tag},security_model=none{mode}"]
        before = load_snapshot()
        peaks = {}
        with (out / "serial.log").open("wb") as log:
            with subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL) as proc:
                if a.experiment == "E5":
                    while proc.poll() is None:
                        sample_qemu(proc.pid, peaks)
                        try:
                            proc.wait(timeout=0.5)
                        except subprocess.TimeoutExpired:
                            continue

        after = load_snapshot()
        placement = read(out / "placement.json") if (out / "placement.json").is_file() else {}
        report = placement.get("contention", {}) | {"qemu_pid":placement.get("qemu_pid")}
        load = assess_load(before, after, report, 8)
        save(out / "host-span.json", dict(before=before, after=after))
        if a.experiment == "E5" and load.get("qemu_cpu_ns") is None:
            if all(isinstance(report.get(k), int) for k in ("qemu_user_ns", "qemu_system_ns")):
                load["qemu_cpu_ns"] = report["qemu_user_ns"] + report["qemu_system_ns"]
        load.update(peaks)
        save(out / "load.json", load)
        save(out / "deployment.json", dict(deployment=DEPLOYMENT, memory_mib=32768, vcpus=8,
             window="QEMU launch to exit", guest_kernel_sha256=digest_file(image/"kernel"),
             initrd_sha256=digest_file(image/"initrd"), runtime_base_sha256=base_digest,
             runtime_sha256=digest_file(runtime) if added_libraries else base_digest,
             added_libraries=added_libraries, binaries=binaries))
        if proc.returncode or not (out / "guest-exit").is_file():
            return proc.returncode or 1
        return int((out / "guest-exit").read_text()) or int(placement.get("assigned") != list(map(int, cpus.split(","))))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--experiment", choices=("E0", "E3", "E5"), required=True)
    p.add_argument("--side", required=True)
    p.add_argument("--image", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--counts", nargs="+", type=int)
    p.add_argument("--repeat", type=int, default=1)
    trace = p.add_mutually_exclusive_group()
    trace.add_argument("--plan-name")
    trace.add_argument("--plan", type=Path)
    p.add_argument("--timeout", type=int, required=True)
    sys.exit(run(p.parse_args()))
