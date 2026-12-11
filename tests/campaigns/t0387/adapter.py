"""Launch the locked headless client against the isolated simulator."""
import json
import os
from pathlib import Path


NODE = "node-linux-x64/bin/node"
ENTRY = "@deepseek-ai/dsh/lib/bin.js"


def installed_toolchain(campaign, fingerprint):
    """Verify the registered host installation before copying it into a Linux guest."""
    modules = Path(os.environ.get("AGENT_OS_DSH_MODULES", campaign / "toolchain/node_modules")).resolve()
    if not modules.is_dir():
        raise FileNotFoundError(f"Missing pinned dsh installation at {modules}")
    lock = modules.parent / "package-lock.json"
    pins = {
        "lock_sha256": (lock, fingerprint(campaign / "toolchain/package-lock.json")),
        "node_sha256": (modules / NODE, "53fb205ae78805130177e24bcb459a69a1518c8d98f8965f31d85aae7ea840fc"),
        "entry_sha256": (modules / ENTRY, "36f86742e0c3cc1c3b2dbaa6582ee00b0c37bc4f5a190f7531b5303bf3efb6d9"),
    }
    receipt = {}
    for field, (path, expected) in pins.items():
        digest = fingerprint(path)
        if digest != expected:
            raise ValueError(f"dsh toolchain digest differs for {path.name}")
        receipt[field] = digest
    packages = json.loads(lock.read_bytes())["packages"]
    for field, package in (("dsh", "@deepseek-ai/dsh"), ("node", "node-linux-x64")):
        version = json.loads((modules / package / "package.json").read_bytes())["version"]
        if version != packages["node_modules/" + package]["version"]:
            raise ValueError(f"dsh toolchain version differs for {package}")
        receipt[field] = version
    receipt["model_config_sha256"] = fingerprint(campaign / "model.yml")
    return modules, receipt


def command(endpoint):
    here = Path(__file__).resolve().parent
    modules = here / "toolchain/node_modules"
    if not (modules / ENTRY).is_file() or not (modules / NODE).is_file():
        raise FileNotFoundError("install the pinned T0387 test toolchain before running dsh")
    mounts = ["--ro-bind", str(modules), "/cli/node_modules",
              "--ro-bind", str(here / "model.yml"), "/driver/dsh-model.yml",
              "--symlink", "/cli/node_modules/" + NODE, "/cli/node"]
    argv = ["/cli/node", "/cli/node_modules/" + ENTRY, "--profile", "headless", "--patch", "/driver/dsh-model.yml",
            "--json", "--permission-mode", "workspace-write", "--approval-policy", "never"]
    return mounts, argv, {"Q1_LOCAL_KEY": "local-fixture", "Q1_DSH_URL": endpoint}
