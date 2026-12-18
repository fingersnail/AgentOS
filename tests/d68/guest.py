"""Collect the serial workload and QEMU process CPU between two guest gates."""
import json
import os
from pathlib import Path
import subprocess
import time

from benchmarks.host_state import LIMITS, assess, qemu_host, snapshot

ROOT = Path(__file__).resolve().parents[2]


def cpu_sample(pid):
    process = Path("/proc") / str(pid)
    stat = (process / "stat").read_text().rsplit(")", 1)[1].split()
    threads = {}
    for task in (process / "task").iterdir():
        try:
            threads[int(task.name)] = int((task / "schedstat").read_text().split()[0])
        except FileNotFoundError:
            # A departing thread is included in the process CPU tick fallback.
            threads = {}
            break
    return dict(pid=pid, started=stat[19], ticks=int(stat[11]) + int(stat[12]), threads=threads,
                host_ns=time.monotonic_ns())


def cpu_window(first, last):
    if first["started"] != last["started"] or first["pid"] != last["pid"]:
        raise ValueError("QEMU identity changed while the workload was running")
    if first["threads"] and first["threads"].keys() == last["threads"].keys():
        ns = sum(last["threads"][tid] - value for tid, value in first["threads"].items())
        source = "sum of QEMU thread schedstat runtimes"
    else:
        ns = (last["ticks"] - first["ticks"]) * 1_000_000_000 // os.sysconf("SC_CLK_TCK")
        source = "QEMU process user and system ticks"
    return dict(cpu_ns=ns, source=source, wall_ns=last["host_ns"] - first["host_ns"], first=first, last=last)


def run(directory, plan_path, kernel, linux_sum, cores, enabled, timeout, timing_cpus):
    # The registered runner supplies a reference binary for both engines.
    # Select boot files from the per-arm input passed to this guest.
    engine = json.loads(plan_path.read_bytes()).get("engine")
    if engine not in ("stream", "linux"):
        raise ValueError("unknown workload engine")
    config = directory / "boot.conf"
    config.write_text(f"SCHEDULER_POLICY=dependency\nagentos.wait_sched={int(enabled)}\n")
    command = [str(ROOT / "tools/run-qemu.sh"), "--scenario", "test-subscription-load", "--kernel", str(kernel),
               "--accel", "kvm", "--smp", str(cores), "--no-forward", "--timeout", str(timeout),
               "--memory-mib", "512",
               "--config", str(config), "--file", f"d68.json={plan_path}",
               "--placement-log", str(directory / "placement.json")]
    if engine == "linux":
        command += ["--file", f"d68-sum={linux_sum}"]
    if timing_cpus:
        command += ["--vcpu-map", ",".join(map(str, timing_cpus[:cores]))]
    (directory / "command.json").write_text(json.dumps(command))
    before = snapshot(directory)
    clocks, result, ok = [], None, False
    stderr = directory / "launcher.log"
    with stderr.open("wb") as errors, (directory / "serial.log").open("wb") as log:
        with subprocess.Popen(command, cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors) as proc:
            for line in proc.stdout:
                log.write(line)
                log.flush()
                line = line.strip()
                if line in (b"d68: begin", b"d68: end"):
                    expected = [b"d68: begin", b"d68: end"]
                    if len(clocks) >= 2 or line != expected[len(clocks)]:
                        raise ValueError("unexpected workload gate")
                    placement = next((json.loads(row.removeprefix(b"qemu-placement "))
                                      for row in stderr.read_bytes().splitlines() if row.startswith(b"qemu-placement ")), None)
                    if placement is None:
                        raise ValueError("QEMU did not publish its process identity before the gate")
                    clocks.append(cpu_sample(placement["qemu_pid"]))
                    proc.stdin.write(b"g")
                    proc.stdin.flush()
                elif line.startswith(b"d68: result "):
                    result = json.loads(line.removeprefix(b"d68: result "))
                elif line == b"test-subscription-load: ok":
                    ok = True
            status = proc.wait()
    after = snapshot(directory)
    with stderr.open("rb") as stream:
        host = qemu_host(stream)
    noise = assess(before, after, host, cores, LIMITS)
    (directory / "host.json").write_text(json.dumps(dict(before=before, after=after, qemu=host, d38=noise)))
    if status or not ok or len(clocks) != 2 or result is None:
        raise ValueError(f"guest exit {status}, {len(clocks)} gates, completion={ok}; see {directory}/serial.log")
    if timing_cpus and placement["assigned"] != timing_cpus[:cores]:
        raise ValueError("guest vCPU placement differs from preregistration")
    window = cpu_window(*clocks)
    (directory / "window.json").write_text(json.dumps(window))
    (directory / "guest.json").write_text(json.dumps(result))
    return result, window, noise["status"]
