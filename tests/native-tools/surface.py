#!/usr/bin/env python3
"""Index public declarations, experiment adapters and launch sites without importing them."""
import argparse
import ast
from collections import Counter
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[2]
# Roles are deliberately disjoint. Many experiment entry points share a driver.
SOURCES = {
    "schedule": ("all", "tests/experiments/plan.py tests/campaigns/rebuttal/schedule.py "
                 "tests/experiments/register/E*.json"),
    "checker": ("E1 E2 E6", "tests/campaigns/rebuttal/checker*.py tests/campaigns/rebuttal/quality_check.py "
                "tools/linux-ext/terminal_grade.py tests/q1/grade*.py tests/q1/quality_check*.py"),
    "baseline": ("E0 E3 E5", "tests/baselines/* tests/q1_motivation.py tests/campaigns/rebuttal/linux_guest.py"),
    "replay": ("E3 E6", "tests/q1/trace* tests/campaigns/t0365/overlap/functional.py"),
    "guest-adapter": ("E1 E2 E6", "tests/q1/bundle_*.py tests/q1/recorded_*.py tests/q1/reference_*.py "
                      "tests/q1/stage_terminal.py tests/q1/quality_trial.py tests/q1/record_trial.py "
                      "tests/q1/guest.mjs tests/guest-probes/workloads/terminal/* "
                      "tests/guest-probes/workloads/terminal/quality/*.py"),
    "mechanism": ("E4 E5 E6", "tests/benchmarks/*.py tests/d68/*.py tests/guest-probes/workloads/session/*"),
    "host": ("all", "tests/campaigns/rebuttal/*.py tests/joint/*.py tests/experiments/*.py tests/q1/*.py "
             "tools/linux-ext/terminal*.py tools/run-qemu.sh tools/qemu*.py"),
}
COMMANDS = set("""
sh bash busybox python3 python pip node codex claude strace bwrap dsh tar zstd gzip curl jq ssh
qemu-system-x86_64 taskset flock pytest uv timeout mount umount dd env git cargo rustc gcc make
find chmod chown cp mv ln ls pwd cd set export exec source declare compgen shopt unset test mkdir
rm touch stat printf echo cat grep sed awk cut sort head tail wc tr sleep diff date wait kill ps
vim nvim file tree rg sqlite3 coqc gfortran write_stdin view_image exec_command shell_command Bash
""".split())
LAUNCH = re.compile(r"(?:^|\.)(?:Popen|run|check_call|check_output|call|execvpe?|execve?|"
                    r"spawn\w*|system|popen|create_subprocess_\w+|shell|shell_run|exec_command)$")
WORD = re.compile(r"(?<![\w.-])[\w.-]+(?![\w.-])")
SPEC = re.compile(r'CallSpec\s*\{\s*name:\s*"([^"]+)"(.*?)\n\s*\}', re.S)


def declarations(files):
    for path in files:
        if not (path.endswith(".rs") and path.startswith(("components/", "runtime/", "agents/", "iface/"))):
            continue
        text = (ROOT / path).read_text()
        for spec in SPEC.finditer(text):
            args = re.findall(r'\(\s*"([\w.-]+)"\s*,', spec[2])
            yield dict(path=path, line=text.count("\n", 0, spec.start()) + 1, tool=spec[1], parameters=args)
        if path.endswith(("/pty.rs", "/mem_device.rs")):
            for num, line in enumerate(text.splitlines(), 1):
                for name in re.findall(r'"(linux\.(?:ptmx|u?random|null))"', line):
                    yield dict(path=path, line=num, tool=name, parameters=[])


def launch_sites(source):
    for node in ast.walk(ast.parse(source)):
        if not isinstance(node, ast.Call):
            continue
        method = ast.unparse(node.func)
        if not LAUNCH.search(method):
            continue
        args = node.args[0] if node.args else None
        parts = args.elts if isinstance(args, (ast.Tuple, ast.List)) else [args]
        family = []
        for part in parts:
            if isinstance(part, ast.Constant) and isinstance(part.value, str):
                value = part.value
                tool = Path(value).name
                if tool in COMMANDS or re.fullmatch(r"[\w.-]+\.(py|sh|mjs)", tool):
                    family.append(tool)
                elif re.fullmatch(r"--?[\w-]+", value):
                    family.append(value)
                else:
                    family.append("<literal>")
            else:
                family.append("<dynamic>")
        yield dict(line=node.lineno, method=method.rsplit(".", 1)[-1], family=family,
                   unresolved=not family or family[0].startswith("<"))


def scan():
    files = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT).decode().split("\0")
    specs = list(declarations(files))
    packages = {}
    for name in files:
        if not re.fullmatch(r"tools/native/[^/]+/src/.*\.rs", name):
            continue
        source = (ROOT / name).read_text()
        owners = re.findall(r"\bfn owns\([^)]*\)\s*->\s*bool\s*\{(.*?)\n\}", source, re.S)
        entries = [n for n, line in enumerate(source.splitlines(), 1) if "pub fn invoke(" in line]
        if entries or owners:
            packages[name] = dict(invoke=entries,
                                  candidates=sorted(set(re.findall(r'"([^"\n]+)"', "\n".join(owners)))))
    known = COMMANDS | {s["tool"] for s in specs} | {t for p in packages.values() for t in p["candidates"]}
    index = {}
    for role, (experiments, paths) in SOURCES.items():
        for pattern in paths.split():
            for path in sorted(ROOT.glob(pattern)):
                name = path.relative_to(ROOT).as_posix()
                if name in index or name not in files or path.is_symlink() or path.name.startswith("test_"):
                    continue
                if path.suffix not in {".py", ".rs", ".mjs", ".sh", ".json", ".c", ".stream"}:
                    continue
                source = path.read_text()
                hits = {}
                for num, line in enumerate(source.splitlines(), 1):
                    for token in sorted(set(WORD.findall(line)) & known):
                        hits.setdefault(token, []).append(num)
                index[name] = dict(role=role, experiments=experiments, mentions=hits,
                                   launches=list(launch_sites(source)) if path.suffix == ".py" else [])
    return dict(declarations=specs, sources=index, packages=packages)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary", action="store_true")
    args = parser.parse_args()
    result = scan()
    if args.summary:
        sites = [s for f in result["sources"].values() for s in f["launches"]]
        result = dict(tools=sorted({s["tool"] for s in result["declarations"]}),
                      packages=result["packages"],
                      sources=Counter(f["role"] for f in result["sources"].values()),
                      launch_candidates=len(sites), unresolved_heads=sum(s["unresolved"] for s in sites))
    print(json.dumps(result, indent=2, sort_keys=True))
