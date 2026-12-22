#!/usr/bin/env python3
"""Lease distinct physical cores and set QEMU vCPU thread affinity before guest entry."""
import argparse
import errno
import json
from qmp import Monitor
import os
import resource
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

from qemu_exit import ExitRecord

CPU = Path("/sys/devices/system/cpu")
QMP_CONNECT_TIMEOUT = 10


def read(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def cpu_file(cpu, path):
    return read(CPU / f"cpu{cpu}" / path)


def host_ticks():
    ticks = {}
    for line in (read(Path("/proc/stat")) or "").splitlines():
        fields = line.split()
        if fields and fields[0].startswith("cpu") and fields[0][3:].isdigit():
            values = list(map(int, fields[1:9]))
            ticks[int(fields[0][3:])] = (sum(values), values[3] + values[4])
    return ticks


def cpu_map(value):
    try:
        cpus = [int(field) for field in value.split(",")]
    except ValueError:
        cpus = []
    if not cpus or min(cpus) < 0 or value != ",".join(map(str, cpus)):
        raise argparse.ArgumentTypeError("expected comma-separated host CPU numbers, e.g. 2,0,3,1")
    if len(set(cpus)) != len(cpus):
        raise argparse.ArgumentTypeError("host CPUs in a fixed map must be distinct")
    return cpus


def ranked_cores(before, ordered):
    allowed = os.sched_getaffinity(0)
    after = host_ticks()
    freq = {cpu: int(cpu_file(cpu, "cpufreq/cpuinfo_max_freq") or 0) for cpu in allowed}
    peak = max(freq.values())
    def rank(cpu):
        start, idle = before.get(cpu, (0, 0))
        end, idle_end = after.get(cpu, (start, idle))
        idle_ratio = (idle_end - idle) / max(1, end - start)
        # Keep comparable cores together on hybrid hosts. Within the faster
        # group prefer an idle CPU over a busy CPU with marginally higher turbo.
        return freq[cpu] < .95 * peak, -idle_ratio, -freq[cpu], cpu

    return sorted(allowed, key=None if ordered else rank)


def lease_cores(count, before, ordered=False, fixed=None):
    # Abstract sockets lease physical cores across launchers. The kernel releases
    # them even if the supervisor dies. A fixed map acquires them in vCPU order.
    chosen, leases = [], []
    held_groups = set()
    candidates = ranked_cores(before, ordered) if fixed is None else fixed
    for cpu in candidates:
        group = cpu_file(cpu, "topology/thread_siblings_list") or str(cpu)
        if group not in held_groups:
            lease = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            try:
                lease.bind("\0agent-os-qemu-core-v1-" + group)
            except OSError as err:
                lease.close()
                if err.errno == errno.EADDRINUSE and fixed is None:
                    continue
                for held in leases:
                    held.close()
                if err.errno == errno.EADDRINUSE:
                    raise RuntimeError(f"host CPU {cpu} belongs to an already leased physical core ({group})") from err
                raise
            leases.append(lease)
            held_groups.add(group)
        elif fixed is None:
            continue
        chosen.append(cpu)
        if len(chosen) == count:
            return chosen, leases
    for held in leases:
        held.close()
    return [], []


def connect(proc, path, record=None):
    end = time.monotonic() + QMP_CONNECT_TIMEOUT
    if record is not None:
        record.event("qmp-connect", timeout_s=QMP_CONNECT_TIMEOUT, deadline_ns=str(int(end * 1e9)))
    stages = getattr(record, "stages", None)
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        while proc.poll() is None:
            remaining = end - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("QEMU monitor connection deadline expired before guest entry")
            sock.settimeout(remaining)
            try:
                sock.connect(path)
            except (FileNotFoundError, ConnectionRefusedError) as error:
                if stages:
                    stages.attempt(proc.pid, error.errno)
                time.sleep(min(.005, remaining))
                continue
            except OSError as error:
                if stages:
                    stages.attempt(proc.pid, error.errno)
                raise
            if stages:
                stages.attempt(proc.pid, 0)
            # The listener is ready. QMP replies, including capabilities and
            # cont, may be delayed by host scheduling. The scenario supervisor
            # owns the remaining time and can interrupt a blocking read.
            sock.setblocking(True)
            return sock
        raise EOFError("QEMU exited before opening its monitor")
    except BaseException:
        sock.close()
        raise


def thread_stats(tid):
    path = Path("/proc") / str(tid)
    stat = read(path / "stat")
    sched = read(path / "sched")
    times = read(path / "schedstat")
    if not all((stat, sched, times)):
        return None
    fields = stat[stat.rindex(")") + 2:].split()
    migration = next((int(line.split(":")[1]) for line in sched.splitlines()
                      if line.split(":")[0].strip() == "se.nr_migrations"), None)
    cpu = int(fields[36])
    return dict(cpu=cpu, migrations=migration, minor_faults=int(fields[7]), major_faults=int(fields[9]),
                rss_bytes=int(fields[21]) * os.sysconf("SC_PAGE_SIZE"),
                run_ns=int(times.split()[0]), wait_ns=int(times.split()[1]),
                sampled_ns=time.monotonic_ns())


def snapshot(tids):
    return {str(tid): sample for tid in tids if (sample := thread_stats(tid))}


def sched_snapshot(tids):
    result = {}
    for tid in tids:
        data = read(Path(f"/proc/{tid}/schedstat"))
        if data:
            run, wait, _ = map(int, data.split())
            result[str(tid)] = dict(run_ns=run, wait_ns=wait, sampled_ns=time.monotonic_ns())
    return result


def publish(first, last, tids, loads, proc, tgid, placement, usage_start):
    end_ns = time.monotonic_ns()
    load_end = os.getloadavg()[0]
    rows = []
    for cpu, tid in enumerate(tids):
        key = str(tid)
        row = dict(cpu=cpu, tid=tid, run_ns=None, wait_ns=None, tail_ns=None)
        if key in first and key in last:
            row.update(run_ns=last[key]["run_ns"] - first[key]["run_ns"],
                       wait_ns=last[key]["wait_ns"] - first[key]["wait_ns"],
                       tail_ns=end_ns - last[key]["sampled_ns"])
        rows.append(row)
    report = dict(schema=1, status=proc.returncode if proc else None, load1_start=loads[0],
                  load1_peak=max(loads[1], load_end), load1_end=load_end, vcpus=rows, placement=placement)
    if proc and proc.returncode is not None:
        # The launcher has one child. wait() includes the emulator's vCPU and
        # I/O threads, from startup to exit, including any exec wrapper.
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        report["qemu_user_ns"] = round((usage.ru_utime - usage_start.ru_utime) * 1e9)
        report["qemu_system_ns"] = round((usage.ru_stime - usage_start.ru_stime) * 1e9)
    print("qemu-host " + json.dumps(report, separators=(",", ":")), file=sys.stderr, flush=True)
    # The M5 harness exports the real emulator's wait4 result after QEMU exits.
    # Attach the same sample there so successful runs retain it when stderr is discarded.
    target = os.environ.get("AGENT_BENCH_RUSAGE")
    if target and tgid is not None:
        path = Path(target)
        if path.is_file():
            usage = json.loads(path.read_text())
            if usage.get("pid") == tgid:
                usage["host_contention"] = report
                path.write_text(json.dumps(usage))
    return report


def launch_environment():
    env = os.environ.copy()
    if env.get("AGENT_OS_REMOTE_WORKER") == "1" or env.get("AGENT_OS_VM_RESERVED") == "1":
        # The worker installs the runtime before callers add their launchers.
        # Preserve that order so tracing and accounting can delegate to QEMU.
        wrappers = str(Path(__file__).resolve().with_name("remote-bin"))
        search_path = os.get_exec_path(env)
        if wrappers not in search_path:
            env["PATH"] = os.pathsep.join((wrappers, *search_path))
    return env


def run(args):
    requested = "fixed" if args.vcpu_map is not None else args.affinity
    pin = requested != "off" and args.accel == "kvm"
    before = host_ticks() if pin and args.vcpu_map is None else {}
    cpus, leases = [], []
    fallback = "TCG uses host scheduling" if args.affinity != "off" and not pin else None
    placement = dict(requested=requested, mode="pending", assigned=[], fallback=fallback)
    if args.vcpu_map is not None:
        placement["vcpu_map"] = args.vcpu_map
    command = [*args.command, "-S", "-qmp", f"unix:{args.socket.replace(',', ',,')},server=on,wait=off"]
    proc = None
    tgid = None
    tids = []
    first, last, payload = {}, {}, {}
    initial_load = os.getloadavg()[0]
    loads = [initial_load, initial_load]
    interrupted = 0
    supervising = False
    resuming = False
    record = ExitRecord(args.scenario)
    stages = None
    if record.session and os.environ.get("AGENT_OS_BOOT_STAGES"):
        from boot_stages import Connection, mark
        stages = record.stages = Connection()
    phase = "spawn"
    usage_start = resource.getrusage(resource.RUSAGE_CHILDREN)

    def cancel(sig, _):
        nonlocal interrupted
        interrupted = interrupted or sig
        record.event("signal-received", signal=sig, origin="unknown")
        record.fail(phase, "signal", signal=sig, origin="unknown")
        if supervising:
            # Wake a blocking QMP read even when the emulator ignores signals.
            # The finally block forwards the signal and reaps the child.
            raise SystemExit(128 + sig)

    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, cancel)
    try:
        if stages:
            mark("popen")
        proc = subprocess.Popen(command, stdout=subprocess.PIPE, env=launch_environment())
        record.event("emulator-start", pid=proc.pid)
        record.observe(record.serial, proc.stdout)
        supervising = True
        if interrupted:
            return -interrupted
        phase = "qmp-connect"
        connection = connect(proc, args.socket, record)
        phase = "qmp-handshake"
        record.event("qmp-connected")
        with Monitor(connection) as monitor:
            record.event("qmp-negotiated")
            phase = "qmp-query-cpus"
            tids = monitor.vcpu_threads()
            phase = "placement"
            if len(tids) != args.count:
                raise RuntimeError("unexpected vCPU topology")
            if pin:
                original = {tid: os.sched_getaffinity(tid) for tid in tids}
                changed = []
                try:
                    cpus, leases = lease_cores(args.count, before, ordered=args.affinity == "ordered", fixed=args.vcpu_map)
                    if args.vcpu_map is not None and cpus != args.vcpu_map:
                        raise RuntimeError("could not lease every physical core in the fixed map")
                    for tid, cpu in zip(tids, cpus):
                        os.sched_setaffinity(tid, {cpu})
                        changed.append(tid)
                        if args.vcpu_map is not None and os.sched_getaffinity(tid) != {cpu}:
                            raise RuntimeError(f"vCPU thread {tid} did not acquire host CPU {cpu}")
                    if not cpus:
                        fallback = "insufficient free physical cores"
                except OSError as error:
                    # A container can restrict both abstract sockets and affinity.
                    for tid in changed:
                        os.sched_setaffinity(tid, original[tid])
                    for lease in leases:
                        lease.close()
                    cpus, leases = [], []
                    if args.vcpu_map is not None:
                        raise
                    fallback = error.strerror
            placement.update(mode="pinned" if cpus else "scheduler", assigned=cpus, fallback=fallback)
            tgid = next(int(line.split()[1]) for line in Path(f"/proc/{tids[0]}/status").read_text().splitlines()
                        if line.startswith("Tgid:"))
            if stages:
                # QMP identified the running emulator. The exec time and
                # socket bind/listen times are not inferred from this point.
                mark("qmp-process", child=tgid)
            print("qemu-placement " + json.dumps(placement | {"qemu_pid": tgid}, separators=(",", ":")),
                  file=sys.stderr, flush=True)
            ids = [tgid, *tids] if args.log else tids
            capture = snapshot if args.log else sched_snapshot
            if args.log:
                allowed = sorted(os.sched_getaffinity(0))
                frequencies = {cpu: dict(governor=cpu_file(cpu, "cpufreq/scaling_governor"),
                                         max_khz=cpu_file(cpu, "cpufreq/cpuinfo_max_freq"),
                                         current_khz=cpu_file(cpu, "cpufreq/scaling_cur_freq")) for cpu in allowed}
                payload = dict(requested=requested, assigned=cpus, fallback=fallback, allowed=allowed,
                               vcpus=tids, qemu_pid=tgid, prealloc=args.prealloc, host_frequency=frequencies,
                               halt_poll_ns=read(Path("/sys/module/kvm/parameters/halt_poll_ns")))
            first = capture(ids)
            last = first.copy()
            phase = "qmp-cont"
            record.event("qmp-cont")
            resuming = True
            monitor.call("cont")
            phase = "running"
            record.event("qmp-resumed")
            record.observe(record.events, monitor.stream)
            # The event reader owns the buffered stream until QEMU exits.
            monitor.stream = None
        while proc.poll() is None:
            last.update(capture(ids))
            loads[1] = max(loads[1], os.getloadavg()[0])
            time.sleep(.01)
        if proc.returncode != 33:
            record.fail(phase, "emulator-exit", status=proc.returncode)
        return proc.returncode
    except (EOFError, ConnectionError) as error:
        record.exception(phase, error)
        if interrupted:
            return -interrupted
        if proc is None:
            raise
        # QEMU may close QMP just before its exit becomes waitable, including
        # after cont. A monitor that disconnects from a live QEMU is an error.
        try:
            status = proc.wait(timeout=.75)
        except subprocess.TimeoutExpired:
            pass
        else:
            print(f"qemu-placement: {error} (QEMU status {status})", file=sys.stderr)
            return status if resuming or status else 1
        raise
    except BaseException as error:
        record.exception(phase, error)
        raise
    finally:
        supervising = False
        phase = "cleanup"
        record.event("cleanup")
        if proc and proc.poll() is None:
            record.event("cleanup-send", signal=int(interrupted or signal.SIGTERM), grace_ms=750)
            proc.send_signal(interrupted or signal.SIGTERM)
            try:
                proc.wait(timeout=.75)
            except subprocess.TimeoutExpired:
                record.event("cleanup-send", signal=int(signal.SIGKILL))
                proc.kill()
                proc.wait()
        for lease in leases:
            lease.close()
        record.finish(proc.returncode if proc else None, interrupted)
        if stages and proc:
            stages.finish(proc.pid)
        report = publish(first, last, tids, loads, proc, tgid, placement, usage_start)
        if args.log:
            payload.update(first=first, last=last, contention=report)
            Path(args.log).write_text(json.dumps(payload) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--count", required=True, type=int)
    parser.add_argument("--affinity", required=True, choices=["off", "auto", "ordered"])
    parser.add_argument("--vcpu-map", type=cpu_map)
    parser.add_argument("--accel", choices=["kvm", "tcg"], default="kvm")
    parser.add_argument("--prealloc", required=True, choices=["off", "on"])
    parser.add_argument("--socket", required=True)
    parser.add_argument("--log")
    parser.add_argument("--scenario", default="qemu")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.vcpu_map is not None:
        if args.accel != "kvm":
            parser.error("--vcpu-map requires KVM")
        if len(args.vcpu_map) != args.count:
            parser.error("--vcpu-map must specify one host CPU per vCPU")
        unavailable = set(args.vcpu_map) - os.sched_getaffinity(0)
        if unavailable:
            parser.error(f"host CPUs outside this process's affinity: {sorted(unavailable)}")
    if args.command[:1] == ["--"]:
        args.command.pop(0)
    if len(os.fsencode(args.socket)) >= 108:
        # Linux sockaddr_un has 108 bytes including NUL; caller TMPDIR may be longer.
        with tempfile.TemporaryDirectory(prefix="agent-qmp-", dir="/tmp") as short:
            args.socket = str(Path(short) / "monitor")
            rc = run(args)
    else:
        rc = run(args)
    sys.exit(rc if rc >= 0 else 128 - rc)


if __name__ == "__main__":
    main()
