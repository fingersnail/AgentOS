"""Capture and restore the mode-bearing workspace delivered to an original checker."""
import base64
import json
from pathlib import PurePosixPath
import stat


FORMAT = "workspace-v2"


def capture(roots, declared):
    """Read the completed Linux work tree, including directory-only changes."""
    entries = {}

    def visit(node, name, selected):
        status = node.lstat()
        bits = stat.S_IMODE(status.st_mode)
        if stat.S_ISDIR(status.st_mode):
            entries[name] = dict(path=name, kind="directory", mode=bits, length=0)
            for child in node.iterdir():
                child_name = name + "/" + child.name
                visit(child, child_name, selected or child_name in declared)
        elif selected:
            if not stat.S_ISREG(status.st_mode):
                raise ValueError(f"unsupported output type at {name}")
            content = node.read_bytes()
            entries[name] = dict(path=name, kind="file", mode=bits, length=len(content),
                                 base64=base64.b64encode(content).decode())

    for name, root in roots.items():
        if root.is_dir():
            visit(root, name, name in declared)
    missing = sorted(set(declared) - entries.keys())
    if missing:
        raise ValueError("missing declared workspace output: " + ", ".join(missing))
    return json.dumps(dict(format=FORMAT, entries=[entries[p] for p in sorted(entries)]),
                      ensure_ascii=False, separators=(",", ":")).encode()


def restore(root, archive, declared, initial, roots=("/app", "/data")):
    """Use only the submitted directory tree and submitted modes for output entries."""
    entries = archive["entries"]
    if archive["format"] != FORMAT or not isinstance(entries, list):
        raise ValueError("invalid workspace manifest")
    paths = [e["path"] for e in entries]
    if paths != sorted(set(paths)) or set(declared) - set(paths):
        raise ValueError("duplicate, unordered or missing workspace output")
    directories = {}
    files = {}
    for entry in entries:
        name = entry["path"]
        path = PurePosixPath(name)
        if (not path.is_absolute() or len(path.parts) < 2 or "/" + path.parts[1] not in roots
                or str(path) != name or ".." in path.parts or "\0" in name):
            raise ValueError(f"invalid workspace output path {name!r}")
        if type(entry["length"]) is not int or entry["length"] < 0:
            raise ValueError(f"invalid delivered length for {name}")
        mode = entry["mode"]
        if type(mode) is not int or not 0 <= mode <= 0o777:
            raise ValueError(f"invalid delivered permissions for {name}")
        if path.parent != PurePosixPath("/") and str(path.parent) not in directories:
            raise ValueError(f"missing delivered directory for {name}")
        if entry["kind"] == "directory" and entry["length"] == 0 and "base64" not in entry:
            directories[name] = mode
        elif entry["kind"] == "file" and any(str(p) in declared for p in (path, *path.parents)):
            data = base64.b64decode(entry["base64"], validate=True)
            if len(data) != entry["length"]:
                raise ValueError(f"invalid delivered length for {name}")
            files[name] = (data, mode)
        else:
            raise ValueError(f"unexpected workspace entry at {name}")

    for name in directories:
        (root / name[1:]).mkdir(exist_ok=True)
    # The checker also sees unchanged original inputs outside the declared outputs.
    # A submitted entry at the same path supplies its own contents and mode.
    for name, (data, mode) in initial.items():
        if (name not in files and name not in directories
                and not any(str(p) in declared for p in PurePosixPath(name).parents)
                and str(PurePosixPath(name).parent) in directories):
            files[name] = (data, mode)
    for name, (data, mode) in files.items():
        path = root / name[1:]
        path.write_bytes(data)
        path.chmod(mode)
    for name, mode in reversed(directories.items()):
        (root / name[1:]).chmod(mode)
