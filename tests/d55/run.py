"""Run the D55 catalogue on a single diagnostics ELF; write a per-case result."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import sys

from d55 import checks
from d53.trace import chosen
from benchmarks.diagnostics import MIB, boot, case_parser, old_contents, record_cases

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
CASES = {case["name"]: case for case in json.loads((HERE / "cases.json").read_text())}
PUBLISHED = Path("/share/Projects/Harness芯片/agents/lineage_3dc4cc989cdf/residents/"
                 "resident_0be3af519196/workspace/trace_anonymization_20261117/git-publication")


@contextmanager
def mock(folder):
    command = ["node", "tests/mock-model.mjs", "tests/host/harness/fixtures/tool-rounds.json",
               "--port", "0", "--record", str(folder / "model.jsonl")]
    with (folder / "mock.stderr").open("w") as errors, subprocess.Popen(
            command, cwd=ROOT, stdout=subprocess.PIPE, stderr=errors, text=True) as process:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                if not selector.select(10):
                    raise RuntimeError("mock model did not start in 10 seconds")
            line = process.stdout.readline().strip()
            match = re.fullmatch(r"mock model listening at http://127\.0\.0\.1:(\d+)/v1/chat/completions", line)
            if not match:
                raise ValueError(f"expected mock model address, got {line!r}")
            yield f"MODEL_BASE_URL=http://10.0.2.2:{match[1]}/v1\nMODEL_NAME=mock\n"
        finally:
            process.terminate()


def memory(a, folder, sha, report):
    index = a.trace_run
    if not index:
        run = folder / "q1"
        cmd = [sys.executable, "-B", "tests/bench.py", "q1", "trace", "--size", "10000", "--side", "guest",
               "--warmup", "0", "--repeat", "1", "--kernel", str(a.kernel), "--out", str(folder),
               "--checkpoint-dir", str(run), "--timeout", str(a.trace_timeout)]
        if a.trace:
            cmd.extend(("--trace", str(a.trace)))
        else:
            cmd.extend(("--source", str(a.source)))
        env = dict(os.environ, D55_TRACE_PAGING="1", AGENT_OS_BASE_STACK_TRACE="1")
        with (folder / "q1.log").open("w") as log:
            result = subprocess.run(cmd, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
        index = run / "run.json"
        if not index.is_file():
            raise ValueError(f"Q1 launcher exit {result.returncode}: " +
                             (folder / "q1.log").read_text(errors="replace")[-480:])
    report["run"] = str(index)
    trial_dir, trial = next(chosen(index, sha, 10000))
    raw = trial_dir / "d55-uart.log"
    if raw.is_file() and trial.get("status") not in ("MEASURED", "PASS"):
        serial = raw.read_text(errors="replace")
        if checks.missing_entry(serial, "bench-q1-trace"):
            raise checks.MissingEntry("缺入口：bench-q1-trace")
        panic = re.search(r"^panic:[^\n]*\n[^\n]*", serial, re.MULTILINE)
        if panic:
            raise ValueError("10,000-identity replay stopped: " + " ".join(panic[0].splitlines()))
    checks.trace_memory(index, sha, report)


def run_case(a, case, folder, sha, report):
    name, entry = case["name"], case["entry"]
    if "workload" in case:
        mode = case["workload"]
        files = {"d55-workload": mode, "test-sessions": "32"}
        guest = folder / "guest"
        if mode == "harness":
            with mock(folder) as config:
                serial = boot(a, guest, entry, trace=True, files=files, config=config, extra_entries=("harness-model",))
        else:
            serial = boot(a, guest, entry, trace=True, files=files)
        checks.publish(serial, mode, guest / "block.bin", report)
    elif name == "old-disk":
        size = a.old_disk.stat().st_size if a.old_disk else 64 * MIB
        blank = boot(a, folder / "blank", entry, disks="system", size=size)
        guest = folder / "old"
        serial = boot(a, guest, entry, disks="system", old=True, trace=True)
        checks.cold(blank, serial, guest / "block.bin", report)
    elif name == "no-disk":
        serial = boot(a, folder / "ordinary", entry, disks="none")
        report["ordinary"] = checks.ordinary(serial)
        checks.resident(boot(a, folder / "idle", "test-d55-resident", disks="none"), report)
    elif name == "swap-reload":
        serial = boot(a, folder / "guest", entry, extra_entries=("d55-swap-usage",))
        checks.swap(serial, report)
    elif name == "trace-memory":
        memory(a, folder, sha, report)
    else:
        mode = case["mode"]
        serial = boot(a, folder / "guest", entry, files={"d55-child-mode": mode}, extra_entries=("d55-activity-usage",))
        checks.children(serial, mode, report)


def main(argv):
    parser = case_parser("d55", __doc__, CASES, 180)
    parser.add_argument("--old-disk", type=Path, help="old volume, copied before boot")
    parser.add_argument("--trace-timeout", type=int, default=1800)
    inputs = parser.add_mutually_exclusive_group()
    inputs.add_argument("--trace-run", type=Path, help="use an existing D53-compatible run.json with paging counters")
    inputs.add_argument("--trace", type=Path, help="preconverted D31 10,000-identity input")
    inputs.add_argument("--source", type=Path, default=PUBLISHED, help="D31 published checkout")
    a = parser.parse_args(argv)
    selected = [name for name in CASES if not a.case or name in a.case]
    if a.list:
        for name in selected:
            print(name, CASES[name]["entry"])
        return 0
    if min(a.timeout, a.trace_timeout) < 1:
        parser.error("timeouts must be positive")
    if not a.kernel:
        built = subprocess.check_output([sys.executable, "-B", "tests/guest-probes/build.py",
                                         "--d55", "--features", ""], cwd=ROOT, text=True)
        a.kernel = Path(built.strip())
    a.kernel = a.kernel.resolve(strict=True)
    for key in ("source", "trace", "trace_run", "old_disk"):
        value = getattr(a, key)
        if value is not None:
            setattr(a, key, value.resolve())

    def options(name):
        flags = ["--trace-timeout", str(a.trace_timeout)]
        if name == "old-disk" and a.old_disk:
            flags.extend(("--old-disk", str(a.old_disk)))
        if name == "trace-memory":
            for key in ("trace_run", "trace", "source"):
                value = getattr(a, key)
                if value:
                    flags.extend(("--" + key.replace("_", "-"), str(value)))
                    break
        return flags

    return record_cases(parser, a, selected,
                        lambda name, folder, sha, row: run_case(a, CASES[name], folder, sha, row), options)
