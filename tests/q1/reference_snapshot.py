"""Preserve ordinary files, directories and their permission bits for guest grading."""
import hashlib
import json
from contextlib import ExitStack
import stat


def snapshot_digest(files, layout):
    manifest = {"layout": layout, "sha256": {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}}
    return hashlib.sha256(json.dumps(manifest, sort_keys=True).encode()).hexdigest()


def read_tree(root, *, private=False, roots=("/app", "/data")):
    """Capture ordinary content and modes. A private owned fixture may include unreadable inputs."""
    files = {}
    layout = {"directories": {}, "files": {}}
    def visit(path, restore):
        name = "/" + path.relative_to(root).as_posix()
        status = path.lstat().st_mode
        mode = stat.S_IMODE(status)
        if stat.S_ISDIR(status) or stat.S_ISREG(status):
            access = 0o500 if stat.S_ISDIR(status) else 0o400
            if private and mode & access != access:
                path.chmod(mode | access)
                restore.callback(path.chmod, mode)
            if stat.S_ISDIR(status):
                layout["directories"][name] = mode
                for child in sorted(path.iterdir()):
                    visit(child, restore)
                return
            if mode & (stat.S_ISUID | stat.S_ISGID):
                raise ValueError(f"unsupported special permission bits: {name}")
            layout["files"][name] = mode
            files[name] = path.read_bytes()
            return
        raise ValueError(f"expected an ordinary file or directory: {name}")

    with ExitStack() as restore:
        for branch in roots:
            top = root / branch.removeprefix("/")
            if not top.exists() and not top.is_symlink():
                continue
            if top.is_symlink() or not top.is_dir():
                raise ValueError(f"expected a snapshot directory: {branch}")
            visit(top, restore)
    return files, snapshot_digest(files, layout), layout


RESTORE = """
import json, os
from pathlib import Path
stage = Path('/tests/.d70-snapshot')
layout = json.loads((stage / 'layout.json').read_bytes())
dirs = sorted(layout['directories'], key=lambda p: len(Path(p).parts))
for name in dirs:
    os.makedirs(name, exist_ok=True)
for name, mode in layout['files'].items():
    if os.stat(name).st_mode & 0o7777 != mode:
        os.chmod(name, mode)
for name in reversed(dirs):
    mode = layout['directories'][name]
    if os.stat(name).st_mode & 0o7777 != mode:
        os.chmod(name, mode)
"""


def write_contents(job, files, layout):
    """Store readable transport bytes. The original modes are kept separately until guest setup."""
    for name in (layout or {}).get("directories", {}):
        (job / name.removeprefix("/")).mkdir(parents=True, exist_ok=True)
    for name, data in files.items():
        path = job / name.removeprefix("/")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def stage_tree(job, files, layout):
    write_contents(job, files, layout)
    if layout:
        stage = job / "tests/.d70-snapshot"
        stage.mkdir(parents=True, exist_ok=True)
        (stage / "layout.json").write_text(json.dumps(layout, sort_keys=True))
        (stage / "restore.py").write_text(RESTORE)
