"""Immutable starting files and guest dependencies for a new terminal recording."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import sys
from tempfile import TemporaryDirectory

from .file_plan import canonical
from .reference_snapshot import snapshot_digest, write_contents
from .reference_volume import digest
from .task_protocol import declaration
from .terminalbench import COMMIT


def read(path):
    return json.loads(path.read_bytes())


def system_index(root):
    entries = {}
    for path in (root, *sorted(root.rglob("*"))):
        info = path.lstat()
        entry = dict(mode=stat.S_IMODE(info.st_mode), mtime_ns=info.st_mtime_ns)
        if path.is_symlink():
            entry["link"] = os.readlink(path)
        elif path.is_file():
            entry["sha256"] = digest(path)
        elif not path.is_dir():
            raise ValueError(f"unexpected recording system file: {path}")
        entries[str(path.relative_to(root))] = entry
    return canonical(entries)


def linux_kernel():
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/linux-ext"))
    from guest import RELEASE

    cache = Path(os.environ.get("AGENT_OS_LINUX_CACHE", Path.home() / ".cache/agent-os-linux-ext"))
    return cache / "boot" / ("vmlinuz-" + RELEASE)


def freeze_runtime(folder):
    kernel = linux_kernel()
    from guest import system_runtime

    folder.mkdir()
    previous = os.umask(0o022)
    try:
        # The normal runtime builder can hard-link binaries from the host.
        with TemporaryDirectory(dir=folder) as tmp:
            source = Path(tmp) / "usr"
            system_runtime(source, timed=True)
            shutil.copytree(source, folder / "usr", symlinks=True)
    finally:
        os.umask(previous)
    index = folder / "usr.json"
    index.write_bytes(system_index(folder / "usr"))
    shutil.copyfile(kernel, folder / "vmlinuz")
    return dict(linux_release=kernel.name, linux_kernel_sha256=digest(folder / "vmlinuz"),
                usr_index_sha256=digest(index))


def write_start(folder, pack, bundle, dependencies):
    blobs = bundle / "blobs"
    files = {name: (blobs / sha).read_bytes() for name, sha in pack["initial"].items()}
    if snapshot_digest(files, pack["layout"]) != pack["snapshot_sha256"]:
        raise ValueError(f"{pack['task']}: starting file contents or modes differ")
    folder.mkdir(parents=True)
    write_contents(folder / "inputs", files, pack["layout"])
    (folder / "layout.json").write_bytes(canonical(pack["layout"]))
    shutil.copyfile(blobs / pack["instruction"], folder / "instruction.txt")
    write_contents(folder / "checker", {p: (blobs / h).read_bytes() for p, h in pack["oracle"].items()}, None)
    kit = dict(schema=1, task=pack["task"], benchmark_commit=COMMIT,
               protocol=declaration(pack["task"]), snapshot_sha256=pack["snapshot_sha256"],
               instruction_sha256=pack["instruction"], files=pack["initial"], oracle=pack["oracle"],
               tool_volume_sha256=pack["tool_volume_sha256"], **dependencies)
    (folder / "start.json").write_bytes(canonical(kit))
    return kit


def restore_start(path, destination, entry):
    from .reference_guests import submitted_files

    kit = read(path)
    protocol = declaration(entry["task"])
    prompt = (path.parent / "instruction.txt").read_bytes()
    files, snapshot, layout = submitted_files(path.parent / "inputs", path.parent / "layout.json", protocol["roots"])
    if (kit["schema"] != 1 or kit["task"] != entry["task"] or kit["benchmark_commit"] != COMMIT
            or kit["protocol"] != protocol or kit["snapshot_sha256"] != snapshot
            or kit["files"] != {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}
            or kit["instruction_sha256"] != hashlib.sha256(prompt).hexdigest()
            or kit["tool_volume_sha256"] != entry["tool_volume_sha256"]
            or kit["oracle"][protocol["checker"]["path"]] != entry["oracle_sha256"]):
        raise ValueError("recording start differs from the registered task, snapshot, checker or dependencies")
    checker, _, _ = submitted_files(path.parent / "checker", roots=("/tests",))
    if {p: hashlib.sha256(data).hexdigest() for p, data in checker.items()} != kit["oracle"]:
        raise ValueError("archived original checker files differ from the recording start")
    initial = dict(task=kit["task"], commit=COMMIT, roots=protocol["roots"], workdir=protocol["workdir"],
                   snapshot_sha256=snapshot, instruction_sha256=kit["instruction_sha256"], files=len(files),
                   bytes=sum(map(len, files.values())), tool_volume_sha256=kit["tool_volume_sha256"])
    write_contents(destination / "inputs", files, layout)
    (destination / "instruction.txt").write_bytes(prompt)
    (destination / "layout.json").write_bytes(canonical(layout))
    (destination / "initial.json").write_bytes(canonical(initial))
    return initial


def reviewed_start(path, task):
    root = path.parents[2]
    raw = (root / "review.json").read_bytes()
    review = json.loads(raw)
    registered = review["starts"][task]
    kit = read(path)
    if (path != root / registered["start"] or digest(path) != registered["start_sha256"]
            or any(kit[k] != review[k] for k in ("preparation_commit", "benchmark_commit", "kernel_commit",
                                                  "stock_elf_sha256", "probe_elf_sha256"))):
        raise ValueError(f"{task}: recording start differs from its reviewed version")
    return hashlib.sha256(raw).hexdigest()


def check_grading_assets(kit, kernel, toolbox):
    if digest(kernel) != kit["probe_elf_sha256"] or digest(linux_kernel()) != kit["linux_kernel_sha256"]:
        raise ValueError("original checkers require the Linux kernel and wAgent probe in the recording start")
    if kit["tool_volume_sha256"] and any(digest(toolbox / name) != sha for name, sha in kit["toolbox"].items()):
        raise ValueError("wAgent boot toolbox differs from the recording start")


def install_runtime(start, kit, destination):
    runtime = start.parents[2] / "runtime"
    kernel = runtime / "vmlinuz"
    if digest(kernel) != kit["linux_kernel_sha256"] or digest(runtime / "usr.json") != kit["usr_index_sha256"]:
        raise ValueError("recording runtime does not match the registered kernel and file manifest")
    shutil.copytree(runtime / "usr", destination, symlinks=True)
    if hashlib.sha256(system_index(destination)).hexdigest() != kit["usr_index_sha256"]:
        raise ValueError("restored recording /usr differs in contents, links, timestamps or permissions")
    return kernel
