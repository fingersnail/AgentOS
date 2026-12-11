"""Prepare immutable A/B images away from the timing CPUs."""

import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

from benchmarks.artifacts import digest_file

ROOT = Path(__file__).resolve().parents[2]
FROZEN = "c60afe7f4844bdc3379e1e264fee9625d6f14bf4"
FUNCTIONAL = [8, 9, *range(18, 24)]
prep_cpus = sorted(set(FUNCTIONAL) & os.sched_getaffinity(0)) or FUNCTIONAL
PREP = ["taskset", "-c", ",".join(map(str, prep_cpus)), "nice", "-n", "19", "ionice", "-c", "3"]
# Published, byte-identified T0279 stock images. Other hosts can build from source.
PUBLISHED = Path(os.environ.get("AGENT_OS_BASELINE_IMAGES", ROOT / "target" / FROZEN))
PUBLISHED_HASH = {
    "release": "4e14fdb4338387688b2a63cb18103705973b5a6652d940a19ef3b28bcc89041d",
    "paper": "524e11751d967bd196cb253d110ec1c7f359242e3311f9683274f0a4eab78ccb",
}


def save(path, value):
    temporary = path.with_suffix(path.suffix + ".new")
    temporary.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")
    temporary.replace(path)


def git(*args, cwd=ROOT):
    return subprocess.check_output(["git", *args], cwd=cwd, text=True).strip()


def source_tree(folder, rev):
    src = folder / "src"
    if not src.exists():
        subprocess.run(
            [*PREP, "git", "worktree", "add", "--quiet", "--detach", "--no-checkout", src, rev],
            cwd=ROOT,
            check=True,
        )
        subprocess.run(
            [
                *PREP,
                "git",
                "sparse-checkout",
                "set",
                "--no-cone",
                "/*",
                "!/tests/results/",
                "!/tools/measurements/",
            ],
            cwd=src,
            check=True,
        )
        subprocess.run([*PREP, "git", "checkout", "--quiet", "--detach", rev], cwd=src, check=True)
    if git("rev-parse", "HEAD", cwd=src) != rev or git(
        "status", "--porcelain", "--untracked-files=no", cwd=src
    ):
        raise ValueError(f"prepared source changed: {src}")
    return src


def image(cache, rev, kind):
    method = "cargo-" + kind
    folder = cache / rev
    folder.mkdir(parents=True, exist_ok=True)
    out = folder / (kind + ".elf")
    receipt = folder / (kind + ".json")
    with (folder / "build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        manifest = os.environ.get("AGENT_OS_EXPERIMENT_IMAGES")
        entry = None if not manifest else json.loads(Path(manifest).read_bytes()).get(rev, {}).get(kind)
        if receipt.exists() and out.is_file():
            record = json.loads(receipt.read_bytes())
            if (record["commit"], record["recipe"], record["sha256"]) == (
                rev,
                method,
                digest_file(out),
            ) and (entry is None or record["sha256"] == entry["sha256"]):
                return record
        published = PUBLISHED / (kind + ".elf")
        probe = None
        temporary_elf = out.with_suffix(".pending.elf")
        if entry is not None:
            binary = Path(manifest).resolve().parent / entry["path"]
            if digest_file(binary) != entry["sha256"]:
                raise ValueError(f"registered {kind} ELF digest mismatch")
            shutil.copyfile(binary, temporary_elf)
            command = ["verified ELF", str(binary)]
            probe = entry.get("probe_sha256")
        elif (
            rev == FROZEN
            and kind in PUBLISHED_HASH
            and published.is_file()
            and digest_file(published) == PUBLISHED_HASH[kind]
        ):
            shutil.copyfile(published, temporary_elf)
            command = ["copy published T0279 ELF", str(published)]
        else:
            src = source_tree(folder, rev)
            env = {**os.environ, "CARGO_TARGET_DIR": str(folder / "cargo"), "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "6")}
            kernel_features = tomllib.loads((src / "kernel/Cargo.toml").read_text()).get("features", {})
            external = kind in ("paper", "python", "warm") and "acceptance" not in kernel_features
            if kind == "d57" or external:
                command = [sys.executable, "-B", "tests/guest-probes/build.py"]
                if kind == "d57":
                    command.append("--retention")
                with (folder / (kind + "-build.log")).open("w") as log:
                    built = subprocess.check_output(
                        [*PREP, *command], cwd=src, env=env, stderr=log, text=True
                    )
                binary = Path(built.strip().splitlines()[-1])
            else:
                command = [
                    "cargo",
                    "build",
                    "-j",
                    env["CARGO_BUILD_JOBS"],
                    "--locked",
                    "--release",
                    "--no-default-features",
                    "--target",
                    "x86_64-unknown-none",
                    "-p",
                    "agent-kernel",
                    "--bin",
                    "agent-kernel",
                ]
                if kind in ("paper", "warm"):
                    command.extend(["--features", "acceptance,diagnostics,install-linux/scenarios"])
                if kind == "python":
                    command.extend(["--features", "install-linux/scenarios"])
                with (folder / (kind + "-build.log")).open("w") as log:
                    subprocess.run([*PREP, *command], cwd=src, env=env, stdout=log, stderr=log, check=True)
                binary = Path(env["CARGO_TARGET_DIR"]) / "x86_64-unknown-none/release/agent-kernel"
            shutil.copyfile(binary, temporary_elf)
        temporary_elf.replace(out)
        record = dict(
            kind=kind,
            commit=rev,
            path=str(out),
            sha256=digest_file(out),
            recipe=method,
            probe_sha256=probe,
            command=list(map(str, command)),
        )
        save(receipt, record)
        return record
