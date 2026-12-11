"""Verify the two recorded D35 groups using the same checks as the M7 suite."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from benchmarks.core import ROOT
from q1.m7_run import verify_wakes
from q1.metrics import read
from q1_trace import write


def main(argv):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--source",required=True,type=Path)
    p.add_argument("--kernel",required=True,type=Path)
    p.add_argument("--out",required=True,type=Path)
    a = p.parse_args(argv)
    a.out.mkdir(parents=True,exist_ok=True)
    folder = Path(tempfile.mkdtemp(prefix="wakes-",dir=a.out.resolve()))
    plan = folder/"input.json"
    receipt = dict(source=str(a.source.resolve()),folder=str(folder),status="PENDING")
    write(a.out/"receipt.json",receipt)
    try:
        subprocess.run([sys.executable,"-B","tests/q1_trace.py","convert","--source",a.source.resolve(),"--regression",
                        "--agents","3","--out",plan],cwd=ROOT,check=True)
        with a.kernel.open("rb") as f:
            receipt["kernel_sha256"] = hashlib.file_digest(f,"sha256").hexdigest()
        subprocess.run(["node","tests/run-scenarios.mjs","--kernel",a.kernel.resolve(),"--timeout","600","q2-trace-wakes"],
                       env=dict(os.environ,Q1_WAKE_TRACE=str(plan),Q1_WAKE_RESULTS=str(folder)),cwd=ROOT,check=True)
        verify_wakes(plan,folder)
        receipt["status"] = "PASS"
    except (OSError,ValueError,subprocess.CalledProcessError) as exc:
        receipt.update(status="FAIL",reason=str(exc))
    if (folder/"wake-check.json").is_file():
        receipt["counts"] = read(folder/"wake-check.json")
    write(a.out/"receipt.json",receipt)
    print(receipt["status"],folder,receipt.get("reason",""))
    return int(receipt["status"]!="PASS")
