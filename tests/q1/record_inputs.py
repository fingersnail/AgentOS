"""Materialize the original task prompt and participant-visible files for a D70 trial."""
import hashlib
import json

import yaml

from .reference_snapshot import read_tree, write_contents
from .reference_state import ADDITIONAL, prepared_task
from .task_protocol import declaration
from .terminalbench import COMMIT, QUALITY_SUITE, UpstreamTask, fetch, read_index, verified


def prepare(entry, cache, destination, volume, volume_tree, *, fetch_reference=False):
    name = entry["task"]
    inputs = destination / "inputs"
    inputs.mkdir(parents=True)
    if name in ADDITIONAL:
        with prepared_task(cache, name, fetch_reference, volume, volume_tree=volume_tree) as (work, _, pinned, _):
            files, snapshot, layout = read_tree(work, private=True, roots=declaration(name)["roots"])
            metadata = yaml.safe_load(pinned["task.yaml"])
        write_contents(inputs, files, layout)
    else:
        source = cache / "original-tasks" / name
        paths = ["task.yaml", "tests/test_outputs.py", *QUALITY_SUITE[name][2]]
        if fetch_reference and (not (cache / "index.json").is_file() or any(not (source / p).is_file() for p in paths)):
            fetch(cache)
        blobs = read_index(cache)["blobs"]
        for path in paths:
            if not verified((source / path).read_bytes(), blobs[f"original-tasks/{name}/{path}"]):
                raise ValueError(f"incorrect original input: {name}/{path}")
        metadata = yaml.safe_load((source / "task.yaml").read_bytes())
        data = {"/app/" + path: value.encode() for path, value in UpstreamTask(name, cache).files.items()}
        (inputs / "app").mkdir()
        (inputs / "data").mkdir()
        write_contents(inputs, data, None)
        for path in inputs.rglob("*"):
            path.chmod(0o755 if path.is_dir() else 0o644)
        files, snapshot, layout = read_tree(inputs)
    prompt = metadata["instruction"]
    (destination / "instruction.txt").write_bytes(prompt.encode())
    (destination / "layout.json").write_text(json.dumps(layout, sort_keys=True))
    protocol = declaration(name)
    result = dict(task=name, roots=protocol["roots"], workdir=protocol["workdir"], checker_timeout_s=float(metadata.get("max_test_timeout_sec", 75)), commit=COMMIT, snapshot_sha256=snapshot, files=len(files),
                  bytes=sum(map(len, files.values())), instruction_sha256=hashlib.sha256(prompt.encode()).hexdigest(),
                  tool_volume_sha256=entry["tool_volume_sha256"])
    (destination / "initial.json").write_text(json.dumps(result, indent=2) + "\n")
    return result
