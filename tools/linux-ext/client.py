#!/usr/bin/env python3
"""Attach the session tools to one installed CLI without changing its configuration."""
import os
from pathlib import Path
import shutil
import sys

from clients import options

SHIMS = Path(__file__).resolve().parent / "bin"


def original_path():
    return os.pathsep.join(part for part in os.get_exec_path() if Path(part).resolve() != SHIMS)


def executable(cli, search_path):
    key = "M7_EXEC_" + cli.upper()
    path = shutil.which(os.environ.get(key, cli), path=search_path)
    if path and Path(path).resolve() == (SHIMS / cli).resolve():
        raise ValueError(f"{key} must point to the installed {cli} executable")
    return os.path.abspath(path) if path else None


def main(cli, args):
    binary = executable(cli, original_path())
    if not binary:
        sys.exit(f"cannot find the installed {cli} executable")
    stats = os.environ.get("M7_INTERPRETER_STATS")
    extra = options(cli, Path.cwd(), stats) if os.environ.get("M7_INTERPRETER_MODE") != "off" else []
    os.execv(binary, [binary, *extra, *args])


if __name__ == "__main__":
    if sys.argv[1:2] not in (["codex"], ["claude"]):
        sys.exit("usage: client.py codex|claude [CLI arguments ...]")
    main(sys.argv[1], sys.argv[2:])
