#!/usr/bin/env python3
"""Last check of the actual emulator argv, after the accounting and network shims."""
import json
import os
from pathlib import Path
import re
import sys


def check(argv, native, cpus, memory_mib):
    if sorted(os.sched_getaffinity(0)) != cpus:
        raise ValueError("CPU affinity changed")
    if native and (os.environ.get("AGENT_OS_TOOL_VOLUME") or os.environ.get("Q1_HOST_COMPUTE")):
        raise ValueError("native host override")
    return inspect_argv(argv, native, cpus, memory_mib)


def inspect_argv(argv, native, cpus, memory_mib):
    """Shared by the live launcher and the independent offline receipt check."""
    def values(key):
        return [argv[i + 1] for i, a in enumerate(argv) if a == key]

    def one(key):
        value, = values(key)
        return value

    forbidden = {"virtfs", "fsdev", "blockdev", "initrd", "cdrom", "readconfig", "add-fd",
                 "plugin", "incoming", "semihosting", "semihosting-config", "net", "nic",
                 "hda", "hdb", "hdc", "hdd", "fda", "fdb", "pflash", "option-rom", "virtfs_synth"}
    if any(x.startswith("-") and x.lstrip("-").split("=")[0] in forbidden for x in argv):
        raise ValueError("unapproved host channel")
    if "accel=kvm" not in one("-machine").split(","):
        raise ValueError("paired runs require KVM")
    if one("-m") != f"{memory_mib}M" or f"cpus={len(cpus)}" not in one("-smp").split(","):
        raise ValueError("memory or CPU allocation changed")
    drives = []
    for drive in values("-drive"):
        ids = [part[3:] for part in drive.split(",") if part.startswith("id=")]
        if len(ids) != 1:
            raise ValueError("ambiguous disk")
        drives.extend(ids)
    configs = values("-fw_cfg")
    files = [cfg for cfg in configs if not cfg.startswith("name=opt/agent-os/config,file=")]
    if len(configs) - len(files) != 1:
        raise ValueError("expected one gateway config")
    if native:
        if any(x.startswith("--") or re.match(r"^-[a-zA-Z_]+=", x) for x in argv):
            raise ValueError("unexpected argument form")
        if any(x.startswith(("AGENT_OS_TOOL_VOLUME=", "Q1_HOST_COMPUTE=")) for x in argv):
            raise ValueError("unexpected host override")
        if any(d.split(",")[0] not in {"virtio-blk-pci", "virtio-net-pci", "isa-debug-exit"}
               for d in values("-device")):
            raise ValueError("unapproved guest device")
        if any(not d.startswith("file=") or d.count("file=") != 1 or "readonly=on" in d
               or d.startswith(("file=nbd:", "file=ssh:", "file=http:", "file=https:", "file=json:"))
               for d in values("-drive")):
            raise ValueError("non-workspace drive")
        if (drives != ["d0", "d1"] or files
                or any(re.search("9p|vhost-user|virtiofs|drive=tools|loader,", d) for d in values("-device"))):
            raise ValueError("unexpected native drive, boot file or host mount")
        if (values("-serial") != ["stdio"] or values("-monitor") != ["none"]
                or values("-display") != ["none"] or values("-qmp") or values("-qmp-pretty")
                or any(not arg.startswith(("memory-backend-ram,", "iothread,")) for arg in values("-object"))):
            raise ValueError("unapproved console or backend")
        if values("-chardev") or not re.fullmatch(
                r"user,id=net0,hostfwd=tcp:127\.0\.0\.1:\d+-:8080", one("-netdev")):
            raise ValueError("unapproved transport")
    return dict(native=native, cpus=cpus, memory_mib=memory_mib, drives=drives, boot_files=len(files), kvm=True)


def main():
    data = json.loads(os.environ["NT_GUARD"])
    args = sys.argv[1:]
    record = check(args, data["native"], data["cpus"], data["memory_mib"])
    with Path(data["receipt"]).open("x") as stream:
        json.dump(record, stream)
    emulator = data["emulator"]
    os.execv(emulator, [emulator, *args])


if __name__ == "__main__":
    main()
