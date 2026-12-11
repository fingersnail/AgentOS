"""Locate the source and archived measurements in their owning Git worktree."""
import os
from pathlib import Path
import subprocess
from urllib.parse import quote

from benchmarks.core import ROOT


def git(repo, *args):
    return subprocess.check_output(["git", "--no-optional-locks", "-C", str(repo), *args])


def worktrees():
    listing = git(ROOT, "worktree", "list", "--porcelain", "-z")
    return [Path(s[9:].decode()) for s in listing.split(b"\0") if s.startswith(b"worktree ")]


def worktree_data(path, repo):
    return path.is_relative_to(repo / "tests/results") or path.is_relative_to(repo / "target")


def source_path(path, folder, repo=ROOT):
    """Keep checked-in files portable and link to raw data in its owning worktree."""
    path = Path(path)
    if path.is_relative_to(folder) or (path.is_relative_to(repo) and not worktree_data(path, repo)):
        return os.path.relpath(path, folder)
    return str(path)


def link(path, folder, title):
    return f"[{title}](<{quote(source_path(path, folder))}>)"
