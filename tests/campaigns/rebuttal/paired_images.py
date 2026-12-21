"""Build a separate, non-timed observation ELF alongside the native pair.

Use fresh Cargo target directories and compare the resolved features recorded
by Cargo for the actual release artifacts, before the scenario build can add
any other features. No observer role is selectable by a campaign cell.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

from freeze import build_commands, digest

FEATURE = "model-harness/native-observation"
FILES = {"stock": "agent-kernel", "observation": "agent-observation-kernel",
         "probe": "agent-probe-kernel"}
TARGET = "x86_64-unknown-none"


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def fingerprint(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"),
                                     ensure_ascii=False).encode()).hexdigest()


def multiboot(path):
    sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools"))
    try:
        from worker_scratch import parent
    finally:
        sys.path.pop(0)
    with TemporaryDirectory(dir=parent()) as tmp:
        converted = Path(tmp) / "expected.elf"
        subprocess.run(["objcopy", "--strip-all", "-O", "elf32-i386", path, converted], check=True)
        return digest(converted)


def features(directory):
    table = {}
    root = directory / TARGET / "release"
    # Cargo's hierarchical and flat layouts encode the same unit metadata.
    flat = list((root / ".fingerprint").glob("*/*.json"))
    nested = list((root / "build").glob("*/*/fingerprint/*.json"))
    require(bool(flat) != bool(nested), "missing or mixed Cargo fingerprints")
    for p in sorted(flat or nested):
        if not p.name.startswith(("lib-", "bin-")):
            continue
        data = json.loads(p.read_bytes())
        # The final directory suffix is Cargo's unit hash and changes with
        # features. The unit source and target must stay identical.
        name = p.parent.name.rsplit("-", 1)[0] if flat else p.parents[2].name
        flags = fingerprint([data[k] for k in ("rustc", "target", "path", "profile", "rustflags", "config")])
        key = f"{name}/{p.stem}/{flags}"
        require(key not in table, "ambiguous Cargo artifact")
        table[key] = sorted(json.loads(data["features"]))
    return table


def check_features(stock, observation):
    require(stock.keys() == observation.keys(), "different target graph")
    expected = {"model-harness": "native-observation", "wagent-native-core": "observation"}
    changed = set()
    for key, base in stock.items():
        crate = key.split("/")[0]
        extra = expected.get(crate)
        require(isinstance(base, list) and sorted(set(base)) == base, "bad feature set")
        if extra:
            require(crate not in changed and extra not in base, "observation in measured build")
            if crate == "model-harness":
                require("native-tools" in base, "native tools missing")
            changed.add(crate)
        require(observation[key] == sorted(base + ([extra] if extra else [])), "unapproved feature delta " + key)
    require(changed == expected.keys(), "missing observation features")


def toolchain(env):
    def output(*args):
        return subprocess.check_output(args, env=env, text=True).strip()
    # Never publish the worker's environment values.
    return dict(commit=output("git", "rev-parse", "HEAD"), lock=digest(Path("Cargo.lock")),
                rustc=output("rustc", "-vV"), cargo=output("cargo", "-V"),
                compiler=digest(Path(output("rustup", "which", "rustc"))),
                builder=digest(Path(output("rustup", "which", "cargo"))),
                target=TARGET, environment=fingerprint({k: v for k, v in env.items() if k != "CARGO_TARGET_DIR"}))


def validate(record, commit, *, directory=None):
    from freeze import verify
    verify(record)
    stock, probe = build_commands(True)
    require(record["kernel_commit"] == commit and record["execution"] == "native-tools"
            and record["stock_command"] == stock and record["observation_command"] == stock + ["--features", FEATURE]
            and record["probe_command"][1:] == probe[1:], "wrong source or build command")
    common = record["build_identity"]
    require(common["commit"] == commit and common["target"] == TARGET
            and common["rustc"] and common["cargo"]
            and all(re.fullmatch("[0-9a-f]{64}", common[k])
                    for k in ("lock", "compiler", "builder", "environment")), "unbound build identity")
    check_features(record["stock_features"], record["observation_features"])
    seen = set()
    for role, name in FILES.items():
        for kind in ("elf", "multiboot"):
            h = record[role + "_" + kind + "_sha256"]
            require(re.fullmatch("[0-9a-f]{64}", h) and h not in seen, "ambiguous image")
            seen.add(h)
            if directory is not None:
                path = directory / name
                require(path.is_file() and not path.is_symlink() and
                        (digest(path) if kind == "elf" else multiboot(path)) == h, "wrong " + role + " " + kind)
    require(record["pair_sha256"] == fingerprint({k: v for k, v in record.items() if k != "pair_sha256"}),
            "changed build binding")
    return record["pair_sha256"]


def build(destination, commit, env):
    stock, probe = build_commands(True)
    observer = stock + ["--features", FEATURE]
    common = toolchain(env)
    require(common["commit"] == commit, "changed commit")
    record = dict(kernel_commit=commit, execution="native-tools", build_identity=common,
                  stock_command=stock, probe_command=probe, observation_command=observer)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=destination.parent) as tmp:
        stage = Path(tmp) / "images"
        stage.mkdir()
        base = Path(env["CARGO_TARGET_DIR"])
        for role, command in (("stock", stock), ("observation", observer)):
            target = base / role
            target.mkdir()
            build_env = dict(env, CARGO_TARGET_DIR=str(target))
            require(toolchain(build_env) == common, "build environment drift")
            subprocess.run(command, check=True, env=build_env)
            record[role + "_features"] = features(target)
            shutil.copyfile(target / TARGET / "release/agent-kernel", stage / FILES[role])
        check_features(record["stock_features"], record["observation_features"])
        path = subprocess.check_output(probe, text=True, env=dict(env, CARGO_TARGET_DIR=str(base / "stock")))
        shutil.copyfile(Path(path.strip()), stage / FILES["probe"])
        require(toolchain(env) == common and not subprocess.check_output(
            ["git", "--no-optional-locks", "status", "--porcelain"], env=env), "source drift during freeze")
        for role, name in FILES.items():
            record[role + "_elf_sha256"] = digest(stage / name)
            record[role + "_multiboot_sha256"] = multiboot(stage / name)
        record["pair_sha256"] = fingerprint(record)
        validate(record, commit, directory=stage)
        (stage / "kernel-build.json").write_text(json.dumps(record, indent=2) + "\n")
        stage.rename(destination)
    print(destination / "kernel-build.json")
