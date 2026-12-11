"""D51 placement checks and Q062 directed activity dispatch on the production gateway's CPU count."""
import csv
import json
import re
import tempfile
from pathlib import Path

from benchmarks.core import ROOT, require
from structural_sources import PY, module, only, quantile, run

VCPUS = 8


def linux_probe(path, kernel, sample, exe, args, *, extra=None, accel="kvm"):
    case = path / "case.json"
    case.write_text(json.dumps(dict(argv=["/bin/probe", *args], envp=[], files={"program": "/bin/probe"},
                                    workers=2, late={}, profile=False)))
    rc = run(path, sample, ["tools/run-qemu.sh", "--kernel", kernel, "--scenario", "linux-compat",
                            "--smp", VCPUS, "--accel", accel, "--vcpu-affinity", "ordered",
                            "--no-forward", "--timeout", 90, "--file", f"program={exe}",
                            "--file", f"case={case}", "--placement-log", path / "placement.json"],
             extra=extra, timeout=105)
    require(rc == 0, "Linux 亲和探针未完成")
    lines = (path / sample["commands"][-1]["log"]).read_text().splitlines()
    row = only(json.loads(line.removeprefix("linux-compat: ")) for line in lines
               if line.startswith("linux-compat: {"))
    output = bytes(row["bytes"]).decode().strip()
    if row["status"] == 77 and output.startswith("affinity prerequisite: "):
        raise ValueError("前提未满足（D51） " + output)
    require(row["status"] == 0 and not row["dropped"], "Linux 探针失败或丢样：" + output)
    return output


def wake_receipt(folder):
    capture = only(folder.glob("*/guest.bin"))
    decoder = module("dispatch_wake", ROOT / "tools/measurements/t0170/wake.py")
    events, stop = decoder.read(capture)  # Requires all eight lanes, zero lost and the end marker.
    pending = set()
    claims = 0
    for _, cpu, kind, ticket, info in events:
        if kind == "enqueue":
            key = (info & 0xffffffff, ticket)
            require(key not in pending, "载体重复入队")
            pending.add(key)
        elif kind == "claim":
            key = (cpu, ticket)
            require(key in pending, "载体领取缺少对应入队")
            pending.remove(key)
            claims += 1
    return dict(file=str(capture.relative_to(folder.parent)), bytes=capture.stat().st_size,
                stop_ns=stop, carrier_claims=claims, pending_at_stop=sorted(pending))


def capacity_readings(serial, target, samples):
    totals = re.findall(rf"^dispatch-capacity {target} new (\d+)$", serial, re.M)
    refused = re.findall(rf"^dispatch-busy {target} new (\d+) (\d+)$", serial, re.M)
    if not totals and not refused:
        return {}  # Older Q062 kernels did not emit a capacity receipt.
    counts = {int(index): int(n) for index, n in refused}
    require(len(totals) == 1 and len(counts) == len(refused)
            and all(index < samples and n > 0 for index, n in counts.items())
            and sum(counts.values()) == int(totals[0]), "载体 Busy 计数不完整")
    return dict(busy_refusals=int(totals[0]), busy_by_sample=counts)


def dispatch(path, kernel, sample, smoke=False):
    # linux-compat has permanent per-CPU carriers. Its futex round trips prove
    # placement but do not enqueue a new carrier inside each observed window.
    with tempfile.TemporaryDirectory(dir=path) as tmp:
        exe = Path(tmp) / "sched_calls"
        require(run(path, sample, ["gcc", "-static", "-O2", "-pthread", ROOT / "tests/fixtures/linux/sched_calls.c",
                                   "-o", exe]) == 0, "编译 Linux 忙核探针失败")
        output = linux_probe(path, kernel, sample, exe, ["busy-dispatch"],
                             extra={"AGENT_OS_WAKE_CAPTURE": str(path / "wake")})
    windows = re.findall(r"^reading dispatch_window target=(\d+) begin=(\d+) end=(\d+)$", output, re.M)
    summary = re.search(r"^reading cpu=(\d+) target=(\d+) samples=16 wake_to_run_p50_ns=(\d+) p99_ns=(\d+)$",
                        output, re.M)
    require(output.endswith("ok busy-dispatch") and summary and summary.group(1, 2) == ("0", "1")
            and len(windows) == 16 and all(cpu == "1" and int(lo) <= int(hi) for cpu, lo, hi in windows),
            "忙核与发送核的放置或 16 个唤醒窗口不完整")
    sample["affinity"] = dict(sender=0, target=1, futex_windows=len(windows),
                              futex_p99_ns=int(summary[4]), wake=wake_receipt(path / "wake"))

    count = 16 if smoke else 1024
    script = ROOT / "tools/measurements/t0176/dispatch.py"
    for target, background in (("busy", "auto"), ("halted", "manual")):
        out = path / target
        rc = run(path, sample, [PY, "-B", script, kernel, out, "--samples", count, "--vcpus", VCPUS,
                                "--target", target, "--recipient", "new", "--background", background],
                 extra={"AGENT_OS_WAKE_CAPTURE": str(out / "wake")}, timeout=300)
        require(rc == 0, f"Q062 定向活动探针失败（{target}）")
        with (out / "activity.csv").open() as stream:
            rows = list(csv.DictReader(stream))
        require(len(rows) == count, f"Q062 {target} 样本数错误")
        delays = [int(row["running_ns"]) - int(row["enqueue_ns"]) for row in rows]
        p99_ms = quantile(delays) / 1e6
        serial = (out / f"{target}-new" / "serial.log").read_text()
        sample[target] = dict(samples=count, p99_ms=p99_ms, wake=wake_receipt(out / "wake"),
                              **capacity_readings(serial, target, count))
        if target == "busy":
            sample["values"]["dispatch"] = p99_ms
