import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from .core import ROOT, require


def run_linux(spec, params, seed, args):
    script = ROOT / "tests/baselines" / (spec.case.split("-")[0] + ".py")
    started = time.monotonic_ns()
    proc = subprocess.Popen([sys.executable, "-B", script, spec.variant], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, start_new_session=True, text=True,
                            env={**os.environ, "TMPDIR": str(args.volume_dir)})
    try:
        out, err = proc.communicate(json.dumps({"params": params, "seed": seed}), timeout=args.timeout)
        require(proc.returncode == 0, f"{Path(script).name} exited {proc.returncode}: {err[-1400:]}")
        return json.loads(out), {"channel": "host", "linux_wall_ns": time.monotonic_ns() - started}
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
