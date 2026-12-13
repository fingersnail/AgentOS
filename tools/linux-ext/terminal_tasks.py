"""Prepare public Terminal-Bench inputs on the host and run fixed tool steps in the guest."""

import base64
import json
from pathlib import Path
import random
import re
import subprocess

NAMES = ("log-summary", "regex-log", "cancel-async-tasks", "processing-pipeline")
MANIFEST = "terminal-tasks.json"
MIX = "terminal-mix"


def volume_mounts(digest, root=Path("/m7/volumes")):
    if digest is None:
        return ["--ro-bind", str(root), "/opt/tbvolumes"] if root.is_dir() else []
    if not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise ValueError("invalid task tool volume digest")
    selected = root / digest
    mounts = ["--ro-bind", str(root), "/opt/tbvolumes",
              "--ro-bind", str(selected), "/m7/volume"]
    tools = selected / "opt/d70"
    if tools.is_dir():
        mounts.extend(["--ro-bind", str(tools), "/opt/d70"])
    return mounts


def batches(names, width, mixed, seed):
    """Mirror tests/bench_q1.py task_trial; at width one also cover each individual title."""
    if mixed and width > 1:
        order = list(names)
        random.Random(seed).shuffle(order)
        return [(MIX, [order[i % len(order)] for i in range(width)])]
    return [(name, [name] * width) for name in names]


def prepare(job, repo, cache, file_interface_v2=False):
    from q1.terminalbench import COMMIT, catalog

    upstream = catalog(cache)
    if file_interface_v2:
        from q1.file_plan import file_plans
        plans = file_plans([upstream[name] for name in NAMES])
        tasks = {name: dict(instruction=task.instruction, files=task.files, output=task.output,
                            family=task.family, template=None, file_plan=plans[name])
                 for name, task in upstream.items() if name in plans}
        (job / MANIFEST).write_text(json.dumps(dict(commit=COMMIT, tasks=tasks)))
        return
    # Reuse the task authors' fixed provider for the program and regex templates.
    # Task inputs, provider code and the original checker have independent sources.
    templates = json.loads(subprocess.check_output(
        ["node", "--input-type=module", "-e",
         "import * as r from './regex-log.mjs'; import * as a from './cancel-async-tasks.mjs';"
         "console.log(JSON.stringify({'regex-log':[r.patternText(),r.selfCheck],"
         "'cancel-async-tasks':[a.sourceText(),a.selfCheck]}));"],
        cwd=repo / "tests/guest-probes/workloads/terminal",
    ))
    tasks = {}
    for name in NAMES:
        task = upstream[name]
        tasks[name] = dict(instruction=task.instruction, files=task.files, output=task.output,
                           family=task.family, template=templates.get(name))
    (job / MANIFEST).write_text(json.dumps(dict(commit=COMMIT, tasks=tasks)))


def guest_tasks(manifest):
    from q1.tasks import Task

    tasks = {}
    for name, spec in json.loads(manifest.read_text())["tasks"].items():
        task = Task(name, spec["family"], spec["instruction"], spec["files"], spec["output"], None)
        task.template = spec.get("template")
        task.tool_volume_sha256 = spec.get("tool_volume_sha256")
        task.bundle_layout = spec.get("layout")
        task.workspace_roots = spec.get("task_protocol", {}).get("roots", ["/app", "/data"])
        task.delivery_paths = spec.get("delivery_paths", [])
        task.file_set = spec.get("file_set", False)
        task.workspace_metadata = spec.get("workspace_metadata", False)
        if task.bundle_layout:
            task.files = {path: base64.b64decode(v, validate=True) for path, v in spec["files"].items()}
        task.file_plan = spec.get("file_plan")
        tasks[name] = task
    return tasks


def steps(task):
    """Both interpreter modes work on the same actual input files and produce the same submission."""
    if task.name == "log-summary":
        return [
            "levels = ('ERROR', 'WARNING', 'INFO')\n"
            "logs = [p.read_text() for p in sorted(Path('logs').glob('*.log'))]\n"
            "counts = {level:sum(text.count(level) for text in logs) for level in levels}\n"
            "Path('counts.json').write_text(json.dumps(counts))",
            "counts = json.loads(Path('counts.json').read_text())\n"
            "Path('summary.csv').write_text('severity,count\\n' + ''.join("
            "f'{name},{n}\\n' for name,n in counts.items()))",
        ]
    if task.name == "processing-pipeline":
        names = tuple(task.files)
        return [
            f"for name in {names!r}:\n"
            "    script = Path(name)\n"
            "    data = script.read_bytes().replace(b'\\r\\n', b'\\n')\n"
            "    if name == 'generate_report.sh':\n"
            "        data = data.replace(b'#!/bin/nonexistent', b'#!/bin/bash', 1)\n"
            "    script.write_bytes(data)\n"
            "    script.chmod(0o755)\n"
            "output = Path('data/output')\noutput.mkdir(parents=True, exist_ok=True)\noutput.chmod(0o755)",
            f"names = {names!r}\n"
            "files = {n:{'text':Path(n).read_bytes().decode(),"
            "'mode':format(Path(n).stat().st_mode & 0o777,'03o')} for n in names}\n"
            "bundle = dict(files=files,output_dir_mode=format(Path('data/output').stat().st_mode & 0o777,'03o'))\n"
            "Path('bundle.json').write_text(json.dumps(bundle,separators=(',',':')))",
        ]
    # The native Write / shell call preceding these steps creates the submission.
    # The self-check from the shared fixed provider runs in this session's workspace.
    check = task.template[1].replace("'/app/", "'./").replace("'/app'", "'.'")
    return [f"assert Path({task.output!r}).is_file()", check]

def workspace_roots(task):
    return tuple(getattr(task, "workspace_roots", ("/app", "/data")))


def workspace_paths(declared, work, data):
    roots = {}
    for name in declared:
        if name not in ("/app", "/data", "/workspace") or name in roots:
            raise ValueError(f"invalid or duplicate participant root {name!r}")
        if name == "/data":
            roots[name] = data
        elif name == "/workspace" and "/app" in declared:
            roots[name] = work.parent / "workspace"
        else:
            roots[name] = work
    return roots


def materialize_bundle(task, work, data):
    roots = workspace_paths(workspace_roots(task), work, data)

    def target(name):
        path = Path(name)
        if not path.is_absolute() or len(path.parts) < 2 or ".." in path.parts or str(path) != name:
            raise ValueError(f"invalid participant path {name!r}")
        return roots["/" + path.parts[1]].joinpath(*path.parts[2:])

    for name in task.bundle_layout["directories"]:
        target(name).mkdir(parents=True, exist_ok=True)
    for name, value in task.files.items():
        path = target(name)
        path.write_bytes(value)
        path.chmod(task.bundle_layout["files"][name])
    for name, mode in sorted(task.bundle_layout["directories"].items(), reverse=True):
        target(name).chmod(mode)
    return roots


def workspace_mounts(roots):
    args = []
    for name, path in roots.items():
        if name != "/app":
            args.extend(["--bind", str(path), name])
    # The shared CLI adapter invokes each shell from /app inside its private /work.
    return [*args, "--symlink", "/work", "/app"]
