#!/usr/bin/env python3
"""Use a single whole-QEMU wait4 boundary for the two E3 guests."""
import json
import os
from pathlib import Path
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools/linux-ext"))
from process_account import run


def main(args):
    emulator = os.environ["E3_EMULATOR"]
    if "-machine" not in args:
        os.execv(emulator, [emulator, *args])
    folder = Path(os.environ["E3_OUTPUT"])
    memory = f"{int(os.environ.get('E3_GUEST_MEMORY_MIB', '1024'))}M"
    args[args.index("-m") + 1] = memory
    for index, arg in enumerate(args):
        if arg.startswith("memory-backend-ram,"):
            args[index] = ",".join("size=" + memory if field.startswith("size=") else field for field in arg.split(","))
    if os.environ["E3_SIDE"] == "linux":
        args[args.index("-kernel") + 1] = os.environ["E3_LINUX_KERNEL"]
        args[args.index("-append") + 1] = (
            "console=ttyS0 rdinit=/init panic=-1 net.ifnames=0 model_port=" + os.environ["E3_MODEL_PORT"])
        args.extend(["-initrd", os.environ["E3_INITRD"]])
    # Q1 needs only outbound model traffic. The unused inbound mapping is
    # identical on both guests and uses a host-allocated port.
    i = args.index("-netdev") + 1
    args[i] = args[i].split(",hostfwd=")[0] + ",hostfwd=tcp:127.0.0.1:0-:8080"
    settings = {f: args[args.index("-" + f) + 1] for f in ("machine", "cpu", "smp", "m", "netdev")}
    settings["nic"] = next(a for a in args if a.startswith("virtio-net-pci,"))
    settings["emulator"] = emulator
    settings["host_cpu_mask"] = sorted(os.sched_getaffinity(0))
    (folder / "machine.json").write_text(json.dumps(settings, indent=2) + "\n")
    env = os.environ.copy()
    if env.get("E3_SLIRP_PROBE"):
        counters = folder / "slirp.bin"
        counters.touch(exist_ok=False)
        env.update(LD_PRELOAD=env["E3_SLIRP_PROBE"], E3_NET_COUNTERS=str(counters))
    child = run([emulator, *args], env=env)
    usage = dict(user_ns=round(child.usage.ru_utime * 1e9), system_ns=round(child.usage.ru_stime * 1e9),
                 peak_rss_bytes=child.usage.ru_maxrss * 1024, pid=child.pid, started_ns=child.started_ns,
                 reaped_ns=child.reaped_ns, returncode=child.returncode, method="whole-qemu-wait4", samples=0)
    (folder / "usage.json").write_text(json.dumps(usage, indent=2) + "\n")
    if env.get("E3_SLIRP_PROBE"):
        names = ("model_tx", "other_tx", "poll_fill", "poll_dispatch", "timer")
        values = struct.iter_unpack("=QQQ", counters.read_bytes())
        net = {name: dict(calls=n, cpu_ns=cpu, packet_bytes=b)
               for name, (n, cpu, b) in zip(names, values, strict=True)}
        (folder / "net.json").write_text(json.dumps(net, indent=2) + "\n")
    # The shared launcher expects the wAgent debug-exit convention. Linux uses
    # ACPI poweroff; the extracted guest exit file independently checks the job.
    return 33 if os.environ["E3_SIDE"] == "linux" and child.returncode == 0 else child.returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
