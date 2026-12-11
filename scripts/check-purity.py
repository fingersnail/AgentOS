#!/usr/bin/env python3
"""Check production source and the Git index before building a release."""
import argparse
from collections import Counter
from pathlib import Path
import re
import subprocess
import sys
import tomllib


ROOTS = ("Cargo.toml", "agents", "base", "components", "iface", "kernel", "runtime")
SOURCE = {".rs", ".toml", ".s", ".asm", ".ld", ".c", ".h", ".sh", ".py", ".json"}
ENTRYPOINTS = {
    ("kernel/src/lib.rs", "boot"),
    ("agents/install/src/lib.rs", "web-gateway"),
    ("agents/install/src/lib.rs", "run-program"),
}
EXPERIMENT = re.compile(
    r"(?<![a-zA-Z0-9])(?:m5|m8|m11|d(?:5[2-9]|[6-9][0-9])|q(?:[1-4]|[1-9][0-9]+)|t0[0-9]{3,})(?![a-zA-Z0-9])"
    r"|(?<![a-zA-Z0-9])(?:review[-_]|bench[-_])[a-zA-Z0-9_-]+", re.I,
)
EVALUATION = re.compile(
    r"/(?:opt/d[0-9]+|data/agent-os-results|tmp/agent-os-(?:t[0-9]+|rebuttal)|share/Projects/vAgent)(?:/|\b)"
)
TEST_SOURCE = re.compile(r'''(?:["'](?:\./|/)?|(?:\.\./)+)(?:tests|examples)/''')
REGISTER = re.compile(r'\.\s*scenario\s*\(\s*(?:"([^"\n]*)"|(?=[^"\s]))')


def git(*args):
    return subprocess.check_output(["git", *args])


def paths(*args):
    return {p.decode(errors="surrogateescape") for p in git(*args).split(b"\0") if p}


def development_members(source):
    manifest = tomllib.loads(source)
    workspace = manifest.get("workspace", {})
    for field in ("members", "default-members"):
        yield from workspace.get(field, ())
    for table in (manifest, workspace, *manifest.get("target", {}).values()):
        for field in ("dependencies", "build-dependencies", "dev-dependencies"):
            for dep in table.get(field, {}).values():
                if isinstance(dep, dict) and "path" in dep:
                    yield dep["path"]


def findings(path, source):
    """Count each distinct policy violation per file, independently of line numbers."""
    if path == "Cargo.toml":
        for entry in development_members(source):
            if {"tests", "examples"}.intersection(Path(entry).parts):
                yield ("dependency on development sources", entry, entry), 0
    for rule, pattern in (("experiment name", EXPERIMENT), ("evaluation path", EVALUATION),
                          ("dependency on development sources", TEST_SOURCE)):
        if path == "Cargo.toml" and pattern is TEST_SOURCE:
            continue
        if rule == "experiment name":
            for match in pattern.finditer(path):
                yield (rule, path, match[0]), 0
        for number, line in enumerate(source.splitlines(), 1):
            for match in pattern.finditer(line):
                yield (rule, match[0], match[0]), number
    for match in REGISTER.finditer(source):
        name = match[1] or "<dynamic>"
        if (path, name) not in ENTRYPOINTS:
            yield ("scenario registration", name, name), source.count("\n", 0, match.start()) + 1


def check(base):
    errors = []
    for path in sorted(paths("ls-files", "-z", "--", "tests/results")):
        errors.append(f"{path}: tracked test output")
    if base:
        base = git("rev-parse", "--verify", "--end-of-options", base + "^{commit}").decode().strip()
        files = paths("diff", "--no-renames", "--name-only", "-z", base, "--", *ROOTS)
        files.update(paths("ls-files", "--others", "--exclude-standard", "-z", "--", *ROOTS))
        previous = paths("ls-tree", "-rz", "--name-only", base, "--", *ROOTS)
    else:
        files = paths("ls-files", "-co", "--exclude-standard", "-z", "--", *ROOTS)
        previous = set()
    for name in sorted(files):
        path = Path(name)
        if path.suffix.lower() not in SOURCE or not path.is_file():
            continue
        if path.is_symlink():
            if any(part in {"tests", "examples"} for part in path.readlink().parts):
                errors.append(f"{name}: development source symlink")
            continue
        allowed = Counter()
        if name in previous:
            original = git("show", f"{base}:{name}").decode(errors="replace")
            allowed.update(key for key, _ in findings(name, original))
        for key, number in findings(name, path.read_text(errors="replace")):
            if allowed[key]:
                allowed[key] -= 1
            else:
                errors.append(f"{name}:{number}: {key[0]} ({key[2]})")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", help="report findings introduced since this revision")
    args = parser.parse_args()
    errors = check(args.base)
    if errors:
        print("\n".join(errors), file=sys.stderr)
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
