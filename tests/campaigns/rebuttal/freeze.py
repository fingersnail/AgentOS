"""Build and identify the stock and probe ELFs from one clean remote checkout."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def freeze(destination):
    if socket.gethostname().split(".")[0] != "gpusrv62":
        raise ValueError("freeze requires the gpusrv62 build worker")
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    changes = subprocess.check_output(["git", "status", "--porcelain"], text=True).splitlines()
    if os.environ.get("AGENT_OS_REMOTE_WORKER") == "1" and os.environ.get("CARGO_TARGET_DIR"):
        build = Path(os.environ["CARGO_TARGET_DIR"])
        for name, target in (("target", build), ("tests/results", build.parent / "results")):
            path = Path(name)
            if path.is_symlink() and path.resolve() == target.resolve() and "?? " + name in changes:
                changes.remove("?? " + name)
    if changes:
        raise ValueError("freeze requires a clean build checkout")
    sys.path.insert(1, str(Path(__file__).resolve().parents[3] / "tools"))
    from worker_scratch import build_env, parent
    # Direct launchers can still export a target in an old control directory.
    # Publish both images outside this per-freeze build before releasing it.
    with TemporaryDirectory(prefix="freeze-", dir=parent()) as work:
        build_images(destination, commit, build_env(Path(work)))


def build_images(destination, commit, env):
    stock_command = ["cargo", "build", "--locked", "--release", "-p", "agent-kernel",
                     "--target", "x86_64-unknown-none"]
    probe_command = [sys.executable, "-B", "tests/guest-probes/build.py"]
    subprocess.run(stock_command, check=True, env=env)
    stock = Path(env["CARGO_TARGET_DIR"]) / "x86_64-unknown-none/release/agent-kernel"
    probe = Path(subprocess.check_output(probe_command, text=True, env=env).strip())
    destination.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=destination.parent) as tmp:
        stage = Path(tmp) / "images"
        stage.mkdir()
        record = dict(kernel_commit=commit, stock_command=stock_command, probe_command=probe_command)
        for role, source in (("stock", stock), ("probe", probe)):
            target = stage / source.name
            shutil.copyfile(source, target)
            record[role + "_elf_sha256"] = digest(target)
        (stage / "kernel-build.json").write_text(json.dumps(record, indent=2) + "\n")
        stage.rename(destination)
    print(destination / "kernel-build.json")


IDENTITY = ("kernel_commit", "stock_elf_sha256", "probe_elf_sha256")


def verify(record):
    if not re.fullmatch("[0-9a-f]{40}", record["kernel_commit"]):
        raise ValueError("missing or invalid kernel build commit")
    hashes = [record[k] for k in IDENTITY[1:]]
    if hashes[0] == hashes[1] or any(not re.fullmatch("[0-9a-f]{64}", h) for h in hashes):
        raise ValueError("stock and probe require distinct ELF digests")
    return {k: record[k] for k in IDENTITY}


def identify(stock, probe, manifest):
    record = json.loads(manifest.read_bytes())
    identity = verify(record)
    for role, path in (("stock", stock), ("probe", probe)):
        if digest(path) != identity[role + "_elf_sha256"]:
            raise ValueError(f"{role} ELF differs from the frozen build")
    return identity


def image_role(experiment, key):
    if experiment == "E0":
        return "linux-only"
    if experiment in ("E3", "E4", "E5") or experiment == "E6" and not key.startswith(("model-io-","native-")):
        return "probe"
    return "stock"


def cell_identity(build, experiment, key):
    role = image_role(experiment, key)
    return dict(build, image_role=role, elf_sha256=build.get(role + "_elf_sha256"))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", type=Path, required=True)
    freeze(p.parse_args().out)
