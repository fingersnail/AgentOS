"""Read M5 measurement batches from an independent scratch disk or serial."""
from collections import deque
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading

from .core import Pending, ROOT, integer, require
from .cpu_scaling import base_record, placement
from .subscription_order import CASE as ORDER_CASE, wave_batch
from .images import create_image
from .host_state import qemu_host

MAGIC = b"AGOSM5\x00\x01"
REGISTRY = re.compile(r"^panic: panicked at (?:.*/)?base/assembly/src/lib\.rs:\d+:\d+:$")


def build_probe():
    path = subprocess.check_output([sys.executable, "-B", "tests/guest-probes/build.py"], cwd=ROOT, text=True)
    elf = Path(path.strip())
    require(elf.is_file(), f"probe builder returned a missing ELF: {elf}")
    return elf


def disk_batch(path):
    with path.open("rb") as stream:
        header = stream.read(16)
        if header == bytes(16):
            return None
        require(header[:8] == MAGIC, "invalid M5 trace disk magic")
        length = int.from_bytes(header[8:], "little")
        require(0 < length <= path.stat().st_size - 16, "truncated M5 trace disk payload")
        remaining = length
        rows = []
        while remaining:
            line = stream.readline(remaining)
            require(line.endswith(b"\n"), "incomplete JSONL record on trace disk")
            rows.append(json.loads(line))
            remaining -= len(line)
        return rows


def trace_batch(scratch, serial, end, expected, requested):
    require(isinstance(end, dict), "missing m5 end record")
    for key, value in expected.items():
        require(end.get(key) == value, f"expected {key}={value}, observed {end.get(key)}")
    require(integer(end.get("lost"), "lost") == 0, "measurement buffer lost records")
    disk = disk_batch(scratch) if scratch else None
    channel = "disk" if disk is not None else "serial"
    require(end.get("channel") == channel, f"expected {channel} payload, observed end {end.get('channel')}")
    require(disk is None or not serial, "conflicting disk and serial payloads")
    if requested == "disk" and channel == "serial":
        raise Pending("guest has only serial trace export; disk requested")
    require(requested != "serial" or channel == "serial", "guest ignored serial trace selection")
    rows = disk if disk is not None else serial
    require(len(rows) > 0 and integer(end.get("count"), "count") == len(rows), "trace record count mismatch")
    require(all(isinstance(r, dict) and isinstance(r.get("kind"), str) for r in rows), "invalid trace record")
    return rows, channel


def launcher_help(runner):
    return subprocess.check_output([runner, "--help"], stderr=subprocess.STDOUT, text=True, timeout=15)


def prepare_images(args):
    create_image(args.volume_dir / "objects.img", args.disk_mib << 20, args.sparse)
    if args.trace != "serial" and "--scratch-disk" in args.launcher_help:
        create_image(args.volume_dir / "trace.img", args.trace_mib << 20, args.sparse)


def run_guest(spec, params, seed, args):
    if spec.case == "q3-model":
        from .model import provider, audit_provider
        with provider(params, seed, args) as (wd, config):
            rows, detail = _run_guest(spec, params, seed, args, config)
            detail.update(audit_provider(wd, params, seed))
            return rows, detail
    return _run_guest(spec, params, seed, args)


def _run_guest(spec, params, seed, args, provider_config=None):
    usage = args.launcher_help
    if args.trace == "disk" and "--scratch-disk" not in usage:
        raise Pending("launcher lacks --scratch-disk")
    if args.memory_mib and "--memory-mib" not in usage:
        raise Pending("launcher lacks --memory-mib")
    real_qemu = shutil.which("qemu-system-x86_64")
    if not real_qemu:
        raise Pending("missing qemu-system-x86_64")
    with tempfile.TemporaryDirectory(prefix="agent-os-m5-") as tmp:
        wd = Path(tmp)
        (wd / "qemu-system-x86_64").symlink_to(Path(__file__).with_name("qemu_account.py").resolve())
        env = {**os.environ, "AGENT_BENCH_EMULATOR": real_qemu, "AGENT_BENCH_RUSAGE": str(wd / "usage.json"),
               "PATH": str(wd) + os.pathsep + os.environ["PATH"]}
        if kernel := getattr(args, "kernel", None):
            env["AGENT_OS_KERNEL"] = str(kernel)
        disk, scratch, config = args.volume_dir / "objects.img", None, wd / "bench.conf"
        cmd = [args.runner, "--scenario", spec.entry, "--no-forward", "--smp", str(args.smp),
               "--accel", args.accel, "--timeout", str(args.timeout), "--disk", str(disk), "--config", str(config)]
        scaling = spec.name == "q2-cpus"
        placement_file = wd / "placement.json"
        if scaling and "--placement-log" in usage:
            cmd += ["--placement-log", str(placement_file)]
        if args.memory_mib:
            cmd += ["--memory-mib", str(args.memory_mib)]
        if args.trace != "serial" and "--scratch-disk" in usage:
            scratch = args.volume_dir / "trace.img"
            cmd += ["--scratch-disk", str(scratch)]
        offered = args.trace if scratch else "serial"
        expected = {"case": spec.case, "params": params, "seed": seed, "variant": spec.variant,
                    "switches": spec.switches}
        settings = {**({"RECLAIM_POLICY": "manual"} if spec.case == "q2-pressure" else {}),
                    "BENCH_CASE": spec.case, "BENCH_PARAMS": json.dumps(params, separators=(",", ":")),
                    "BENCH_SEED": seed, "BENCH_VARIANT": spec.variant, "BENCH_TRACE": offered, **spec.switches}
        settings["BENCH_ABLATION"] = int(spec.case in args.ablation_cases)
        if spec.case in ("q2-wait", "q2-subscription-order", "q4-missing"):
            settings["SCHEDULER_POLICY"] = "dependency"
        if scaling:
            settings["profile"] = "locks"
        if provider_config:
            settings["MODEL_IN_FLIGHT"] = params["steps"]
        # The only provider config accepted here is the per-trial local TLS fixture.
        prefix = provider_config.read_text().rstrip("\n") + "\n" if provider_config else ""
        config.touch(mode=0o600)
        config.write_text(prefix + "".join(f"{k}={v}\n" for k, v in settings.items()))
        with (wd / "stderr").open("w+b") as errors:
            proc = subprocess.Popen(cmd, cwd=ROOT, env=env, start_new_session=True, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=errors, text=True, errors="replace")
            def stop():
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            expired = threading.Event()
            def expire():
                expired.set()
                stop()
            watchdog = threading.Timer(args.timeout + 2, expire)
            watchdog.start()
            serial, tail = [], deque(maxlen=5)
            base_profile = {}
            end, registry, ok = None, False, False
            try:
                for raw in proc.stdout:
                    line = raw.rstrip("\r\n")
                    if scaling and line.startswith("base-profile "):
                        base_record(base_profile, line)
                    tail.append(line[:640])
                    if registry and line == "unknown scenario: " + spec.entry:
                        raise Pending("kernel entry unavailable: " + spec.entry)
                    registry = bool(REGISTRY.fullmatch(line))
                    if line.startswith("m5 unsupported "):
                        raise Pending(line[len("m5 unsupported "):])
                    if line.startswith("m5 record "):
                        serial.append(json.loads(line[len("m5 record "):]))
                    if line.startswith("m5 end "):
                        require(end is None, "duplicate m5 end")
                        end = json.loads(line[len("m5 end "):])
                    if line == spec.entry + ": ok":
                        ok = True
                rc = proc.wait()
                if expired.is_set() or rc == 124:
                    raise subprocess.TimeoutExpired(cmd, args.timeout)
                if rc or not ok:
                    if provider_config:
                        raise ValueError(f"expected {spec.entry}: ok and exit 0; local model guest exited {rc}")
                    errors.seek(max(0, errors.seek(0, 2) - 1400))
                    raise ValueError(f"expected {spec.entry}: ok and exit 0, observed exit {rc}, "
                                     f"serial {list(tail)}, stderr {errors.read().decode(errors='replace')}")
            finally:
                watchdog.cancel()
                stop()
                proc.wait()
                proc.stdout.close()
            errors.seek(0)
            contention = qemu_host(errors)
        records, channel = trace_batch(scratch, serial, end, expected, args.trace)
        require((wd / "usage.json").exists(), "missing actual QEMU process accounting")
        usage = json.loads((wd / "usage.json").read_text())
        if contention is not None:
            require(usage.get("host_contention", contention) == contention, "conflicting vCPU scheduler observations")
            usage["host_contention"] = contention
        require(usage["accel"] in ("tcg", "kvm"), "unidentified QEMU accelerator")
        detail = {"channel": channel, "qemu": usage}
        if spec.case == ORDER_CASE:
            detail["subscription_waves"] = wave_batch(expected, channel, end["lost"], records,
                                                       getattr(args, "pair_order", None))
        if provider_config:
            detail["model_in_flight"] = settings["MODEL_IN_FLIGHT"]
        if scaling:
            require(any(k.startswith("base_wake_lock-") for k in base_profile), "missing wake lock caller profile")
            detail["base_profile"] = base_profile
            if "--placement-log" in args.launcher_help:
                detail["placement"] = placement(json.loads(placement_file.read_text()), args.smp)
        return records, detail
