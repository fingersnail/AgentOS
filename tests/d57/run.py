"""Run the six D57 cases in fresh, independently reproducible guest boots."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from collections import Counter

from benchmarks.diagnostics import MissingEntry, boot, boot_status, case_parser, record_cases, save
from d55.checks import expect
from d57 import checks
from q1.delay_audit import FIXED_TASK_PLANS, audit_calls, gateway_plans
from q1.fixed_gateway import fixed_endpoint
from q1.provider_trace import read_provider_trace
from q1.grading import references
from q1.terminalbench import CACHE, SUITE, catalog, scale_batch
from q1.workloads import reply_content, request
from benchmarks.artifacts import digest_file

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
HEAP = "d57-heap-usage"
STORE = "d57-store-usage"
ACTIVITY = "d55-activity-usage"
SWAP = "d55-swap-usage"
CASES = {
    "wake-windows": ("test-d57-wake", STORE, HEAP, ACTIVITY, "bench-q2"),
    "gateway-batches": ("test-d57-gateway", STORE, HEAP, ACTIVITY, "m4-demo"),
    "stream-page": ("test-d57-page", HEAP),
    "linux-process": ("test-d57-linux", HEAP, ACTIVITY, "linux-compat"),
    "swap-release": ("test-d57-swap", HEAP, SWAP),
    "stream-depth": ("test-d57-depth",),
}


def interactive(args, folder, name, config, **settings):
    path = folder / "request.json"
    save(path, dict(kernel=str(args.kernel), entry=CASES[name][0], folder=str(folder),
                    timeout=args.timeout, config=str(config), accel=args.accel, case=name,
                    runner=getattr(args, "runner", None), **settings))
    with (folder / "driver.log").open("w") as log:
        result = subprocess.run(["node", str(HERE / "interactive.mjs"), str(path)], cwd=ROOT,
                                stdout=log, stderr=subprocess.STDOUT, timeout=args.timeout + 30)
    trace = folder / "serial.log"
    serial = trace.read_text(errors="replace") if trace.exists() else ""
    if result.returncode:
        detail = (folder / "driver.log").read_text(errors="replace")[-1200:]
        try:
            boot_status(serial, result.returncode, CASES[name])
        except ValueError as exc:
            raise ValueError(f"{exc} ({detail.strip()})") from exc
    return serial


def gateway_workload(cache):
    task_map = catalog(cache)
    tasks = scale_batch(task_map, SUITE, 17, 128)
    batches = [[request(task, i + 128 * batch, 0, True) for i, task in enumerate(tasks)] for batch in range(3)]
    return tasks, batches


def gateway(args, folder, report):
    tasks, batches = gateway_workload(args.cache)
    with tempfile.TemporaryDirectory(dir=folder) as tmp:
        tmp = Path(tmp)
        pack = os.environ.get("AGENT_OS_LINUX_TOOLS")
        tools = Path(pack) if pack else tmp / "toolbox"
        if not pack:
            subprocess.run([sys.executable, "-B", ROOT / "tests/host/linux/toolbox.py", tools], check=True)
        files = {name: str((tools / name).resolve(strict=True)) for name in ("linux-tools.pack", "linux-tools.json")}
        report["toolbox_sha256"] = {name: digest_file(Path(path)) for name, path in files.items()}
        with fixed_endpoint(folder, tmp, "none", 17, None, args.timeout) as (port, recorder):
            # Keep the config named in the reproduction receipt after the provider exits.
            switches = {"MODEL_IN_FLIGHT": 128, "OBJECT_GC": 1}
            config = folder / "boot.cfg"
            config.write_bytes(recorder.guest_config(tmp, switches, port=port).read_bytes())
            serial = interactive(args, folder, "gateway-batches", config, batches=batches, files=files,
                                 drain=f"http://127.0.0.1:{port}/drain")
    verify_gateway(folder, tasks, batches, serial, len(recorder.calls), report, save_audit=True)


def verify_gateway(folder, tasks, batches, serial, recorded, report, *, save_audit=False):
    answers = references()
    seen = set()
    all_outputs = []
    report["batches"] = []
    for i, batch in enumerate(batches, 1):
        outputs = json.loads((folder / f"batch-{i}.json").read_bytes())
        expect([row["id"] for row in outputs], [row["id"] for row in batch], f"batch {i} message ids")
        for row, task in zip(outputs, tasks, strict=True):
            if not row.get("message") or row["message"] in seen:
                raise ValueError(f'non-unique original message for task {row["id"]}')
            seen.add(row["message"])
            actual = reply_content(row["reply"])
            expect(actual.encode(), answers[task.name]["text"].encode(), f'batch {i} task {row["id"]} reply')
        all_outputs.extend(outputs)
        report["batches"].append({"submitted": len(batch), "replied": len(outputs)})
    populations = Counter(task.name for task in tasks * 3)
    # Frozen recordings and bound-tools-v1 group tools into different model turns.
    plans = gateway_plans(read_provider_trace(folder / "provider.jsonl"), FIXED_TASK_PLANS)
    planned = sum(count * (2 + plans[task]["worker_tool_calls"] + plans[task]["max_final_replies"])
                  for task, count in populations.items())
    _, audit = audit_calls(folder, planned, recorded=recorded, task_plans=FIXED_TASK_PLANS,
                           expected_messages=populations, guest_outputs=all_outputs)
    expect(audit["final_reply_distribution"], {name: {"1": count} for name, count in populations.items()},
           "Q147 one worker final reply per guest message")
    if save_audit:
        save(folder / "delay-audit.json", audit)
    report["provider_calls"] = recorded
    report["replay"] = json.loads((folder / "replay.json").read_bytes())
    expect(report["replay"], {"originals": len(seen), "replies": len(seen)}, "reconnected conversation history")
    checks.repeated(serial, "gateway-batches", report)
    return audit


def swap(args, folder, report):
    errors = []
    for disk, case in ((True, "swap-release"), (False, "swap-no-disk")):
        try:
            serial = boot(args, folder / case, "test-d57-swap", disks="both" if disk else "none",
                          config="OBJECT_GC=1\n",
                          files={"d57-mode": case}, extra_entries=CASES["swap-release"][1:] if disk else (SWAP,))
            checks.swap_run(serial, disk, report)
            report.setdefault("modes", {})[case] = {"status": "PASS"}
        except Exception as exc:
            status = "SKIP" if isinstance(exc, MissingEntry) else "FAIL"
            report.setdefault("modes", {})[case] = {"status": status, "reason": str(exc)}
            errors.append((status, f"{case} {exc}"))
    if errors:
        reason = " / ".join(message for _, message in errors)
        if all(status == "SKIP" for status, _ in errors):
            raise MissingEntry(reason)
        raise ValueError(reason)


def run_case(args, name, folder, report):
    entry, *extra = CASES[name]
    if name == "wake-windows":
        config = folder / "boot.cfg"
        params = dict(agents=10000, subscriptions=2, rate=1000000, fanout=64, events=1024,
                      burst=1, continuous=1, pipeline=1)
        config.write_text("OBJECT_GC=1\nBENCH_CASE=q2-agents\nBENCH_SEED=17\nBENCH_VARIANT=full\nBENCH_TRACE=disk\n"
                          + "BENCH_PARAMS=" + json.dumps(params, separators=(",", ":")) + "\n")
        checks.repeated(interactive(args, folder, name, config), name, report)
    elif name == "gateway-batches":
        gateway(args, folder, report)
    elif name == "swap-release":
        swap(args, folder, report)
    elif name == "linux-process":
        program = folder / "fork-wait"
        subprocess.run([os.environ.get("CC", "cc"), "-O2", "-static", str(HERE / "fork_wait.c"), "-o", str(program)], check=True)
        case = dict(argv=["/bin/d57"], envp=[], files={"program": "/bin/d57"}, late={}, workers=1)
        serial = boot(args, folder / "guest", entry, config="OBJECT_GC=1\n",
                      files={"program": program, "case": json.dumps(case)}, extra_entries=extra)
        # The last barrier is reached only after every waitpid returned the right PID/status.
        lines = [json.loads(line.removeprefix("linux-compat: ")) for line in serial.splitlines()
                 if line.startswith("linux-compat: {")]
        expect(len(lines), 1, "Linux process result")
        expect((lines[0]["status"], bytes(lines[0]["bytes"])), (0, b"waited 3000\n"), "Linux process exit")
        checks.linux_loop(serial, report)
    else:
        serial = boot(args, folder / "guest", entry, config="OBJECT_GC=1\n", extra_entries=extra)
        (checks.page_loop if name == "stream-page" else checks.depth)(serial, report)


def main(argv):
    parser = case_parser("d57", __doc__, CASES, 600)
    parser.add_argument("--audit-gateway", type=Path, metavar="RECORDING",
                        help="check an existing gateway-batches recording and print its audit without booting")
    parser.add_argument("--cache", type=Path, default=CACHE, help="pinned Q1 Terminal-Bench inputs")
    args = parser.parse_args(argv)
    if args.audit_gateway:
        folder = args.audit_gateway
        tasks, batches = gateway_workload(args.cache)
        expect(json.loads((folder / "request.json").read_bytes())["batches"], batches, "recorded gateway inputs")
        recorded = len(json.loads((folder / "model/calls.json").read_bytes())["calls"])
        report = {}
        audit = verify_gateway(folder, tasks, batches, (folder / "serial.log").read_text(), recorded, report)
        print(json.dumps(dict(audit=audit, observations=report), ensure_ascii=False, indent=2))
        return 0
    selected = [name for name in CASES if not args.case or name in args.case]
    if args.list:
        for name in selected:
            print(name, *CASES[name])
        return 0
    if args.timeout <= 0:
        parser.error("timeout must be positive")
    if not args.kernel:
        from d57.build import build
        args.kernel = build()
    args.kernel = args.kernel.resolve(strict=True)
    args.cache = args.cache.resolve()
    return record_cases(parser, args, selected,
                        lambda name, folder, sha, row: run_case(args, name, folder, row),
                        lambda name: ["--cache", str(args.cache)] if name == "gateway-batches" else [])
