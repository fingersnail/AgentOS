"""Verify listing differences against file, enumeration and access observations."""
import re
from stat import filemode, S_IFDIR, S_IFREG

from cases import require
from environment_facts import absolute, effects, fields, uint
from registration import fingerprint
from rejection_plan import checked_sha


LONG = re.compile(r"(?P<mode>[-d][rwxstST-]{9})(?P<links> +[0-9]+) +(?P<owner>[^\s/]+) +(?P<group>[^\s/]+)"
                  r"(?P<size> +[0-9]+) +(?P<time>[A-Z][a-z]{2} [ 0-3][0-9] (?:[0-2][0-9]:[0-5][0-9]| [0-9]{4}))"
                  r" (?P<name>.+)\n")
LABELS = ("owner", "group", "time")


def _rights(info, probe):
    mode = info["mode"]
    fields(probe, "uid gid groups umask acl capabilities access file_gid dir_gid file_mode dir_mode")
    uid, gid = uint(probe["uid"]), uint(probe["gid"])
    owner, group = uint(info["uid"]), uint(info["gid"])
    groups = {uint(v) for v in probe["groups"]}
    mask = uint(probe["umask"])
    require(uid and mask <= 0o777 and probe["acl"] is False and probe["capabilities"] == [],
            "privileged or unresolved parent identity")
    shift = 6 if uid == owner else 3 if group in groups | {gid} else 0
    access = (mode >> shift) & 7
    inherited = group if mode & 0o2000 else gid
    require(uint(probe["access"]) == access and access & 1
            and uint(probe["file_gid"]) == uint(probe["dir_gid"]) == inherited
            and uint(probe["file_mode"]) == 0o666 & ~mask
            and uint(probe["dir_mode"]) == (0o777 & ~mask) | (mode & 0o2000),
            "effective rights or inheritance probe disagrees")
    return uid, gid, groups, owner, group, access, inherited, mask


def _parent(before, after, rule, actual):
    old, new = before["mode"], after["mode"]
    require("parent" in rule and set(rule["parent"]) == {"before", "after"}
            and uint(rule["parent"]["before"]) == old and uint(rule["parent"]["after"]) == new
            and not (new & ~old) and not ((old ^ new) & ~0o2020) and not (old & 0o5000),
            "unbound or broader parent permissions")
    require(_rights(before, rule["identity"]) == _rights(after, actual),
            "identity, effective access or inheritance changed")
    # No creation in that parent is permitted by the dependency check. The
    # setgid bit of a hypothetical child directory is explicitly not equivalent.


def _inventory(snapshot, directory, files, dirs, absent):
    """Reconcile the mounted tree, raw readdir stream and measured stat blocks."""
    fields(snapshot, "mounts enumeration entries block_unit total_unit source_sha256")
    checked_sha(snapshot["source_sha256"])
    entries = snapshot["entries"]
    unit, total = uint(snapshot["block_unit"]), uint(snapshot["total_unit"])
    require(unit and total, "unknown block accounting")
    mounts = {**dirs, **files}
    for path in absent:
        mounts[str(path)] = entries[str(path)]["mode"]
    require(fingerprint(snapshot["mounts"]) == fingerprint(mounts), "mounted inputs or modes differ")
    paths = {p for p in mounts if absolute(p).parent == directory}
    paths.update((str(directory), str(directory.parent)))
    require(isinstance(snapshot["enumeration"], list) and entries.keys() == paths
            and sorted(snapshot["enumeration"]) == sorted(paths), "missing or repeated directory entry")
    blocks = 0
    for path, info in entries.items():
        fields(info, "mode links size blocks owner group time uid gid")
        uint(info["uid"])
        uint(info["gid"])
        blocks += uint(info["blocks"])
        require(uint(info["mode"]) <= 0o7777 and uint(info["links"]) and uint(info["size"]) >= 0,
                "invalid stat")
        if path in files:
            require(info["mode"] == files[path]["mode"] and info["size"] == files[path]["size"],
                    "real input metadata changed")
        elif path in dirs:
            require(info["mode"] == dirs[path], "task directory permissions changed")
    return (blocks*unit + total-1)//total


def check_mounts(policy, key, rule, measured):
    require("reference" in rule and "accounting" in rule and "effects" in rule,
            "no independent prebound directory evidence")
    directory = absolute(rule["directory"])
    missing = {absolute(x) for x in rule.get("absent", [])}
    require(directory != directory.parent and len(missing) == len(rule.get("absent", [])),
            "invalid directory scope")
    files, dirs = policy["listings"][key]["inventory"], policy["directories"]
    require(str(directory) in dirs, "listing outside the sealed task")
    for path in missing:
        require(path.parent == directory and not any(absolute(p).is_relative_to(path) for p in (*files, *dirs)),
                "exclusion touches a task input")
    if missing:
        require(rule["mounts"] == {**policy["initial"], **dict.fromkeys(map(str, missing), "auxiliary")},
                "directory exclusions lack a sealed inventory")
    before, after = rule["reference"], measured["snapshot"]
    totals = (_inventory(before, directory, files, dirs, missing), _inventory(after, directory, files, dirs, set()))
    fields(rule["accounting"], "source_sha256 block_unit total_unit")
    require(all(after[k] == v for k, v in rule["accounting"].items()), "unknown mount source or units")
    require(after["entries"].keys() == rule["stat"].keys(), "not all paths observed")
    for path, entry in after["entries"].items():
        if path != str(directory.parent):
            require(all(entry[k] == before["entries"][path][k] for k in ("uid", "gid")),
                    "changed task object identity")
    parent = str(directory.parent)
    old, new = before["entries"][parent], after["entries"][parent]
    if any(old[f] != new[f] for f in ("mode", "uid", "gid")) or "parent" in rule:
        require(parent not in dirs, "parent is a task input")
        _parent(old, new, rule, measured["identity"])
    effects(policy, key, rule, measured["effects"], directory=directory, absent=missing)
    return totals


def _number(match, name, number):
    width = len(match[name])
    text = str(number).rjust(width)
    require(text.startswith(" "), "column width changed")
    return text


def listing(old, rule, measured, *, policy, key):
    directory = absolute(rule["directory"])
    scope = policy["listings"][key]
    is_dir = scope["target"] == str(directory)
    names = "activity argv_sha256 stat files"
    if is_dir:
        names += " snapshot effects"
        if "parent" in rule:
            names += " identity"
    fields(measured, names)
    require(measured["argv_sha256"] == scope["argv"] and measured["stat"].keys() == rule["stat"].keys(),
            "misbound or incomplete stat measurements")
    require(fingerprint(measured["files"]) == fingerprint(scope["files"]), "file mode, size or content differs")
    lines = old.splitlines(True)
    result = []
    if is_dir:
        prior, current = check_mounts(policy, key, rule, measured)
        require(lines and lines.pop(0) == f"total {prior}\n", "unaccounted reference total")
        result.append(f"total {current}\n")
    seen = set()
    absent = set(rule.get("absent", []))
    require(not absent.intersection(rule["stat"]), "conflicting stat and mount evidence")
    for index, line in enumerate(lines):
        match = LONG.fullmatch(line)
        if not match:
            result.extend(lines[index:])
            break
        name = match["name"]
        if is_dir:
            require("/" not in name and name, "non-local directory entry")
            path = str(directory.parent if name == ".." else directory/name)
        else:
            require(name == scope["target"], "different file operand")
            path = name
        require(path not in seen, "ambiguous listing entry")
        seen.add(path)
        changes = {}
        if is_dir:
            ref = rule["reference"]["entries"][path]
            mode = ref["mode"] | (S_IFREG if path in scope["files"] else S_IFDIR)
            require(match["mode"] == filemode(mode) and int(match["links"]) == ref["links"]
                    and int(match["size"]) == ref["size"]
                    and all(match[f] == ref[f] for f in LABELS), "historical stat does not match")
            if path in absent:
                continue
            actual = measured["snapshot"]["entries"][path]
            require([actual[f] for f in LABELS] == measured["stat"][path], "stat sources disagree")
            if name in (".", ".."):
                changes = dict(mode=filemode(S_IFDIR | actual["mode"]),
                               links=_number(match, "links", actual["links"]),
                               size=_number(match, "size", actual["size"]))
            else:
                require(all(ref[k] == actual[k] for k in ("links", "mode", "size")), "input changed")
        else:
            file = scope["files"][path]
            require(match["mode"] == filemode(S_IFREG | file["mode"]) and int(match["size"]) == file["size"],
                    "recorded file identity changed")
        require([match[f] for f in LABELS] == rule["stat"][path], "stat reference differs from recording")
        changes.update(zip(LABELS, measured["stat"][path], strict=True))
        for field in sorted(changes, key=match.start, reverse=True):
            line = line[:match.start(field)] + changes[field] + line[match.end(field):]
        changed = LONG.fullmatch(line)
        require(changed and changed["name"] == name and all(changed[f] == v for f, v in changes.items()),
                "metadata changed another column")
        result.append(line)
    require(seen == absent.union(rule["stat"]), "listing lacks a bound entry")
    return "".join(result)
