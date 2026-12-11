"""Run one guest with private fw_cfg values and check its serial contract."""
from pathlib import Path
import re
import subprocess
import tempfile

from tls_fixture import write_config

RUN = Path(__file__).resolve().with_name("run-qemu.sh")


def boot(args, scenario, settings, required, sentinel=None):
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory) / "boot.conf"
        write_config(config, settings)
        cmd = [str(RUN), "--scenario", scenario, "--no-forward", "--timeout", "35",
               "--accel", args.accel, "--config", str(config)]
        if args.kernel:
            cmd.extend(["--kernel", str(args.kernel.resolve())])
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if sentinel and sentinel.encode() in proc.stdout:
        raise SystemExit(f"{scenario}: credential appeared in guest or launcher output")
    output = proc.stdout.decode(errors="replace").splitlines()
    for line in output:
        if line.startswith((scenario + ":", "run-qemu:", "panic:", "exception:", "agent-os:")):
            print(line)
    if proc.returncode or not all(marker in output for marker in [*required, scenario + ": ok"]):
        raise SystemExit(f"{scenario}: incomplete guest scenario")
    metrics = scenario + r": handshake_ns=[1-9]\d* write_bytes=[1-9]\d* read_bytes=[1-9]\d*"
    if not any(re.fullmatch(metrics, line) for line in output):
        raise SystemExit(f"{scenario}: missing guest measurements")
