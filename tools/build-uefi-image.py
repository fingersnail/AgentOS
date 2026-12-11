#!/usr/bin/env python3
"""Build a new GPT image with a FAT32 removable-media UEFI boot path."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))


def run(args):
    subprocess.run(args, cwd=ROOT, check=True)


def build_loader(target):
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], cwd=ROOT, text=True).strip())
    # Cargo resolves the standard library workspace, including r-efi-alloc, when building core.
    vendor = sysroot / "lib/rustlib/src/rust/library/vendor"
    run(["cargo", "build", "--release", "--locked", "-Z", "build-std=core",
         "--config", f'patch.crates-io.r-efi.path="{vendor}/r-efi-5.3.0"',
         "--config", f'patch.crates-io.r-efi-alloc.path="{vendor}/r-efi-alloc-2.1.0"',
         "--manifest-path", "base/uefi-loader/Cargo.toml", "--target-dir", target,
         "--target", "x86_64-unknown-uefi"])
    return target / "x86_64-unknown-uefi/release/agent-uefi-loader.efi"


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("image", type=Path)
    p.add_argument("--kernel", type=Path)
    p.add_argument("--config", type=Path)
    p.add_argument("--file", action="append", default=[], metavar="NAME=PATH")
    args = p.parse_args()
    image = args.image.absolute()
    if image.exists() or image.is_symlink():
        p.error("output already exists")
    for tool in ("sgdisk", "mkfs.fat", "mmd", "mcopy"):
        if not shutil.which(tool):
            p.error(f"{tool} is required (gdisk, dosfstools and mtools)")
    inputs = {}
    for item in args.file:
        name, sep, path = item.partition("=")
        if not sep or not re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_.-]{0,36}", name):
            p.error(f"invalid boot file {item!r}")
        if name.lower() in inputs:
            p.error(f"duplicate FAT filename {name!r}")
        inputs[name.lower()] = (name, Path(path).resolve(strict=True))
    if len(inputs) > 128 or sum(path.stat().st_size for _, path in inputs.values()) > 32 << 20:
        p.error("the loader accepts at most 128 boot files and 32 MiB total")
    if any(not path.is_file() for _, path in inputs.values()):
        p.error("boot file inputs must be regular files")
    if args.config and (not args.config.is_file() or args.config.stat().st_size > 65536):
        p.error("boot configuration must be a regular file of at most 64 KiB")
    target = DEFAULT_TARGET.resolve() / "baremetal"
    if args.kernel:
        kernel = args.kernel.resolve(strict=True)
    else:
        run(["cargo", "build", "--locked", "-p", "agent-kernel", "--target-dir", target,
             "--target", "x86_64-unknown-none", "--release"])
        kernel = target / "x86_64-unknown-none/release/agent-kernel"
    loader = build_loader(target / "efi")
    image.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=image.parent) as tmp:
        disk = Path(tmp) / "disk.raw"
        # 1 MiB alignment, leave room for backup GPT outside the ESP.
        payload = kernel.stat().st_size + loader.stat().st_size + sum(v.stat().st_size for _, v in inputs.values())
        mib = max(96, (payload >> 20) + 32)
        with disk.open("wb") as f:
            f.truncate((mib + 2) << 20)
        run(["sgdisk", "-n", f"1:2048:+{mib}M", "-t", "1:ef00", "-c", "1:EFI System", disk])
        run(["mkfs.fat", "-F", "32", "--offset", "2048", disk, str(mib * 1024)])
        fat = f"{disk}@@1048576"
        for directory in ("EFI", "EFI/BOOT", "EFI/agent-os", "EFI/agent-os/files"):
            run(["mmd", "-i", fat, "::/" + directory])
        for source, dest in [(loader, "EFI/BOOT/BOOTX64.EFI"), (kernel, "EFI/agent-os/kernel.elf")]:
            run(["mcopy", "-i", fat, source, "::/" + dest])
        if args.config:
            run(["mcopy", "-i", fat, args.config.absolute(), "::/EFI/agent-os/boot.cfg"])
        for name, source in inputs.values():
            run(["mcopy", "-i", fat, source, "::/EFI/agent-os/files/" + name])
        os.link(disk, image)


if __name__ == "__main__":
    main()
