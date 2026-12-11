"""Replay the same E3 plan against one local TraceModel port in two QEMU guests."""
import argparse
from collections import Counter
import gzip
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
TESTS = HERE.parents[1]
ROOT = TESTS.parent
sys.path.insert(0, str(TESTS))
from q1.model_limit import trace_limit
from q1.proxy import Recorder, serving
from q1.trace import check_wakes
from q1.trace_model import TraceModel
from q1.trace_run import model_score
from campaigns.t0382.runtime import config
from campaigns.t0385.matched import recipes, validate_recipes


def write(path, value):
    temporary = path.with_name(path.name + ".partial")
    temporary.write_text(json.dumps(value, indent=2) + "\n")
    temporary.replace(path)


def read(path):
    return json.loads(Path(path).read_bytes())


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def available_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def extract_linux_receipts(disk, folder, *, short):
    names = ("guest-exit", "vmstat", "linux-summary.json", "worker-limits.json",
             "wakes.jsonl", "finished.jsonl")
    commands = ["rdump /measure ."] if short else [f"dump /measure/{name} {name}" for name in names]

    def extract(source, destination, log):
        destination.mkdir()
        with log.open("w") as out:
            subprocess.run(["debugfs", "-f", "-", source.resolve()], cwd=destination,
                           input="\n".join(commands) + "\n", text=True,
                           stdout=out, stderr=subprocess.STDOUT, check=True)
        return destination / "measure" if short else destination

    with tempfile.TemporaryDirectory(dir=folder) as temporary:
        work = Path(temporary)
        receipts = extract(disk, work / "first", folder / "extract.log")
        if not (receipts / "guest-exit").is_file() and "T0385 exit " in (folder / "serial.log").read_text(errors="replace"):
            # The guest wrote its exit receipt before poweroff. debugfs reads
            # the disk without replaying committed ext4 journal transactions.
            # Replay on a disposable copy after wait4, keeping the original.
            snapshot = work / "replayed.ext4"
            subprocess.run(["cp", "--reflink=auto", "--sparse=always", disk, snapshot], check=True)
            with (folder / "journal-replay.log").open("w") as out:
                check = subprocess.run(["e2fsck", "-p", "-E", "journal_only", snapshot],
                                       stdout=out, stderr=subprocess.STDOUT)
            if check.returncode in (0, 1):
                recovered = extract(snapshot, work / "second", folder / "extract-replayed.log")
                if (recovered / "guest-exit").is_file():
                    receipts = recovered
        if receipts.is_dir():
            for entry in receipts.iterdir():
                entry.replace(folder / entry.name)


def linux_arm(plan, folder, env, kernel, image, port, timeout, matched, runner):
    disk = folder / "system.ext4"
    subprocess.run(["cp", "--reflink=auto", "--sparse=always", image["rootfs"]["path"], disk], check=True)
    plan_file = folder / "plan.json"
    worker_plan = config(plan, TraceModel(plan, cli_sessions=True))
    if matched:
        worker_plan["native_recipes"] = recipes(plan)
        validate_recipes(worker_plan)
    write(plan_file, worker_plan)
    subprocess.run(["debugfs", "-w", "-R", f"write {plan_file} /driver/plan.json", disk],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    scratch = folder / "scratch.raw"
    memory = 1024 if plan["actual_agents"] >= 100 else 128
    with scratch.open("wb") as handle:
        handle.truncate((512 if plan["actual_agents"] >= 100 else 64) * 1024**2)
    env.update(E3_LINUX_KERNEL=image["linux_kernel"]["path"], E3_INITRD=image["initrd"]["path"],
               E3_MODEL_PORT=str(port))
    cmd = [runner, "--kernel", kernel, "--scenario", "bench-q1-trace", "--smp", "8",
           "--accel", "kvm", "--memory-mib", str(memory), "--disk", disk, "--scratch-disk", scratch,
           "--host-port", "1", "--timeout", str(timeout), "--placement-log", folder / "placement.json"]
    with (folder / "serial.log").open("w") as log:
        proc = subprocess.run(cmd, cwd=ROOT, env={**os.environ, **env}, stdout=log, stderr=subprocess.STDOUT,
                              timeout=timeout+30)
    extract_linux_receipts(disk, folder, short=plan["actual_agents"] < 100)
    return proc.returncode


def native_arm(trace, plan, folder, env, kernel, rec, timeout, runner, no_periodic):
    switches = {"MODEL_IN_FLIGHT": trace_limit(plan), "TRACE_REPLAY_TIMEOUT_MS": str(timeout*1000)}
    if no_periodic:
        switches.update(TRACE_MEMORY_SAMPLE=0, TRACE_EVENT_MEASURE=0)
    if plan["actual_agents"] < 100:
        switches["TRACE_TURN_DETAIL"] = 1
    config_file = rec.guest_config(folder, switches)
    # The launcher appends AGENT_OS_* overrides to this file. The firmware
    # rejects duplicate keys, even when both occurrences have the same value.
    driver_env = os.environ.copy()
    for key in switches:
        driver_env.pop("AGENT_OS_" + key, None)
    spec = dict(trace=str(trace), out=str(folder), timeout_s=timeout, config=str(config_file),
                env=env, kernel=str(kernel), runner=str(runner), agents=plan["actual_agents"])
    write(folder / "spec.json", spec)
    with (folder / "driver.log").open("w") as log:
        return subprocess.run(["node", TESTS / "q1/trace-guest.mjs", folder / "spec.json"], cwd=ROOT,
                              env=driver_env, stdout=log, stderr=subprocess.STDOUT, timeout=timeout+30).returncode


def save_wire(rec, folder):
    keys = ("ordinal", "instance", "turn_id", "segment_id", "route", "status", "extra", "trace_retry",
            "connection_id", "wire_request_sha256", "wire_request_body_bytes", "wire_response_body_bytes",
            "wire_request_head_bytes", "wire_request_head_sha256", "wire_response_head_bytes")
    with gzip.open(folder / "wire.jsonl.gz", "wt") as stream:
        for r in rec.calls:
            stream.write(json.dumps({k: r.get(k) for k in keys}, separators=(",", ":"))+"\n")
    heads = all("wire_response_head_bytes" in r and "wire_request_head_bytes" in r for r in rec.calls)
    return dict(request_head_bytes=sum(r["wire_request_head_bytes"] for r in rec.calls) if heads else None,
                response_head_bytes=sum(r["wire_response_head_bytes"] for r in rec.calls) if heads else None,
                connections=rec.connections, retries=sum(bool(r.get("trace_retry")) for r in rec.calls),
                request_body_bytes=sum(r["wire_request_body_bytes"] for r in rec.calls),
                response_body_bytes=sum(r["wire_response_body_bytes"] for r in rec.calls),
                incomplete_bodies=rec.incomplete_bodies)


def compare_wire(left, right):
    keys = ("instance", "turn_id", "segment_id", "route", "status", "extra", "trace_retry",
            "wire_request_sha256", "wire_request_body_bytes", "wire_response_body_bytes",
            "wire_request_head_bytes", "wire_request_head_sha256", "wire_response_head_bytes")
    def counts(folder):
        with gzip.open(folder / "wire.jsonl.gz", "rt") as stream:
            return Counter(tuple(row.get(k) for k in keys) for row in map(json.loads, stream))
    a, b = counts(left), counts(right)
    return dict(equal=a == b, full_http=bool(a and b and all(k[-2] and k[-1] for k in a.keys() | b.keys())), left=sum(a.values()), right=sum(b.values()),
                only_left=sum((a-b).values()), only_right=sum((b-a).values()), fields=list(keys))


def capture(side, trace, folder, kernel, image, port, timeout, *, matched=True, probe=None, cpus=None, no_periodic=False, emulator_shim=None, memory_mib=1024):
    folder.mkdir(parents=True)
    plan = read(trace)
    model = TraceModel(plan, cli_sessions=side == "linux" and not matched)
    def archive_short_body(ordinal, body):
        (folder / f"request-{ordinal}.json").write_bytes(body)
    rec = Recorder(folder / "model", model, count_http=True, on_wire_request=archive_short_body if plan["actual_agents"] < 100 else None)
    with tempfile.TemporaryDirectory() as temp:
        shim = Path(temp) / "qemu-system-x86_64"
        shim.symlink_to(emulator_shim or HERE / "emulator.py")
        env = dict(PATH=temp + os.pathsep + os.environ["PATH"], E3_EMULATOR=shutil.which("qemu-system-x86_64"),
                   E3_SIDE=side, E3_OUTPUT=str(folder), E3_MODEL_PORT=str(port),
                   E3_GUEST_MEMORY_MIB=str(memory_mib))
        if probe:
            env["E3_SLIRP_PROBE"] = str(probe.resolve(strict=True))
        runner = ROOT / "tools/run-qemu.sh"
        if cpus is not None:
            launcher = runner
            runner = Path(temp) / "run-qemu"
            placement = ["--vcpu-map", ",".join(map(str, cpus)), "--placement-log", str(folder / "placement.json")]
            runner.write_text('#!/bin/sh\nexec ' + shlex.quote(str(launcher)) + ' "$@" ' + shlex.join(placement) + '\n')
            runner.chmod(0o755)
        start = time.monotonic_ns()
        with serving(rec, port=port):
            if side == "linux":
                rc = linux_arm(plan, folder, env, kernel, image, port, timeout, matched, runner)
            else:
                rc = native_arm(trace, plan, folder, env, kernel, rec, timeout, runner, no_periodic)
    state = folder / ("linux-summary.json" if side == "linux" else "guest-summary.json")
    summary = read(state) if state.is_file() else {}
    wakes = [json.loads(line) for line in (folder / "wakes.jsonl").read_text().splitlines()] if (folder / "wakes.jsonl").exists() else []
    wake = check_wakes(plan, wakes)
    score = model_score(plan, rec.calls, summary if side == "guest" else None)
    write(folder / "wake-check.json", wake)
    write(folder / "model-check.json", score)
    logical = Counter((row.get("instance"), row.get("turn_id"), row.get("segment_id")) for row in rec.calls
                      if row.get("status") == "complete" and not row.get("extra") and not row.get("trace_retry"))
    guest_ok = side == "guest" or ((folder / "guest-exit").exists() and (folder / "guest-exit").read_text().strip() == "0")
    complete = (rc == 0 and guest_ok and bool(summary) and not any(wake[k] for k in ("missed", "duplicate", "wrong", "unexpected", "invalid_wakes"))
                and not any(score[k] for k in ("missing", "duplicate", "wrong")))
    if side == "guest" and no_periodic:
        from campaigns.t0385.telemetry import disabled
        observed = dict(TRACE_MEMORY_SAMPLE=0, TRACE_EVENT_MEASURE=0,
                        event_measurements_enabled=summary.get("mechanism_counts", {}).get("event_measurements_enabled"),
                        wait_behavior=summary.get("wait_behavior"),
                        guest_memory_sampling=summary.get("guest_memory_sampling"), confirmed=disabled(summary))
        write(folder / "telemetry.json", observed)
        complete = complete and observed["confirmed"]
    wire = save_wire(rec, folder)
    finished = folder / "finished.jsonl"
    observed_turns = None
    if finished.is_file():
        with finished.open("rb") as stream:
            observed_turns = sum(1 for line in stream if line.strip())
    metadata = dict(side=side, complete=complete, returncode=rc, elapsed_ns=time.monotonic_ns()-start,
                    model_port=port, input_sha256=digest(trace), kernel_sha256=digest(kernel),
                    logical_calls=sum(logical.values()), attempts=len(rec.calls), wakes=len(wakes),
                    completed_turns=summary.get("completed_turns"), observed_finished_turns=observed_turns,
                    client_retries=summary.get("retries" if side == "guest" else "transport_retries"),
                    counts_sha256=hashlib.sha256(json.dumps(sorted(logical.items())).encode()).hexdigest(),
                    **wire)
    write(folder / "capture.json", metadata)
    return metadata


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for arg in ("trace", "kernel", "image", "output"):
        parser.add_argument(arg,type=Path)
    parser.add_argument("--timeout", type=int, default=1800)
    parser.add_argument("--side", choices=("linux","guest","both"), default="both")
    parser.add_argument("--original-transport", action="store_true")
    parser.add_argument("--no-periodic", action="store_true")
    parser.add_argument("--probe", type=Path)
    parser.add_argument("--memory-mib", type=int, default=1024)
    opt=parser.parse_args()
    port=available_port()
    for side in (("linux","guest") if opt.side=="both" else (opt.side,)):
        row=capture(side,opt.trace.resolve(),opt.output.resolve()/side,opt.kernel.resolve(),read(opt.image),port,opt.timeout,
                    matched=not opt.original_transport, probe=opt.probe, no_periodic=opt.no_periodic, memory_mib=opt.memory_mib)
        print(json.dumps(row),flush=True)
