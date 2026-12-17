#!/usr/bin/env python3
"""Last check of the actual emulator argv, after the accounting and network shims."""
import json
import os
from pathlib import Path
import re
import sys


def check(argv, native, cpus, memory_mib):
    def values(key):
        return [argv[i + 1] for i, a in enumerate(argv) if a == key]

    def one(key):
        value, = values(key)
        return value

    if any(x in argv for x in ("-virtfs", "-fsdev", "-blockdev", "-initrd", "-cdrom", "-readconfig",
                               "-plugin", "-incoming", "-semihosting", "-hda", "-hdb", "-net", "-nic")):
        raise ValueError("unapproved host channel")
    if "accel=kvm" not in one("-machine").split(","):
        raise ValueError("paired runs require KVM")
    if (one("-m") != f"{memory_mib}M" or f"cpus={len(cpus)}" not in one("-smp").split(",")
            or sorted(os.sched_getaffinity(0)) != cpus):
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
        if (drives != ["d0", "d1"] or files or os.environ.get("AGENT_OS_TOOL_VOLUME")
                or any(re.search("9p|vhost-user|virtiofs|drive=tools|loader,", d) for d in values("-device"))):
            raise ValueError("unexpected native drive, boot file or host mount")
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
