"""Q507 cold Python child. Both guests use the same program and two allowed CPUs."""

from collections import Counter
import json
from pathlib import Path
import platform
import sys
from tempfile import TemporaryDirectory

from benchmarks import host_state
from benchmarks.artifacts import digest_file
from q1 import reference_guests as ref
from .images import ROOT, save


PROGRAM = """import json, os, subprocess, time
os.chdir('/app')
now = time.monotonic_ns
start = now()
child = subprocess.Popen(['python', '-c', 'pass'])
ready = now()
assert child.wait() == 0
stop = now()
print('ROOT_READY', json.dumps(dict(empty_ns=stop-start, first_popen_ns=ready-start)), flush=True)
"""


def linux_image():
    kernel = (
        Path.home()
        / ".cache/agent-os-linux-ext/boot"
        / ("vmlinuz-" + platform.release())
    )
    return dict(path=str(kernel), sha256=digest_file(kernel), system="linux")


def measure_first(folder, elf, cpus, timeout):
    linux = elf.get("system") == "linux"
    allowed = ",".join(str(v) for v in cpus[:2])
    task = "cancel-async-tasks"
    files, _, layout = ref.checked_files(ref.CACHE, task)
    argv = ref.checker_argv(task)
    argv[argv.index("-c") + 1] = PROGRAM
    with TemporaryDirectory(dir=folder) as directory:
        work = Path(directory)
        job = work / "job"
        (job / "app").mkdir(parents=True)
        ref.stage_tree(job, files, layout)
        ref.verifier_zip(ref.CACHE, job / "verifier.zip")

        def observed(command, log, seconds):
            if linux:
                command = [
                    sys.executable,
                    ROOT / "tools/qemu-placement.py",
                    "--socket",
                    work / "qmp",
                    "--count",
                    "2",
                    "--affinity",
                    "off",
                    "--accel",
                    "kvm",
                    "--prealloc",
                    "off",
                    "--",
                    *command,
                ]
            return ref.run_logged(["taskset", "-c", allowed, *command], log, seconds)

        before = host_state.snapshot(folder)
        if linux:
            record = ref.linux(work, job, folder, timeout, argv, runner=observed)
        else:
            record = ref.native(
                work,
                job,
                folder,
                Path(elf["path"]),
                timeout,
                task,
                argv,
                runner=observed,
            )
        after = host_state.snapshot(folder)
    with (folder / "console.log").open("rb") as stream:
        telemetry = host_state.qemu_host(stream)
    host = host_state.assess(before, after, telemetry, 2, host_state.LIMITS)
    save(
        folder / "startup.json",
        dict(
            result=record,
            before=before,
            after=after,
            qemu=telemetry,
            d38=host,
            cpus=cpus[:2],
            system="linux" if linux else "wagent",
        ),
    )
    if record["status"] != 0 or record["qemu_status"] != 0:
        raise ValueError("cold Python child failed: " + record["output"][-400:])
    (values,) = [
        json.loads(line[11:])
        for line in record["output"].splitlines()
        if line.startswith("ROOT_READY ")
    ]
    if not 0 < values["first_popen_ns"] <= values["empty_ns"]:
        raise ValueError("inconsistent guest child timestamps")
    return dict(
        status="OK",
        semantics=[],
        bins={k: Counter({v: 1}) for k, v in values.items()},
        host_class=host["status"],
        system="linux" if linux else "wagent",
    )
