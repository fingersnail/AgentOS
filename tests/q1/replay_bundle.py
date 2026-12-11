"""Build or verify a content-addressed offline task input for both D70 adapters."""

import argparse
import json
import math
import re
from pathlib import Path, PurePosixPath
from tempfile import TemporaryDirectory

from .eligibility import COHORT, METADATA_ONLY, task_cohort, paired_references
from .file_plan import canonical, digest
from .record_inputs import prepare
from .recorded_plan import assemble as recording, script_digest
from .reference_guests import checked_files
from .reference_plan import INDEX, assemble as reference
from .reference_volume import digest as volume_digest, linux_tree
from .terminalbench import CACHE, COMMIT
from .task_protocol import EXTENDED, declaration

NUMERIC_TASKS = {"movie-helper", "stable-parallel-kmeans", "vertex-solver"}

def require_offline_steps(script):
    for row in script["rounds"]:
        if any(op.get("hosted") for op in row.get("operations", ())):
            raise ValueError(f"round {row['ordinal']} used a hosted tool outside the two guests")


def require_recorded_exit(plan):
    if plan.get("timed_out") or plan.get("cli_exit") not in (None, 0):
        raise ValueError(f"{plan['task']}: recording did not finish "
                         f"(timed_out={plan.get('timed_out')}, cli_exit={plan.get('cli_exit')})")


def upstream_budget(task, data):
    import yaml
    from .reference_state import INDEX as metadata_index
    from .terminalbench import verified

    if task in ("play-zork", "play-zork-easy"):
        inventory = metadata_index.parents[1] / "fixtures/t0337/inputs.json"
        blob = json.loads(inventory.read_bytes())["tasks"][task]["input_blobs"]["task.yaml"]
    else:
        blob = json.loads(metadata_index.read_bytes())[task]["task.yaml"]
    if not verified(data, blob):
        raise ValueError(f"{task}: upstream budget metadata differs from the pinned Git blob")
    total = yaml.safe_load(data)["max_agent_timeout_sec"]
    if type(total) not in (int, float) or not math.isfinite(total) or total != int(total) or total <= 50:
        raise ValueError(f"{task}: invalid upstream agent timeout")
    return dict(task_yaml_sha256=digest(data), total_s=int(total), foreground_wait_s=int(total)-50)


def compute_io(native, task, sha):
    """Resolve a registered invocation's private file inputs and ordered output channels."""
    from .reference_shell import variable_file
    io = native["io"]
    if (not isinstance(io, dict) or set(io) != {"v", "inputs", "outputs"}
            or type(io["v"]) is not int or io["v"] != 1 or not isinstance(io["inputs"], list)
            or not isinstance(io["outputs"], list) or not io["outputs"] or "output" in native):
        raise ValueError("invalid compute I/O descriptor")
    roots = {*declaration(task)["roots"], "/tmp"}

    def file_path(path):
        if (not isinstance(path, str) or len(path.encode("utf-8")) > 1025 or "\\" in path
                or any(ord(c) < 32 or 127 <= ord(c) < 160 for c in path)):
            raise ValueError("invalid compute file path")
        parts = PurePosixPath(path)
        if (parts.root != "/" or len(parts.parts) < 3 or "/" + parts.parts[1] not in roots
                or ".." in parts.parts or str(parts) != path):
            raise ValueError(f"invalid compute file path {path!r}")
        return path

    names = {"work_result", native["name"]}
    for pair in io["inputs"]:
        if not isinstance(pair, list) or len(pair) != 2:
            raise ValueError("compute input needs a name and a file path")
        name, path = pair
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_.]*", name) or name in names:
            raise ValueError("invalid or duplicate compute input name")
        names.add(name)
        file_path(path)
    outputs = []
    for out in io["outputs"]:
        if isinstance(out, dict) and set(out) == {"shell"}:
            out = variable_file(sha, out["shell"])
        elif out != "stdout":
            out = file_path(out)
        if out in outputs:
            raise ValueError("duplicate compute output channel")
        outputs.append(out)
    files = {PurePosixPath(path) for path in outputs if path != "stdout"}
    if any(parent in files for file in files for parent in file.parents):
        raise ValueError("compute file output is also a parent of another output")
    return dict(v=1, inputs=io["inputs"], outputs=outputs)


def validate(root, expected):
    if root.is_symlink():
        raise ValueError("task bundle root must be an ordinary directory")
    raw = (root / "bundle.json").read_bytes()
    if digest(raw) != expected:
        raise ValueError("task bundle manifest SHA-256 differs")
    pack = json.loads(raw)
    if pack["commit"] != COMMIT or pack["schema"] != 1:
        raise ValueError("unexpected task bundle format or revision")
    if (root / "blobs").is_symlink() or (root / "bundle.json").is_symlink():
        raise ValueError("task bundle must contain ordinary files")
    protocol = declaration(pack["task"])
    if ("task_protocol" in pack or pack["task"] in EXTENDED) and pack.get("task_protocol") != protocol:
        raise ValueError("task bundle differs from its pinned directory and checker declaration")
    participant_roots = {p[1:] for p in protocol["roots"]}
    if pack["task"] in EXTENDED and protocol["checker"]["path"] not in pack["oracle"]:
        raise ValueError("missing original grading entry")
    for kind, roots in (("initial", participant_roots), ("oracle", {"tests"})):
        for name in pack[kind]:
            path = Path(name)
            if (
                not path.is_absolute()
                or len(path.parts) < 3
                or path.parts[1] not in roots
                or ".." in path.parts
                or str(path) != name
            ):
                raise ValueError(f"invalid {kind} path: {name}")
    timeout = pack.get("checker_timeout_s", 75)
    if type(timeout) not in (int, float) or not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("invalid original checker timeout")
    volume_sha = pack.get("tool_volume_sha256")
    if volume_sha is not None and not re.fullmatch(r"[0-9a-f]{64}", volume_sha):
        raise ValueError("invalid tool volume digest")
    layout = pack["layout"]
    for group in ("directories", "files"):
        for name, mode in layout[group].items():
            path = Path(name)
            if (not path.is_absolute() or len(path.parts) < 2 or path.parts[1] not in participant_roots
                    or ".." in path.parts or str(path) != name or type(mode) is not int or not 0 <= mode <= 0o777):
                raise ValueError(f"invalid participant layout: {name}")
    if set(pack["initial"]) != set(layout["files"]):
        raise ValueError("declared starting paths and layout differ")
    for checksum in pack["blobs"]:
        if len(checksum) != 64 or any(c not in "0123456789abcdef" for c in checksum):
            raise ValueError("invalid blob name")
        path = root / "blobs" / checksum
        if path.is_symlink() or digest(path.read_bytes()) != checksum:
            raise ValueError(f"modified task bundle blob {checksum}")
    required = {
        pack["instruction"],
        pack["script"],
        *pack["initial"].values(),
        *pack["oracle"].values(),
        *(r["sha256"] for r in pack.get("install_mirror",{}).get("files",{}).values()),
    }
    if "replay_budget" in pack:
        budget = pack["replay_budget"]
        checksum = budget["task_yaml_sha256"]
        if checksum not in pack["blobs"] or budget != upstream_budget(pack["task"], (root / "blobs" / checksum).read_bytes()):
            raise ValueError("fixed replay budget differs from the upstream task")
        required.add(checksum)
    if "numeric_threads" in pack:
        threads = pack["numeric_threads"]
        if type(threads) is not int or threads != 1 or "replay_budget" not in pack or pack["task"] not in NUMERIC_TASKS:
            raise ValueError("unexpected numeric-library thread setting")
    source_file = pack.get("reference_argv0_sha256")
    if source_file is not None:
        required.add(source_file)
    if required != set(pack["blobs"]):
        raise ValueError("task bundle blob inventory differs")
    script = json.loads((root / "blobs" / pack["script"]).read_bytes())
    if source_file is not None:
        from .terminalbench import verified

        if (pack["provider_source"] != "reference_solution" or source_file != script.get("source_sha256")
                or not verified((root / "blobs" / source_file).read_bytes(),
                                json.loads(INDEX.read_bytes())["solutions"][pack["task"]][1])):
            raise ValueError("reference shell filename does not identify the upstream script")
    require_offline_steps(script)
    if "recorded_ns" in pack:
        from .recorded_timing import check_pair
        if pack["provider_source"] != "recorded" or len(pack["recorded_ns"]) != len(script["rounds"]):
            raise ValueError("recorded timing requires one measured pair per recorded round")
        for pair in pack["recorded_ns"]:
            check_pair(pair)
    if (script["task"], script["commit"], script_digest(script["rounds"])) != (
        pack["task"],
        COMMIT,
        script["script_sha256"],
    ):
        raise ValueError("task bundle logical script differs")
    if "install_mirror" in pack:
        from .offline_install import validate as validate_mirror
        validate_mirror(pack["install_mirror"], script, path_for=lambda name, row: root / "blobs" / row["sha256"])
    for ordinal, native in pack.get("native_steps", {}).items():
        if not ordinal.isdecimal() or str(int(ordinal)) != ordinal or int(ordinal) >= len(script["rounds"])-1:
            raise ValueError("native adapter references an unknown round")
        row = script["rounds"][int(ordinal)]
        ops = [op for op in row["operations"] if op["tool"] not in ("declare_delivery", "message")]
        if (native["logical_sha256"] != row["logical_sha256"] or len(ops) != 1
                or ops[0]["tool"] != "exec_command"):
            raise ValueError("native adapter must match one registered logical command")
        if native["kind"] == "shell":
            if not native.get("reason"):
                raise ValueError("a shell-only operation needs a classification reason")
        elif native["kind"] == "compute":
            fields = ("name", "program", "linux_python") if "io" in native else ("name", "program", "linux_python", "output")
            if (not all(isinstance(native.get(k), str) and native[k] for k in fields)
                    or type(native.get("capacity")) is not int or native["capacity"] <= 0):
                raise ValueError("incomplete native computation sources")
            if "io" in native:
                compute_io(native, pack["task"], script["script_sha256"])
        else:
            raise ValueError("unknown native step kind")
    return pack


def build(args):
    if getattr(args, "paired_budget", False) and args.recording:
        raise ValueError("the upstream budget is registered for reference replay inputs")
    if args.recording:
        entries = task_cohort(args.task)["tasks"]
    else:
        receipt_file = getattr(args, "reference_receipts", None) or COHORT.parent / "references.json"
        rows = json.loads(receipt_file.read_bytes())
        admitted = paired_references(rows) - METADATA_ONLY
        entries = [row for row in rows if row["side"] == "linux" and row["task"] in admitted]
    entry = next((row for row in entries if row["task"] == args.task), None)
    if entry is None:
        raise ValueError("task lacks paired reference receipts or recording approval")
    entry = dict(entry, tool_volume_sha256=entry.get("tool_volume_sha256"))
    if (volume_digest(args.tool_volume) if args.tool_volume else None) != entry[
        "tool_volume_sha256"
    ]:
        raise ValueError("task requires its approved offline volume")
    if args.recording:
        plan = recording(args.recording, args.task)
        require_recorded_exit(plan)
        require_offline_steps(plan)
        if plan.get("provider_source") in (None, "reference_solution") or any(
            r["status"] != "complete" for r in plan["rounds"]
        ):
            raise ValueError("incomplete or unattributed recording")
        source = "recorded"
    else:
        name, blob = json.loads(INDEX.read_bytes())["solutions"][args.task]
        plan = reference(args.task, name, (args.source / name).read_bytes(), blob)
        source = "reference_solution"
    args.out.parent.mkdir(parents=True, exist_ok=True)
    if args.out.exists():
        raise FileExistsError(args.out)
    with TemporaryDirectory(dir=args.out.parent) as tmp:
        work = Path(tmp)
        stage = work / "pack"
        blobs = stage / "blobs"
        blobs.mkdir(parents=True)

        def store(data):
            checksum = digest(data)
            path = blobs / checksum
            if not path.exists():
                path.write_bytes(data)
                path.chmod(0o444)
            return checksum

        volume = work / "volume" if args.tool_volume else None
        if volume:
            linux_tree(args.tool_volume, volume)
        initial = work / "initial"
        meta = prepare(
            entry,
            args.cache,
            initial,
            args.tool_volume,
            volume,
            fetch_reference=args.fetch_reference,
        )
        files, snapshot, layout = checked_files(
            args.cache,
            args.task,
            args.fetch_reference,
            initial / "inputs",
            args.tool_volume,
            layout_path=initial / "layout.json",
        )
        if (
            snapshot != meta["snapshot_sha256"]
            or digest(files[declaration(args.task)["checker"]["path"]]) != entry["oracle_sha256"]
        ):
            raise ValueError("task starting snapshot or original checker differs")
        pack = dict(
            schema=1,
            task=args.task,
            commit=COMMIT,
            checker_timeout_s=meta["checker_timeout_s"],
            provider_source=source,
            script=store(canonical(plan)),
            instruction=store((initial / "instruction.txt").read_bytes()),
            initial={k: store(files[k]) for k in sorted(layout["files"])},
            layout=layout,
            oracle={
                k: store(v) for k, v in sorted(files.items()) if k.startswith("/tests/")
            },
            snapshot_sha256=snapshot,
            tool_volume_sha256=entry["tool_volume_sha256"],
        )
        if getattr(args, "paired_budget", False):
            data = (args.source / "original-tasks" / args.task / "task.yaml").read_bytes()
            pack["replay_budget"] = upstream_budget(args.task, data)
            store(data)
            if args.task == "audio-synth-stft-peaks":
                # The reference deliberately installs a copy of its own file in /app.
                pack["reference_argv0_sha256"] = store((args.source / plan["source_path"]).read_bytes())
        if getattr(args, "single_thread_math", False):
            pack["numeric_threads"] = 1
        if args.recording:
            from .recorded_timing import from_tape
            times = from_tape(args.recording, plan)
            if times is not None:
                pack["recorded_ns"] = times
        if args.task in EXTENDED:
            pack["task_protocol"] = declaration(args.task)
        if source == "reference_solution" and volume and (volume / "opt/d70/replay/python/pip/__init__.py").is_file():
            pack["offline_cli"] = True
        if getattr(args, "install_mirror", None):
            from .offline_install import load
            pack["install_mirror"] = load(args.install_mirror, plan, store)
        if getattr(args, "native_steps", None):
            native = json.loads(args.native_steps.read_bytes())
            if native["script_sha256"] != plan["script_sha256"]:
                raise ValueError("native encodings belong to another logical script")
            pack["native_steps"] = native["steps"]
        pack["blobs"] = sorted(p.name for p in blobs.iterdir())
        path = stage / "bundle.json"
        path.write_bytes(canonical(pack))
        path.chmod(0o444)
        sha = digest(path.read_bytes())
        validate(stage, sha)
        stage.rename(args.out)
        return sha


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    b = sub.add_parser("build")
    b.add_argument("--task", required=True)
    source = b.add_mutually_exclusive_group(required=True)
    source.add_argument("--source", type=Path)
    source.add_argument("--recording", type=Path)
    b.add_argument("--out", required=True, type=Path)
    b.add_argument("--cache", type=Path, default=CACHE)
    b.add_argument("--tool-volume", type=Path)
    b.add_argument("--reference-receipts", type=Path, help="paired original-checker passes for a reference solution")
    b.add_argument("--install-mirror", type=Path, help="Q409 offline installer and package manifest")
    b.add_argument("--paired-budget", action="store_true", help="register the same upstream fixed replay budget on both guests")
    b.add_argument("--single-thread-math", action="store_true", help="use the T0353 single-worker numerical profile")
    b.add_argument("--native-steps", type=Path, help="pinned mode B command classifications and paired native sources")
    b.add_argument("--fetch-reference", action="store_true")
    v = sub.add_parser("verify")
    v.add_argument("directory", type=Path)
    v.add_argument("sha256")
    args = parser.parse_args()
    if args.command == "verify":
        print(validate(args.directory, args.sha256)["task"])
    else:
        print(build(args))


if __name__ == "__main__":
    main()
