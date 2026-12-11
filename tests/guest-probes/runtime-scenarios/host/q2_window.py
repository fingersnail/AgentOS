"""Bracket a single Q2 load on its private QEMU monitor and guest serial port."""
import json
import csv
import os
import shlex
import shutil
import signal
import sys
import struct
import subprocess
import time
from pathlib import Path
from statistics import median
from math import ceil


sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "tools"))
from qmp import Monitor


def record_address(elf, count):
    symbols = subprocess.check_output(["nm", "-nSC", elf], text=True)
    matches = [line.split() for line in symbols.splitlines() if line.endswith(" agent_base::kvm_wait::RECORDS")]
    if len(matches) != 1:
        raise ValueError("kernel ELF must retain the KVM steal-time symbol")
    address, size = (int(n, 16) for n in matches[0][:2])
    if address % 64 or size < 64 * count:
        raise ValueError("invalid KVM record layout")
    return address


def counters(qmp, cpus, address, dump):
    # Both snapshots are outside the timed work. Stopping this VM makes every
    # 64-byte KVM record stable, including its version and the preemption hint.
    qmp.call("stop")
    qmp.call("pmemsave", val=address, size=64 * len(cpus), filename=str(dump))
    data = dump.read_bytes()
    names = ["halt_wait_ns", "halt_poll_success_ns", "halt_poll_fail_ns"]
    # KVM exports a different set of exit counters on different hosts.
    optional = ["exits", "pause_loop_exits", "ple_exits", "pause_exits"]
    stats = qmp.call("query-stats", target="vcpu", providers=[dict(provider="kvm", names=names + optional)])
    by_path = {r["qom-path"]: {s["name"]: s["value"] for s in r["stats"]} for r in stats}
    out = []
    for i, cpu in enumerate(cpus):
        steal, version = struct.unpack_from("<QI", data, i * 64)
        if cpu["cpu-index"] != i or version == 0 or version & 1:
            raise ValueError(f"unregistered or unstable KVM steal-time record on CPU {i}: v{version}")
        tid = cpu["thread-id"]
        before_read = time.monotonic_ns()
        run, wait, _ = map(int, Path(f"/proc/{tid}/schedstat").read_text().split())
        after_read = time.monotonic_ns()
        c = by_path[cpu["qom-path"]]
        out.append(dict(cpu=i, version=version, steal_ns=steal, run_ns=run, runqueue_ns=wait,
                        before_read_ns=before_read, after_read_ns=after_read,
                        **{k: c[k] for k in names}, **{k: c[k] for k in optional if k in c}))
    return out


def run_window(cmd, wd, elf, count):
    # Preserve the repository's normal launcher, host placement and exit oracle.
    # Attach an independent QMP endpoint to this one child only.
    binary = shutil.which("qemu-system-x86_64")
    monitor = wd / "window.sock"
    shim = wd / "qemu-system-x86_64"
    shim.write_text("#!/bin/sh\nexec " + shlex.quote(binary) + ' "$@" -qmp ' +
                    shlex.quote(f"unix:{monitor},server=on,wait=off") + "\n")
    shim.chmod(0o700)
    address = record_address(elf, count)
    env = os.environ | {"PATH": str(wd) + os.pathsep + os.environ["PATH"]}
    qmp, first, last = None, None, None
    lines = []
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, start_new_session=True, env=env) as proc:
        try:
            for raw in proc.stdout:
                line = raw.rstrip("\r\n")
                lines.append(line)
                if line == "q2-window begin":
                    if first is not None:
                        raise ValueError("duplicate start marker")
                    qmp = Monitor(monitor)
                    cpus = sorted(qmp.call("query-cpus-fast"), key=lambda c: c["cpu-index"])
                    if len(cpus) != count:
                        raise ValueError("unexpected number of vCPUs")
                    first = counters(qmp, cpus, address, wd / "begin.bin")
                    start = time.monotonic_ns()
                    qmp.call("cont")
                    proc.stdin.write("B")
                    proc.stdin.flush()
                if line == "q2-window end":
                    stop = time.monotonic_ns()
                    if first is None or last is not None:
                        raise ValueError("unexpected end marker")
                    last = counters(qmp, cpus, address, wd / "end.bin")
                    qmp.call("cont")
                    proc.stdin.write("E")
                    proc.stdin.flush()
            rc = proc.wait()
            if rc == 124:
                raise TimeoutError("Q2 window exceeded the guest launcher deadline")
            if rc or last is None:
                raise RuntimeError("\n".join(lines[-15:]) or "missing Q2 window")
        finally:
            if qmp is not None:
                qmp.close()
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGTERM)
    diff = [{k: b[k] - a[k] for k in a if k not in ("cpu", "version", "before_read_ns", "after_read_ns")}
            | dict(cpu=a["cpu"], sample_min_ns=b["before_read_ns"] - a["after_read_ns"],
                   sample_max_ns=b["after_read_ns"] - a["before_read_ns"])
            for a, b in zip(first, last)]
    if any(v < 0 for row in diff for v in row.values()):
        raise ValueError("nonmonotonic vCPU counters")
    return lines, dict(first=first, last=last, cpus=diff, host_bracket_ns=stop-start,
                       host_start_monotonic_ns=start, host_end_monotonic_ns=stop)


def window_rows(t):
    cap, = (r for r in t["records"] if r["kind"] == "capacity-window")
    start, end = cap["start_ns"], cap["end_ns"]
    elapsed = end - start
    cpus = t["window"]["cpus"]
    guest = {r["cpu"]: r for r in t["records"] if r["kind"] == "window-cpu"}
    wakes = [r for r in t["records"] if r["kind"] == "wake"]
    if len(wakes) != cap["wakes"] or len(cpus) != cap["cpus"]:
        raise ValueError("incomplete capacity interval")
    stolen = sum(c["steal_ns"] for c in cpus)
    effective = elapsed - stolen / len(cpus)
    if effective <= 0:
        raise ValueError("window steal exceeds available CPU time")
    prefix = dict(mode=t["mode"], cpus=t["cpu"], groups=t["params"]["events"], seed=t["seed"],
                  attempt=t.get("attempt", 0), status=t["quality"]["status"])
    rates = prefix | dict(wakes=len(wakes), elapsed_ns=elapsed, wall_wakes_s=len(wakes)*1e9/elapsed,
                          steal_core_ns=stolen, effective_ns=effective, adjusted_wakes_s=len(wakes)*1e9/effective,
                          host_bracket_ns=t["window"]["host_bracket_ns"],
                          startup_ns=cap["first_entry_ns"]-start, tail_ns=end-cap["last_entry_ns"])
    lanes, stages = [], []
    published = {r["group"]: r["time_ns"] for r in t["records"] if r["kind"] == "published"}
    for c in cpus:
        i = c["cpu"]
        g = guest[i]
        lane = prefix | c | dict(wakes=g["wakes"], carrier_launches=g.get("carrier_launches"))
        # The two schedstat counters are disjoint. Their residual includes
        # blocking and stopped-VM sampling. KVM's HLT interval can include
        # runnable wake-up delay, so summing it with steal would count twice.
        if "sample_max_ns" in c:
            lane["blocked_min_ns"] = max(0, c["sample_min_ns"] - c["run_ns"] - c["runqueue_ns"])
            lane["blocked_max_ns"] = max(0, c["sample_max_ns"] - c["run_ns"] - c["runqueue_ns"])
            longest = g.get("longest_carrier_ns")
            if longest is not None:
                lane["longest_carrier_ns"] = longest
                # Even if all time outside the callback was blocked, the rest
                # had to occur while the callback remained on this carrier.
                lane["blocked_during_carrier_min_ns"] = max(
                    0, lane["blocked_min_ns"] - max(0, c["sample_max_ns"] - longest))
        # Elapsed guest execution and lock waits can overlap host preemption.
        # Without a guest steal clock at every transition the exact intersection
        # is unknown. Give valid bounds instead of counting a preempted lock
        # waiter as both running and stolen, or subtracting average steal twice.
        if g["profile"]:
            execute = g["execute_ns"] - g["execute_wait_ns"]
            for name, span in (("activity", execute), ("lock", g["lock_ns"])):
                lane[name+"_wall_ns"] = span
                if "sample_max_ns" in c:
                    off_cpu = max(0, c["sample_max_ns"] - c["run_ns"])
                    lane[name+"_min_ns"] = max(0, span-off_cpu)
                    lane[name+"_max_ns"] = min(span, c["run_ns"])
                else:
                    lane[name+"_min_ns"] = 0
                    lane[name+"_max_ns"] = min(span, elapsed)
        if g["profile"] and all("claim_cpu" in w for w in wakes):
            claimed = [w for w in wakes if w["claim_cpu"] == i]
            lane["claims"] = len(claimed)
            lane["first_claim_ns"] = min((w["claim_ns"]-start for w in claimed), default=None)
            lane["last_claim_ns"] = max((w["claim_ns"]-start for w in claimed), default=None)
        lanes.append(lane)
    if wakes and "claim_ns" in wakes[0]:
        series = dict(publish_delivery=[], delivery_request=[], delivery_claim=[], claim_entry=[])
        for w in wakes:
            delivered, claim = w["delivered_ns"], w["claim_ns"]
            series["publish_delivery"].append(delivered-published[w["group"]])
            series["delivery_request"].append(max(0, w["request_ns"]-delivered))
            series["delivery_claim"].append(claim-delivered)
            series["claim_entry"].append(w["time_ns"]-claim)
        for stage, values in series.items():
            ordered = sorted(values)
            stages.append(prefix | dict(stage=stage, samples=len(values), p50_ns=median(ordered),
                                         p99_ns=ordered[ceil(.99*len(ordered))-1], total_ns=sum(values)))
    return rates, lanes, stages


def write_tables(out):
    rates, cores, phases = [], [], []
    for path in sorted(out.glob("trial-window*.json")):
        r, c, p = window_rows(json.loads(path.read_text()))
        rates.append(r)
        cores.extend(c)
        phases.extend(p)
    for name, rows in (("window", rates), ("vcpu", cores), ("latency", phases)):
        if rows:
            with (out / (name+".csv")).open("w", newline="") as stream:
                writer = csv.DictWriter(stream, dict.fromkeys(k for row in rows for k in row))
                writer.writeheader()
                writer.writerows(rows)
