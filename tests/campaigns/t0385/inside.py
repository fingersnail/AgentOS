"""Enter the Linux guest's unprivileged worker with its frozen replay plan."""
import asyncio
import json
import os
from pathlib import Path

from worker import ModelPool, replay
from matched import pool_factory, worker_file_limits


def main(sandbox_type=None):
    settings = dict(word.split("=", 1) for word in Path("/proc/cmdline").read_text().split() if "=" in word)
    port = int(settings["model_port"])
    plan = json.loads(Path("/driver/plan.json").read_bytes())
    limits = worker_file_limits(plan)
    os.setgroups([])
    os.setgid(1000)
    os.setuid(1000)
    out = Path("/measure")
    (out / "worker-limits.json").write_text(json.dumps(limits) + "\n")
    pool = pool_factory(plan) if "native_recipes" in plan else ModelPool
    options = {} if sandbox_type is None else {"sandbox_type": sandbox_type}
    result = asyncio.run(replay(plan, out, port, model_host="10.0.2.2", pool_type=pool, **options))
    (out / "linux-summary.json").write_text(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()
