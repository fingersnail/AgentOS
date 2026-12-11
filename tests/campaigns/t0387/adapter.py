"""Launch the locked headless client against the isolated simulator."""
from pathlib import Path


def command(endpoint):
    here = Path(__file__).resolve().parent
    modules = here / "toolchain/node_modules"
    cli = "@deepseek-ai/dsh/lib/bin.js"
    if not (modules / cli).is_file() or not (modules / "node-linux-x64/bin/node").is_file():
        raise FileNotFoundError("install the pinned T0387 test toolchain before running dsh")
    mounts = ["--ro-bind", str(modules), "/cli/node_modules",
              "--ro-bind", str(here / "model.yml"), "/driver/dsh-model.yml",
              "--symlink", "/cli/node_modules/node-linux-x64/bin/node", "/cli/node"]
    argv = ["/cli/node", "/cli/node_modules/" + cli, "--profile", "headless", "--patch", "/driver/dsh-model.yml",
            "--json", "--permission-mode", "workspace-write", "--approval-policy", "never"]
    return mounts, argv, {"Q1_LOCAL_KEY": "local-fixture", "Q1_DSH_URL": endpoint}
