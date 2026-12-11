#!/usr/bin/env python3
"""Pin one guest to the selected P-core slot and save its placement evidence."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from benchmarks.host_load import assess_load, cpu_sample

ROOT = Path(__file__).resolve().parents[3]


def snapshot():
    return dict(monotonic_ns=time.monotonic_ns(), cpu_sample=cpu_sample(),
                loadavg=os.getloadavg(), online_cpus=os.cpu_count())


def main(argv):
    launcher = str(ROOT / "tools/run-qemu.sh")
    if "--help" in argv or "-h" in argv:
        os.execv(launcher, [launcher, *argv])
    folder = Path(os.environ["REBUTTAL_ARM"])
    cpus = tuple(map(int, os.environ["REBUTTAL_CPUS"].split(",")))
    count = int(argv[argv.index("--smp") + 1]) if "--smp" in argv else 1
    if not 1 <= count <= len(cpus):
        raise ValueError("guest exceeds the registered slot")
    placement = folder / "placement.json"
    os.sched_setaffinity(0, cpus)
    if os.environ.get("AGENT_OS_REMOTE_WORKER") == "1" and os.environ.get("AGENT_OS_VM_RESERVED") != "1":
        reserve = str(ROOT / "tools/remote-vm-run.sh")
        os.execv(reserve, [reserve, sys.executable, __file__, *argv])
    before = snapshot()
    cmd = [launcher, *argv, "--accel", "kvm", "--vcpu-map",
           ",".join(map(str, cpus[:count])), "--placement-log", str(placement)]
    report = None
    with (folder / "launcher.stderr").open("wb") as log, subprocess.Popen(cmd, stderr=subprocess.PIPE) as proc:
        # The gateway signals the whole process group after the final guest response.
        signal.signal(signal.SIGTERM, lambda *_: None)
        for line in proc.stderr:
            log.write(line)
            if line.startswith(b"qemu-host "):
                report = json.loads(line.split(b" ", 1)[1])
            sys.stderr.buffer.write(line)
            sys.stderr.buffer.flush()
        rc = proc.wait()
    after = snapshot()
    (folder / "host-span.json").write_text(json.dumps(dict(before=before, after=after)))
    if report and placement.exists():
        placement_report = json.loads(placement.read_bytes())
        if rc and "qemu_pid" not in placement_report:
            return rc
        report["qemu_pid"] = placement_report["qemu_pid"]
        evidence = assess_load(before, after, report, count)
        (folder / "load.json").write_text(json.dumps(evidence))
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
