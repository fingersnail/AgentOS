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


def freeze(destination, *, native_tools=False, with_observation=False):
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
        if with_observation:
            if not native_tools:
                raise ValueError("observation requires a native build")
            from paired_images import build
            build(destination, commit, build_env(Path(work)))
        else:
            build_images(destination, commit, build_env(Path(work)), native_tools=native_tools)


def build_commands(native_tools):
    stock_command = ["cargo", "build", "--locked", "--release", "-p", "agent-kernel",
                     "--target", "x86_64-unknown-none"]
    probe_command = [sys.executable, "-B", "tests/guest-probes/build.py"]
    if native_tools:
        stock_command.extend(["-p", "model-harness", "--features", "model-harness/native-tools"])
        probe_command.extend(["--features", "linux-scenarios,model-harness/native-tools"])
    return stock_command, probe_command


def build_images(destination, commit, env, *, native_tools=False):
    stock_command, probe_command = build_commands(native_tools)
    subprocess.run(stock_command, check=True, env=env)
    stock = Path(env["CARGO_TARGET_DIR"]) / "x86_64-unknown-none/release/agent-kernel"
    probe = Path(subprocess.check_output(probe_command, text=True, env=env).strip())
    destination.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=destination.parent) as tmp:
        stage = Path(tmp) / "images"
        stage.mkdir()
        record = dict(kernel_commit=commit, stock_command=stock_command, probe_command=probe_command)
        if native_tools:
            record["execution"] = "native-tools"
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
    identity = {k: record[k] for k in IDENTITY}
    execution = record.get("execution", "legacy")
    if execution == "native-tools":
        identity["execution"] = execution
    elif execution != "legacy":
        raise ValueError("unknown kernel execution mode")
    return identity


def identify(stock, probe, manifest, *, native_tools=False):
    record = json.loads(manifest.read_bytes())
    identity = verify(record)
    if any(k.startswith("observation_") or k == "pair_sha256" for k in record):
        from paired_images import validate
        validate(record, identity["kernel_commit"])
    if ("execution" in identity) != native_tools:
        raise ValueError("kernel execution mode does not match campaign")
    if native_tools or "stock_command" in record or "probe_command" in record:
        stock_command, probe_command = build_commands(native_tools)
        probe_argv = record.get("probe_command")
        if (record.get("stock_command") != stock_command or not isinstance(probe_argv, list)
                or probe_argv[1:] != probe_command[1:]):
            raise ValueError("kernel build commands differ from execution mode")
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
    return dict({k: build[k] for k in (*IDENTITY, "execution") if k in build},
                image_role=role, elf_sha256=build.get(role + "_elf_sha256"))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--native-tools", action="store_true")
    p.add_argument("--with-observation", action="store_true")
    args = p.parse_args()
    freeze(args.out, native_tools=args.native_tools, with_observation=args.with_observation)
