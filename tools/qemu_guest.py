"""Build run-qemu.sh arguments and consume one private guest serial stream."""
import os
from pathlib import Path
import signal
import subprocess
import threading
import time

ROOT = Path(__file__).resolve().parents[1]


def command(kernel, scenario, *, cpus, timeout, disk=None, scratch=None, memory=None,
            config=None, affinity=None, accel="kvm", extra=()):
    argv = [ROOT / "tools/run-qemu.sh", "--kernel", kernel, "--scenario", scenario,
            "--no-forward", "--accel", accel, "--smp", str(cpus), "--timeout", str(timeout)]
    for flag, value in (("--disk", disk), ("--scratch-disk", scratch), ("--memory-mib", memory),
                        ("--config", config), ("--vcpu-affinity", affinity)):
        if value is not None:
            argv.extend([flag, str(value)])
    return [*argv, *extra]


def collect(argv, *, timeout, marker, on_line, stderr=subprocess.STDOUT, env=None):
    """Deliver each serial line without its terminator. Drain through exit after the marker."""
    start = time.monotonic_ns()
    with subprocess.Popen(argv, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=stderr,
                          text=True, start_new_session=True) as guest:
        def stop():
            try:
                os.killpg(guest.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        deadline = threading.Timer(timeout, stop)
        deadline.start()
        complete = False
        try:
            for raw in guest.stdout:
                line = raw.rstrip("\r\n")
                if line == marker:
                    complete = True
                on_line(line)
            status = guest.wait()
        except BaseException:
            stop()
            raise
        finally:
            deadline.cancel()
            deadline.join()
    if status or not complete:
        raise RuntimeError(f"guest exit {status}, completion marker {marker!r} observed={complete}")
    return time.monotonic_ns() - start
