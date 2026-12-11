"""Verify the published design and the specific deployment selected at freeze."""
import json
from pathlib import Path
import platform
import shutil
import subprocess
import time

from benchmarks.artifacts import digest_file, save_json
from benchmarks.core import ROOT
from q1.trace import MANIFEST

HASHES = {
    "E0": "12e4e19de2d31a9143052a5d99887807af6fae60aecc30a02d5f35648e6ccbfe",
    "E1": "5907e706d6a9d2d5b7eabe38da77348f56e6999856b866c25926cb59c3d4122a",
    "E3": "e87efb84ea5a2a7fbf212dd7bdcaf4a8bb18e600c1026cbe17a6bfef7f215c2b",
    "E4": "8ad5b9e9a7de4eb236af2f321d8c02e882613d1b5d6676470436bd049f95c6ac",
    "E5": "28acdbfd74eb1798b5a1249afe4838650920c263f348beb3b54a5a9bc1d6d6ef",
    "E6": "fb642a3a30d23d80f43e04be89ea1c0edcd224c532ba8cbae6d23f5b216f1287",
}


def design(name):
    path = Path(__file__).parent / "register" / (name + ".json")
    if digest_file(path) != HASHES[name]:
        raise ValueError(f"{name} registration changed")
    spec = json.loads(path.read_bytes())
    for filename, expected in spec["input_sha256"].items():
        if digest_file(ROOT / filename) != expected:
            raise ValueError(f"{name} registered input changed: {filename}")
    return spec


def versions():
    base = Path.home() / ".cache/agent-os-linux-ext"
    paths = dict(linux_kernel=base / "boot" / ("vmlinuz-" + platform.release()),
                 scheduler=base / "wait.bpf.o", clock=base / "step-clock", python=Path("/usr/bin/python3"))
    for cli in ("codex", "claude"):
        binary = Path(shutil.which(cli) or cli).resolve(strict=True)
        if cli == "codex" and binary.suffix == ".js":
            binary, = binary.parents[1].glob("node_modules/@openai/codex-linux-*/vendor/*/bin/codex")
        paths[cli] = binary
    return {role: dict(path=str(path.resolve()), sha256=digest_file(path)) for role, path in paths.items()}


def freeze(args):
    from q1.stage_terminal import registered_points
    for name in HASHES:
        design(name)
    if digest_file(args.publication / "manifest.json") != MANIFEST:
        raise ValueError("D31 publication manifest changed")
    cfg = json.loads((ROOT / "tests/fixtures/m9-stage2.json").read_bytes())
    _, inputs = registered_points(args.terminal_inputs, cfg["terminal"], False)
    files = {p.resolve() for p in [args.paper_kernel, args.probe_kernel, args.publication / "manifest.json", *inputs]}
    deployment = dict(registration=HASHES, revision=subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(), versions=versions(),
        paths={k: str(getattr(args, k).resolve()) for k in ("paper_kernel", "probe_kernel", "publication", "terminal_inputs")},
        inputs={str(p): digest_file(p) for p in sorted(files)})
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("x") as stream:
        json.dump(deployment, stream, indent=2)
        stream.write("\n")
    print(digest_file(args.out), args.out)


def input_differences(expected, actual):
    return {
        name: {"frozen": expected.get(name), "actual": actual.get(name)}
        for name in sorted(expected.keys() | actual.keys())
        if expected.get(name) != actual.get(name)
    }


def audit_inputs(frozen, deployment_sha256, out):
    tools = versions()
    expected_tools = {name: tool["sha256"] for name, tool in frozen["versions"].items()}
    actual_tools = {name: tool["sha256"] for name, tool in tools.items()}
    inputs = {name: digest_file(Path(name)) for name in frozen["inputs"]}
    changes = dict(tools=input_differences(expected_tools, actual_tools),
                   inputs=input_differences(frozen["inputs"], inputs))
    observed_ns = time.time_ns()
    path = out / "input-audits" / f"{observed_ns}.json"
    report = dict(deployment_sha256=deployment_sha256, observed_ns=observed_ns,
                  versions=tools, inputs=inputs, changes=changes)
    save_json(path, report)
    for role in ("paper_kernel", "probe_kernel"):
        image = frozen["paths"][role]
        if image not in inputs or image in changes["inputs"]:
            raise ValueError(f"frozen {role} ELF differs from the deployment; see {path}")
    return path, report


def load_freeze(args):
    if not args.freeze or not args.sha256 or digest_file(args.freeze) != args.sha256:
        raise ValueError("formal run requires the registered deployment file and its pinned SHA-256")
    frozen = json.loads(args.freeze.read_bytes())
    if frozen["registration"] != HASHES:
        raise ValueError("experiment designs differ from the frozen registration")
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if revision != frozen["revision"] or subprocess.run(["git", "diff", "--quiet", "HEAD", "--", "tests", "tools",
                                                        "components", "kernel", "agents"], cwd=ROOT).returncode:
        raise ValueError("formal checkout differs from the freeze revision")
    audit_inputs(frozen, args.sha256, args.out)
    for name, path in frozen["paths"].items():
        setattr(args, name, Path(path))
