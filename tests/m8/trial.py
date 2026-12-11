"""One release QEMU boot, its raw evidence, host services and D38 classification."""
import asyncio
from collections import Counter
from contextlib import suppress
import hashlib
import os
import secrets
import shlex
import signal
import socket
import time

from benchmarks import host_state
from benchmarks.core import ROOT, require
from m8 import peers
from m8.readings import chunk_turns, gateway_calls, missing_entry, read_frame, stats, wait_sites
from m8.semantics import witness
from m8.release import check_placement, digest, save


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def launcher(case, elf, config, scratch, cpus, port, timeout):
    memory = {"gateway128": 4096, "step": 2048}.get(case.name, 1024)
    backend = ["--net-backend", os.environ.get("M8_IDLE_NET_BACKEND", "gvisor")] if case.name == "idle-connections" else []
    return [str(ROOT/"tools/run-qemu.sh"), *backend, "--accel", "kvm", "--kernel", str(elf),
            "--smp", "8", "--vcpu-map", ",".join(map(str, cpus)), "--memory-mib", str(memory),
            "--scenario", case.entry, "--config", str(config), "--scratch-disk", str(scratch),
            "--timeout", str(timeout), *(["--host-port", str(port)] if port else ["--no-forward"])]


async def observe(case, folder, argv, nonce, port, timeout, samples, accepted=None):
    peer = None
    boot_ns = None
    ready = "m8 peer-ready " + nonce + " " + case.entry
    async def drive():
        try:
            tasks = None
            if accepted is not None:
                await accepted.wait()
            else:
                tasks = await peers.websocket_peer(case, folder, port, nonce, timeout, samples)
        except Exception:
            if child.returncode is None:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGTERM)
            raise
        child.stdin.write(("m8 peer-done " + nonce + "\n").encode())
        await child.stdin.drain()
        return tasks

    with (folder/"stderr.log").open("wb") as stderr, (folder/"serial.log").open("wb") as serial:
        start = time.monotonic_ns()
        child = await asyncio.create_subprocess_exec(*argv, cwd=ROOT, stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE, stderr=stderr, start_new_session=True)
        try:
            async with asyncio.timeout(timeout + 12):
                async for raw in child.stdout:
                    serial.write(raw)
                    line = raw.decode("utf-8", "replace").rstrip("\r\n")
                    if line == "boot: ok" and case.name == "boot":
                        require(boot_ns is None, "重复的 boot: ok")
                        boot_ns = time.monotonic_ns() - start
                    if (port or accepted is not None) and line == ready:
                        require(peer is None, "重复的对端就绪标志")
                        peer = asyncio.create_task(drive())
                code = await child.wait()
                tasks = await peer if peer else None
            return code, boot_ns, peer is not None, tasks
        finally:
            if peer is not None:
                if not peer.done():
                    peer.cancel()
                await asyncio.gather(peer, return_exceptions=True)
            if child.returncode is None:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGTERM)
                try:
                    await asyncio.wait_for(child.wait(), 3)
                except TimeoutError:
                    with suppress(ProcessLookupError):
                        os.killpg(child.pid, signal.SIGKILL)
                    await child.wait()


async def trial(case, folder, elf, build, cpus, samples, timeout, toolbox=(), *, grade_gateway=None, defer_gateway=False):
    folder.mkdir()
    nonce = secrets.token_bytes(16)
    scratch, config = folder/"scratch.img", folder/"guest.conf"
    with scratch.open("xb") as disk:
        disk.truncate(32 << 20)
    info = dict(entry=case.entry, nonce=nonce.hex(), elf_sha256=build["sha256"], samples_requested=samples)
    bins = {}
    try:
        port = free_port() if case.peer in ("fixed-model", "replay") else None
        files, witnesses = peers.linux_inputs(case, nonce, folder)
        argv = [*launcher(case, elf, config, scratch, cpus, port, timeout), *files, *toolbox]
        if case.peer == "fixed-model":
            volume = folder/"objects.img"
            with volume.open("xb") as disk:
                disk.truncate(128 << 20)
            argv += ["--disk", str(volume)]
        info["expected_witnesses"] = witnesses
        info.update(argv=argv, command=shlex.join(argv))
        accepted = asyncio.Event() if case.peer == "echo" else None
        async with peers.fixture(case, folder, samples, accepted) as (settings, evidence):
            observer = {"m8-append-output": "append", "m8-harness-tool": "tool", "m8-gateway128": "calls"}.get(case.entry)
            if observer:
                settings = settings.rstrip() + "\nMODEL_OBSERVER=" + observer + "\n"
            config.write_text(settings.rstrip() + "\n" + f"M8_NONCE={nonce.hex()}\nM8_SAMPLES={samples}\nM8_SETUP={case.setup}\n" +
                              ("SCHEDULER_POLICY=dependency\n" if case.name == "claim" else ""))
            info["before"] = host_state.snapshot(folder)
            try:
                code, boot_ns, peer_ran, tasks = await observe(case, folder, argv, nonce.hex(), port, timeout, samples, accepted)
            finally:
                info["after"] = host_state.snapshot(folder)
                with (folder/"stderr.log").open("rb") as logs:
                    report = host_state.qemu_host(logs)
                info["qemu"] = report
                info["host"] = host_state.assess(info["before"], info["after"], report, 8, host_state.LIMITS)
                info["host_class"] = info["host"]["status"]
            info.update(launcher_status=code, peer=evidence)
        serial = (folder/"serial.log").read_text(errors="replace")
        check_placement(report, cpus)
        sites = wait_sites(serial)
        info["wait_sites"] = sites
        require(not any(sites.values()), f"NoSwitch 阻塞等待 {sites}")
        if report["status"] == 35 and code == 1 and missing_entry(serial, case.entry):
            info.update(status="SKIP", reason="缺入口：" + case.entry)
        else:
            require(code == 0 and report["status"] == 33, f"启动器或客户机退出异常 {code}/{report['status']}，见 serial.log、stderr.log")
            require(build["wait_diagnostics"], "正式 ELF 缺少 T0217 退出计数，无法核对 NoSwitch")
            if case.name == "boot":
                require(boot_ns is not None, "没有收到 boot: ok")
                bins = {"host_boot_ns": Counter({boot_ns: 1})}
            else:
                marker = f"m8 samples {nonce.hex()} {case.entry}"
                require(serial.splitlines().count(marker) == 1, f"样本完成标志缺失或重复，期望 {marker}")
                with scratch.open("rb") as stream:
                    bins, raw = read_frame(stream, case.guest_fields, nonce)
                    if case.name == "gateway128":
                        calls = gateway_calls(stream, nonce, bins)
                        (folder/"calls.bin").write_bytes(calls)
                        info["calls_sha256"] = hashlib.sha256(calls).hexdigest()
                    elif case.name == "model-chunk":
                        appends = {}
                        turns = chunk_turns(stream, nonce, bins, appends)
                        (folder/"decode-turns.bin").write_bytes(turns)
                        info["decode_turns_sha256"] = hashlib.sha256(turns).hexdigest()
                        if appends:
                            info["append_ns_by_bytes"] = {n: stats(values) for n, values in sorted(appends.items())}
                data = folder/"samples.bin"
                data.write_bytes(raw)
                info["samples_sha256"] = digest(data)
                witness(case, serial, nonce.hex())
                peers.check_witnesses(bins, witnesses)
                if case.name in ("fork", "append-output"):
                    require(all(bins[field] for field in case.guest_fields), "隔离窗口存在未能归因的设备访问，见 m8 block-window")
                peers.check_peer(case, folder, evidence, bins)
                if port:
                    require(peer_ran, "未收到对端就绪标记")
                if case.peer == "fixed-model" and not defer_gateway:
                    counts = (grade_gateway or peers.grade_gateway)(folder, tasks)
                    require(set(counts) == set(case.host_fields), "网关宿主验收字段不全")
                    info["host_fields"] = counts
                    info["field_sources"] = {key: ("host" if key in counts else "guest") for key in case.fields}
                    bins.update({key: Counter({value: 1}) for key, value in counts.items()})
            info.update(status="COLLECTED" if case.peer == "fixed-model" and defer_gateway else "OK", counts={f: sum(values.values()) for f, values in bins.items()})
            if boot_ns is not None:
                info["host_boot_ns"] = boot_ns
        scratch.unlink()
        if case.peer == "fixed-model":
            volume.unlink()
    except (ValueError, OSError, RuntimeError, KeyError, TypeError, AttributeError) as error:
        info.update(status="FAIL", reason=str(error) or "启动或对端超时")
    finally:
        save(folder/"trial.json", info)
    return dict(status=info["status"], reason=info.get("reason"), host_class=info.get("host_class", "unknown"), bins=bins)
