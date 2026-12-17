#!/usr/bin/env python3
"""Check the root Cargo workspace of a Git commit or tree without checking it out."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import tomllib
from collections import defaultdict
from pathlib import Path

GIT = ("git", "--no-replace-objects", "--no-optional-locks")


def materialize(tree, root):
    # Use verbatim blobs. git archive may drop manifests via export-ignore,
    # and checkout filters may change them. Never consult the index.
    entries = subprocess.check_output([*GIT, "ls-tree", "--full-tree", "-rz", tree])
    links = []
    with subprocess.Popen([*GIT, "cat-file", "--batch"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as blobs:
        for entry in entries.split(b"\0"):
            if not entry:
                continue
            info, name = entry.split(b"\t", 1)
            mode, kind, oid = info.split()
            path = root / os.fsdecode(name)
            if kind != b"blob" or not path.is_relative_to(root) or ".." in path.parts:
                raise ValueError(f"unsupported tree entry {name!r}")
            blobs.stdin.write(oid + b"\n")
            blobs.stdin.flush()
            header = blobs.stdout.readline().split()
            if header[:2] != [oid, b"blob"]:
                raise ValueError(f"cannot read {name!r}")
            data = blobs.stdout.read(int(header[2]))
            if blobs.stdout.read(1) != b"\n":
                raise ValueError(f"truncated blob for {name!r}")
            path.parent.mkdir(parents=True, exist_ok=True)
            if mode == b"120000":
                links.append((path, os.fsdecode(data)))
            else:
                path.write_bytes(data)
    if blobs.returncode:
        raise ValueError("git cat-file failed")
    for path, target in links:
        path.symlink_to(target)
    for path, _ in links:
        if not path.resolve().is_relative_to(root):
            raise ValueError(f"link outside candidate tree: {path.relative_to(root)}")


def check_lock(metadata, lock):
    # Cargo checks manifest constraints, including inactive target edges. Its
    # resolver can discard dangling references or stale path packages while
    # reading a lock. Check the recorded graph itself, across all targets.
    packages = lock["package"]
    refs = defaultdict(list)
    local = {}
    for n, package in enumerate(packages):
        name, version = package["name"], package["version"]
        full = f"{name} {version}"
        refs[name].append(n)
        refs[full].append(n)
        if "source" in package:
            source = package["source"].split("#", 1)[0]
            refs[f"{full} ({source})"].append(n)
        else:
            local[name, version] = n
    members = set(metadata["workspace_members"])
    todo = [local[p["name"], p["version"]] for p in metadata["packages"] if p["id"] in members]
    seen = set()
    while todo:
        n = todo.pop()
        if n in seen:
            continue
        seen.add(n)
        package = packages[n]
        edges = package.get("dependencies", [])
        if len(set(edges)) != len(edges):
            raise ValueError(f"duplicate lock dependency in {package['name']}")
        for dep in edges:
            if len(refs[dep]) != 1:
                raise ValueError(f"unresolved lock dependency {package['name']} -> {dep}")
            todo.extend(refs[dep])
    for n, package in enumerate(packages):
        if n not in seen:
            raise ValueError(f"unreachable lock package {package['name']} {package['version']}")


def check(root):
    for name in ("Cargo.toml", "Cargo.lock"):
        if not (root / name).is_file():
            raise ValueError(f"missing {name} in candidate root")
    env = dict(os.environ, CARGO_TARGET_DIR=str(root.parent / "target"),
               RUSTUP_AUTO_INSTALL="0", PWD=str(root))

    def output(*cmd):
        return subprocess.check_output(cmd, cwd=root, env=env, text=True)

    # --no-deps skips lock resolution. Filter metadata to avoid requiring
    # downloads of source archives for foreign platforms in the offline cache.
    host = output("rustc", "--print", "host-tuple").strip()
    metadata = json.loads(output("cargo", "metadata", "--offline", "--locked",
                                 "--format-version", "1", "--filter-platform", host))
    if Path(metadata["workspace_root"]) != root:
        raise ValueError("Cargo selected a workspace outside the candidate")
    for package in metadata["packages"]:
        if package["source"] is None:
            paths = [package["manifest_path"]]
            paths.extend(d["path"] for d in package["dependencies"] if "path" in d)
            for path in paths:
                if not Path(path).resolve().is_relative_to(root):
                    raise ValueError(f"path outside candidate tree: {path}")
    with (root / "Cargo.lock").open("rb") as f:
        check_lock(metadata, tomllib.load(f))
    return len(metadata["workspace_members"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", help="commit or tree in the current repository")
    args = parser.parse_args()
    try:
        tree = subprocess.check_output([*GIT, "rev-parse", "--verify", "--end-of-options",
                                        args.revision + "^{tree}"], text=True).strip()
        print(f"Checking tree {tree}", flush=True)
        # Cargo walks ancestor directories for configuration. A build temp
        # directory under the checkout would pick up its .cargo/config.toml.
        parent = Path(os.getenv("TMPDIR") or tempfile.gettempdir()).resolve()
        top = subprocess.run([*GIT, "rev-parse", "--show-toplevel"], capture_output=True,
                             text=True, check=False)
        if top.returncode == 0 and parent.is_relative_to(Path(top.stdout.rstrip("\n")).resolve()):
            raise ValueError("set TMPDIR outside the checkout")
        with tempfile.TemporaryDirectory(prefix="cargo-candidate-", dir=parent) as tmp:
            root = Path(tmp).resolve() / "source"
            root.mkdir()
            materialize(tree, root)
            members = check(root)
        print(f"OK {tree} ({members} workspace members)")
        return 0
    except subprocess.CalledProcessError as error:
        return error.returncode or 1
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        print(f"candidate check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
