"""Measure a real failed Linux run, local configuration repair and fresh restart."""
import importlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from time import monotonic_ns as now


def worker(spec, root):
    p, seed = spec["params"], spec["seed"]
    recompute_start = now()
    blocks = [sum((seed+i+j) % 65521 for j in range(p["work"])) % 65521 for i in range(p["blocks"])]
    recompute_end = now()
    state = {"compute_start_ns": recompute_start, "compute_end_ns": recompute_end, "values": blocks, "ids": [f"{os.getpid()}/{i}" for i in range(len(blocks))]}
    total = sum(blocks)
    sys.path.insert(0, str(root))
    try:
        if p["failure"] == "command":
            value = int(subprocess.check_output([root / "finish", root / "finish.sh", str(total)], text=True))
        elif p["failure"] == "dependency":
            value = importlib.import_module("m5_fixture_dependency").finish(total)
        elif p["failure"] == "file":
            value = total + int((root/"finish-value.txt").read_text())
        else:
            table = json.loads((root / "interfaces.json").read_text())
            module = importlib.import_module(table["finish"])
            value = module.finish(total)
    except (FileNotFoundError, ModuleNotFoundError, KeyError) as exc:
        state.update(error=type(exc).__name__, missing_ns=now())
        print(json.dumps(state))
        return 23
    print(json.dumps({**state, "result": value, "finished_ns": now()}))
    return 0


def run(spec, root):
    failure = spec["params"]["failure"]
    module = "def finish(value):\n    return value + 7\n"
    if failure == "interface":
        (root / "provider.py").write_text(module)
        (root / "interfaces.json").write_text("{}")
    def attempt(expected):
        proc = subprocess.run([sys.executable, "-I", "-B", __file__, "worker", str(root)],
                              input=json.dumps(spec), text=True, capture_output=True)
        if proc.returncode != expected:
            raise RuntimeError(f"expected exit {expected}, observed {proc.returncode}: {proc.stderr} {proc.stdout}")
        return json.loads(proc.stdout)
    start = now()
    first = attempt(23)
    failed_exit = now()
    if failure == "command":
        (root / "finish.sh").write_text('printf "%s\\n" "$(($1+7))"\n')
        (root / "finish").symlink_to("/bin/sh")
    elif failure == "dependency":
        (root / "m5_fixture_dependency.py").write_text(module)
    elif failure == "file":
        (root / "finish-value.txt").write_text("7\n")
    else:
        (root / "interfaces.json").write_text(json.dumps({"finish": "provider"}))
    patched = now()
    resumed = now()
    second = attempt(0)
    return [{"kind": "recovery", "failure": failure, "cause": first["error"], "start_ns": start,
             "missing_ns": first["missing_ns"], "failed_exit_ns": failed_exit, "patched_ns": patched, "resumed_ns": resumed,
             "finished_ns": second["finished_ns"], "linux_host": True,
             "interpreter_ready_ns": second["compute_start_ns"], "recompute_end_ns": second["compute_end_ns"],
             "original": first["ids"], "used": second["ids"],
             "before": first["values"], "after": second["values"], "result": second["result"]},
            {"kind": "outcome", "result": second["result"], "reply": "", "input_tokens": 0, "output_tokens": 0}]


if __name__ == "__main__":
    ready = now()
    spec = json.load(sys.stdin)
    if sys.argv[1] == "worker":
        sys.exit(worker(spec, Path(sys.argv[2])))
    with tempfile.TemporaryDirectory(prefix="m5-repair-") as d:
        rows = run(spec, Path(d))
        print(json.dumps(dict(ready_ns=ready,rows=rows) if sys.argv[1]=="motivation" else rows))
