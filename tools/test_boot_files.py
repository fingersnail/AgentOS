#!/usr/bin/env python3
"""Compare the boot-files guest's serial fingerprints with its input files."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import tempfile

LAUNCHER = Path(__file__).resolve().with_name("run-qemu.sh")
PRIVATE_MARKER = b"boot-file-fixture-body-must-stay-private"


def check_files(command, directory, files):
    arguments = [*command, "--config", "boot.conf"]
    expected = [f"boot-files: count={len(files)}"]
    for name, path in files.items():
        arguments.extend(["--file", f"{name}={path.name}"])
    for name, path in sorted(files.items()):
        data = path.read_bytes()
        expected.append(f"boot-files: name={name} len={len(data)} sha256={hashlib.sha256(data).hexdigest()}")
    expected.append("boot-files: ok")

    result = subprocess.run(arguments, cwd=directory, capture_output=True, timeout=60)
    if PRIVATE_MARKER in result.stdout or PRIVATE_MARKER in result.stderr:
        raise RuntimeError("fixture contents appeared in guest or launcher output")
    if result.returncode:
        raise RuntimeError(f"boot-files exited with status {result.returncode}")
    lines = [line for line in result.stdout.splitlines() if line.startswith(b"boot-files:")]
    if lines != [line.encode("ascii") for line in expected]:
        raise RuntimeError(f"guest metadata differs from host metadata for {list(files)}")
    print("\n".join(expected))


def check_rejections(command, directory):
    cases = [
        (["input"], "requires NAME=PATH"),
        (["=empty"], "invalid --file name"),
        (["/=empty"], "invalid --file name"),
        (["ação=empty"], "invalid --file name"),
        (["x" * 38 + "=empty"], "invalid --file name"),
        (["a=missing"], "readable regular file"),
        (["a=."], "readable regular file"),
        (["a=empty", "a=empty"], "duplicate --file name"),
        (["max=limit", "extra=small, a=b"], "32 MiB"),
    ]
    for specs, diagnostic in cases:
        arguments = [arg for spec in specs for arg in ("--file", spec)]
        result = subprocess.run([*command, *arguments], cwd=directory, capture_output=True, timeout=60)
        if not result.returncode or result.stdout or diagnostic.encode() not in result.stderr:
            raise RuntimeError(f"launcher did not reject {specs!r} before boot")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--accel", choices=("auto", "kvm", "tcg"), default="auto")
    parser.add_argument("--kernel", type=Path)
    args = parser.parse_args()
    command = [str(LAUNCHER), "--no-forward", "--scenario", "boot-files", "--accel", args.accel]
    if args.kernel:
        command.extend(["--kernel", str(args.kernel.resolve())])

    with tempfile.TemporaryDirectory(prefix="agent-os-boot-files-") as tmp:
        root = Path(tmp)
        small = root / "small, a=b"
        small.write_bytes(b"\x00\xff" + PRIVATE_MARKER + b"\r\n")
        large = root / "large.bin"
        # Distinct page contents expose missing, duplicated, or reordered frames.
        large.write_bytes(hashlib.shake_256(b"agent-os boot file fixture").digest((2 << 20) + 1))
        empty = root / "empty"
        empty.touch()
        (root / "boot.conf").write_bytes(b"FIXTURE=" + PRIVATE_MARKER + b"\n")
        with (root / "limit").open("wb") as limit:
            limit.truncate(32 << 20)
        check_rejections(command, root)
        check_files(command, root, {"program": large, "input.bin": small})
        check_files(command, root, {"x" * 37: empty})
        check_files(command, root, {})


if __name__ == "__main__":
    main()
