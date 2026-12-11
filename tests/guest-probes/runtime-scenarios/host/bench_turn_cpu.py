"""Run trace_scale.py with per-vCPU schedstat samples and guest clock anchors.

Pass the usual trace_scale.py arguments, using a turn-profile kernel. The
emulator shim observes the existing serial stream without stopping the VM.
With --scratch-spans, a fresh turns.raw in the output directory receives
component rows. Serial markers identify the byte ranges read by tools/block-volume-cpu.py.
"""
import argparse
import csv
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time


def sample(pid, output, stop):
    tasks = Path(f"/proc/{pid}/task")
    cpus = {}
    with output.open("x") as stream:
        rows = csv.writer(stream)
        rows.writerow(("host_ns", "cpu", "run_ns", "runqueue_ns", "state", "wchan"))
        while not stop.is_set():
            if len(cpus) < 8:
                for task in tasks.glob("*/comm"):
                    try:
                        match = re.fullmatch(r"CPU (\d+)/(?:KVM|TCG)", task.read_text().strip())
                    except FileNotFoundError:
                        continue
                    if match:
                        cpus[int(match[1])] = task.with_name("schedstat")
            for cpu, path in cpus.items():
                start = time.monotonic_ns()
                try:
                    run, wait, _ = path.read_text().split()
                    state = path.with_name("stat").read_text().rsplit(") ", 1)[1][0]
                    channel = path.with_name("wchan").read_text().strip() if state != "R" else ""
                except (FileNotFoundError, ProcessLookupError):
                    return
                rows.writerow(((start + time.monotonic_ns()) // 2, cpu, run, wait, state, channel))
            stream.flush()
            stop.wait(.01)


def medium_calibration(directory):
    samples = []
    with tempfile.TemporaryFile(dir=directory) as file:
        for n in range(12):
            file.seek(n * 4096)
            file.write(bytes(4096))
            file.flush()
            start = time.monotonic_ns()
            os.fdatasync(file.fileno())
            samples.append(time.monotonic_ns() - start)
    return samples


def emulator(args):
    real = os.environ["TURN_REAL_EMULATOR"]
    if "-qmp" not in args:
        os.execv(real, [real, *args])
    output = Path(os.environ["TURN_COUNTER_DIR"])
    # The official runner owns its original configuration. Only this
    # diagnostic VM receives the additional per-turn observations.
    prefix = "name=opt/agent-os/config,file="
    index = next(i for i, arg in enumerate(args) if arg.startswith(prefix))
    source = Path(args[index][len(prefix):].replace(",,", ","))
    config = Path(os.environ["TURN_DIAGNOSTIC_CONFIG"])
    switches = b"\nTRACE_TURN_DETAIL=1\nTURN_PROFILE_COSTS=1\n"
    tmpfs = os.environ.get("TURN_VOLUME_TMPFS")
    medium = {}
    for index_disk, arg in enumerate(args):
        if not arg.startswith("file=") or ",format=raw," not in arg:
            continue
        original, options = arg[5:].split(",format=raw,", 1)
        volume = Path(original.replace(",,", ","))
        scratch = "id=d1" in options.split(",") and os.environ.get("TURN_SCRATCH_SPANS") == "1"
        if tmpfs:
            size = volume.stat().st_size
            volume = Path(tmpfs) / volume.name
            with volume.open("xb") as image:
                image.truncate(size)
        if scratch:
            volume = Path(tmpfs or output) / "turns.raw"
            with volume.open("xb") as image:
                image.write(b"agent-turn-trace-v1\n")
                image.truncate(1024**3)
            switches += b"TURN_TRACE_SCRATCH=1\n"
        options_id = next(k[3:] for k in options.split(",") if k.startswith("id="))
        medium[options_id] = {"path": str(volume), "filesystem": subprocess.check_output(
            ["stat", "-f", "-c", "%T", volume], text=True).strip()}
        if options_id == "d0":
            medium["fdatasync_ns"] = medium_calibration(volume.parent)
        args[index_disk] = "file=" + str(volume).replace(",", ",,") + ",format=raw," + options
    (output / "medium.json").write_text(json.dumps(medium, indent=2) + "\n")
    config.write_bytes(source.read_bytes().rstrip(b"\n") + switches)
    args[index] = prefix + str(config).replace(",", ",,")
    stop = threading.Event()
    # QEMU uses the executable name for every host thread by default.
    with subprocess.Popen([real, *args, "-name", "guest=agent,debug-threads=on"],
                          stdout=subprocess.PIPE) as process:
        reader = threading.Thread(target=sample, args=(process.pid, output / "vcpu.csv", stop))
        reader.start()
        try:
            tail = b""
            with (output / "clock.csv").open("x") as stream:
                rows = csv.writer(stream)
                rows.writerow(("guest_ns", "host_ns"))
                while data := os.read(process.stdout.fileno(), 65536):
                    at = time.monotonic_ns()
                    lines, _, tail = (tail + data).rpartition(b"\n")
                    for match in re.finditer(rb"(?m)^agent.clock (\d+)\r?$", lines):
                        rows.writerow((int(match[1]), at))
                        stream.flush()
                    sys.stdout.buffer.write(data)
                    sys.stdout.buffer.flush()
        finally:
            stop.set()
            reader.join()
        return process.wait()


if __name__ == "__main__":
    if sys.argv[1:2] == ["--emulator"]:
        sys.exit(emulator(sys.argv[2:]))
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--medium", choices=("original", "tmpfs"), default="original")
    parser.add_argument("--scratch-spans", action="store_true")
    options, arguments = parser.parse_known_args()
    output = Path(arguments[arguments.index("--out") + 1]).resolve()
    real = shutil.which("qemu-system-x86_64")
    with tempfile.TemporaryDirectory() as temp, tempfile.TemporaryDirectory(
        dir="/dev/shm" if options.medium == "tmpfs" else temp
    ) as volume_dir:
        shim = Path(temp) / "qemu-system-x86_64"
        shim.write_text("#!/bin/sh\nexec " + shlex.join(
            [sys.executable, str(Path(__file__).resolve()), "--emulator"]) + ' "$@"\n')
        shim.chmod(0o700)
        root = Path(__file__).resolve().parents[4]
        env = dict(os.environ, PATH=temp + os.pathsep + os.environ["PATH"],
                   TURN_REAL_EMULATOR=real, TURN_COUNTER_DIR=str(output),
                   TURN_SCRATCH_SPANS="1" if options.scratch_spans else "0",
                   TURN_DIAGNOSTIC_CONFIG=str(Path(temp) / "turn-detail.conf"))
        if options.medium == "tmpfs":
            env["TURN_VOLUME_TMPFS"] = volume_dir
        result = subprocess.call([sys.executable, str(root / "tests/host/agents/trace_scale.py"),
                                  *arguments], env=env)
        recording = Path(volume_dir) / "turns.raw"
        if recording.is_file():
            subprocess.run(["cp", "--sparse=always", recording, output / "turns.raw"], check=True)
        sys.exit(result)
