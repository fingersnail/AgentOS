"""Compile a closed foreground call tree from a sealed recording, never a candidate."""
from copy import deepcopy
from hashlib import sha256
from io import BytesIO
import json
from pathlib import PurePosixPath
import re
import shlex

from cases import decode, require, unique
from evidence import digest, read
from registration import fingerprint
from q1.recorded_tools import EXIT, OUTPUT
from q1.workspace_archive import FORMAT


def checked_sha(value, length=64):
    require(isinstance(value, str) and re.fullmatch(f"[0-9a-f]{{{length}}}", value), "invalid digest")
    return value


def sealed_bundle(root, bundle_sha256, script_sha256):
    manifest = root/"bundle.json"
    require(not manifest.is_symlink() and digest(manifest) == checked_sha(bundle_sha256), "package changed")
    pack = read(manifest)
    blobs = root/"blobs"
    require(pack["provider_source"] == "recorded" and not pack.get("native_steps") and not blobs.is_symlink(),
            "expected original recording")
    keys = set(pack["blobs"])
    require({pack["script"], *pack["initial"].values()} <= keys, "unregistered attachment")
    for key in keys:
        path = blobs/checked_sha(key)
        require(not path.is_symlink() and digest(path) == key, "altered blob")
    script = read(blobs/pack["script"])
    sequence = [{k: t[k] for k in ("status", "http_status", "logical_sha256")} for t in script["rounds"]]
    require(script["task"] == pack["task"] and script["commit"] == pack["commit"]
            and script["initial"]["snapshot_sha256"] == pack["snapshot_sha256"]
            and fingerprint(sequence) == script["script_sha256"] == checked_sha(script_sha256),
            "wrong historical script or snapshot")
    layout = pack["layout"]
    require(set(pack["initial"]) == set(layout["files"]), "attachment modes missing")
    for kind in ("files", "directories"):
        for name, mode in layout[kind].items():
            p = PurePosixPath(name)
            require(p.root == "/" and ".." not in p.parts and str(p) == name
                    and type(mode) is int and 0 <= mode <= 0o7777, "invalid path or mode")
    return pack, script


def history(script):
    """A later model request may repeat an earlier observation verbatim."""
    results, issued = {}, set()
    for i, turn in enumerate(script["rounds"]):
        require(turn["ordinal"] == i, "reordered recording")
        seen = set()
        for item in turn.get("tool_results", []):
            key = item["call_id"]
            require(key in issued and key not in seen and item["type"] == "function_call_output"
                    and results.setdefault(key, item) == item,
                    "unexpected, duplicate or conflicting recorded output")
            seen.add(key)
        require(seen == issued, "recorded history dropped an observation")
        for op in turn["operations"]:
            if op["tool"] not in ("message", "complete", "declare_delivery"):
                key = op["call_id"]
                require(isinstance(key, str) and key and key not in issued, "duplicate recorded call")
                issued.add(key)
    require(results.keys() == issued, "incomplete historical observations")
    return {key: value["output"] for key, value in results.items()}


def delivery(pack, script, plan, modes, blobs):
    """Bind the original selected files, not the digest of a new submission."""
    declarations = [json.loads(args[1]) for group in plan["guest"] for tool, args in group
                    if tool == "work.declare_delivery"]
    (path,), = declarations
    require(PurePosixPath(path).parent == PurePosixPath("/app"), "unsupported delivery layout")
    file = script["artifacts"][path]
    remaining = {name: dict(bytes=(blobs/key).stat().st_size, mode=modes[name], sha256=key)
                 for name, key in pack["initial"].items() if name != path}
    require({**remaining, path: file} == script["artifacts"]
            and (path not in modes or modes[path] == file["mode"]), "unaccounted original artifact or mode")
    return dict(path=path, bytes=file["bytes"], mode=file["mode"], sha256=checked_sha(file["sha256"]),
                directories=pack["layout"]["directories"])


def check_delivery(raw, file, expected):
    archive = json.loads(raw, object_pairs_hook=unique)
    require(file["format"] == archive["format"] == FORMAT and file["path"] == expected["path"][1:],
            "changed workspace format or destination")
    entries = archive["entries"]
    want = sorted([*expected["directories"], expected["path"]])
    require([e["path"] for e in entries] == want, "missing, reordered or additional workspace entries")
    for entry in entries:
        name = entry["path"]
        require(type(entry["mode"]) is type(entry["length"]) is int, "invalid delivery metadata")
        if name == expected["path"]:
            data = decode(entry["base64"])
            require(set(entry) == {"path", "kind", "mode", "length", "base64"}
                    and entry["kind"] == "file" and entry["mode"] == expected["mode"]
                    and len(data) == entry["length"] == expected["bytes"]
                    and sha256(data).hexdigest() == expected["sha256"], "changed delivered file")
        else:
            require(entry == dict(path=name, kind="directory", mode=expected["directories"][name], length=0),
                    "changed directory metadata")


def image_digest(result):
    from PIL import Image
    raw = decode(result[0]["image_url"].split(",", 1)[1])
    with Image.open(BytesIO(raw)) as image:
        return fingerprint(dict(format=image.format, height=image.height, width=image.width,
                                sha256=sha256(raw).hexdigest()))


def argv_hash(words):
    h = sha256(b"native-argv-v1\0")
    for word in words:
        raw = word.encode()
        h.update(len(raw).to_bytes(8, "little"))
        h.update(raw)
    return h.hexdigest()


def commands(source):
    """Literal foreground lists only. A heredoc is stdin, never additional commands."""
    head, _, body = source.strip().partition("\n")
    lexer = shlex.shlex(head, posix=True, punctuation_chars=";&|<>")
    lexer.whitespace_split = True
    words = list(lexer)
    if body:
        require(len(words) >= 3 and words[-2] == "<<" and body.splitlines()[-1] == words[-1]
                and words[-1] not in body.splitlines()[:-1], "unsupported multiline command")
        words = words[:-2]
    args = []
    for word in [*words, ""]:
        if word in ("&&", ";", ""):
            if ">" in args:
                require(args.index(">") == len(args)-2, "ambiguous redirection")
                args = args[:-2]
            require(args and re.fullmatch(r"[\w./+-]+", args[0]), "dynamic command")
            yield args, word
            args = []
        else:
            require(word == ">" or not re.fullmatch(r"[;&|<>]+", word), "unsupported shell operator")
            args.append(word)


def enter(index, parent, tool, *, args=None, route="core", status=0, resolution=None):
    event = dict(kind="enter", id=index, parent=parent, tool=tool, interface="workspace",
                 attempt=1, route=route, implemented=status not in (126, 127))
    if args:
        event.update(argc=len(args), argv_sha256=argv_hash(args))
    if resolution:
        event["resolution"] = resolution
    return event


def leave(index, status):
    return dict(kind="return", id=index, status=status)


def attachment(pack, name):
    require(name in pack["initial"], "missing original attachment")
    mode = pack["layout"]["files"][name]
    dirs = pack["layout"]["directories"]
    require(mode & 0o400 and all(dirs[str(p)] & 0o100 for p in PurePosixPath(name).parents if str(p) != "/"),
            "unreadable attachment or inaccessible parent")
    return mode


def observation(recorded, outer):
    require(isinstance(recorded, str), "missing original process observation")
    marker = OUTPUT.search(recorded)
    require(marker and EXIT.findall(recorded, 0, marker.start()) == [str(outer)], "historical exit differs")
    output = recorded[marker.end():]
    require(not re.search(r"(?:tokens|characters|bytes|chars) truncated", output), "incomplete historical output")
    return output


def compile_job(pack, blobs, source, outer, output, routes, modes):
    """Return the complete tree, rejection and direct argv indexed by entry ID.

    Keep argv transient. Only the tree and rejection go into the sealed job.
    A skipped conditional has neither an entry nor an argv.
    """
    denied = re.findall(r"^(?:/[\w./-]+|bash|sh): line [1-9]\d*: (.+): "
                        r"(Permission denied|command not found)$", output or "", re.M)
    require(len(denied) <= 1, "ambiguous historical failure")
    events = [enter(0, None, "bash", status=outer)]
    direct = {}
    index = 0
    rejection = None
    status = 0
    skipped = False
    for words, op in commands(source):
        if skipped:
            skipped = op == "&&"
            continue
        index += 1
        parent = index
        argv = [w.replace("$?", str(status)) for w in words]
        direct[parent] = argv
        name = argv[0]
        tool = PurePosixPath(name).name
        status, resolution = 0, None
        if denied and name == denied[0][0]:
            require(rejection is None and all(e["tool"] in ("ls", "cat", "pwd", "bash")
                    for e in events if e["kind"] == "enter"), "ambiguous state before lookup")
            if denied[0][1] == "Permission denied":
                mode = attachment(pack, name)
                require(not mode & 0o111 and mode == modes[name] and len(argv) == 1 and index == 1,
                        "unproven execution denial")
                status, resolution, tool = 126, "not-executable", "lookup"
            else:
                require("/" not in name
                        and len(argv) > 1 and any(a in pack["initial"] for a in argv[1:]),
                        "unproven path miss")
                for operand in argv[1:]:
                    if not operand.startswith("-"):
                        attachment(pack, operand)
                        require(modes[operand] == pack["layout"]["files"][operand], "changed operand mode")
                status, resolution = 127, "not-found"
            rejection = dict(id=index, parent=0, status=status, outer=outer, resolution=resolution,
                             argv_sha256=argv_hash(argv))
        elif name in pack["initial"]:
            require(modes[name] & 0o100, "execution without a registered permission change")
            tool = "script"
        elif name == "chmod":
            require(len(argv) == 3 and argv[1] in ("+x", "u+x") and argv[2] in modes,
                    "unbound permission change")
            modes[argv[2]] |= 0o100 if argv[1] == "u+x" else 0o111
        elif "$?" in " ".join(words):
            require(name == "echo" and (output is None or
                    (output.splitlines() and output.splitlines()[-1] == " ".join(argv[1:]))),
                    "historical continuation missing")
        route = "core" if resolution else routes.get(tool, "core")
        events.append(enter(index, 0, tool, args=argv, route=route, status=status, resolution=resolution))
        if tool == "script" and name in pack["initial"]:
            contents = (blobs/pack["initial"][name]).read_text()
            require(contents.startswith(("#!/bin/sh\n", "#!/bin/bash\n")), "unbound executable")
            for child, _ in commands(contents.partition("\n")[2]):
                index += 1
                require("/" not in child[0], "unbound nested script")
                events.extend([enter(index, parent, child[0], args=child, route=routes.get(child[0], "core")),
                               leave(index, 0)])
        events.append(leave(parent, status))
        skipped = bool(status) and op == "&&"
    require(index and status == outer and bool(denied) == bool(rejection), "unproven historical root outcome")
    if rejection and rejection["status"] != outer:
        require(outer == 0 and len(events) == 5 and events[3]["tool"] == "echo"
                and re.search(r';\s*echo\s+"[^"\n]*\$\?[^"\n]*"\s*$', source)
                and len(output.splitlines()) >= 2 and output.splitlines()[-2].endswith(": " + denied[0][1]),
                "no independent evidence of the failed child and continuation")
    events.append(leave(0, outer))
    return events, rejection, direct


def inputs(pack, script_sha256, bundle_sha256, path):
    return dict(bundle_sha256=bundle_sha256, script_sha256=script_sha256, path=path,
                initial=pack["initial"], layout=pack["layout"])


def prepare_control(job, argv, pack, blobs, args, sent, routes, expected_output):
    """Start an isolated, untimed invocation. Never edit the original workspace."""
    corrected = deepcopy(sent)
    if job["resolution"] == "not-found":
        require("/native/bin" not in sent["path"].split(":"), "unproven path miss")
        path = "/native/bin:" + sent["path"]
        source = "PATH=" + shlex.quote(path) + "; " + shlex.join(argv)
        corrected["path"] = path
        tree = [enter(0, None, "bash"), enter(1, 0, argv[0], args=argv, route=routes.get(argv[0], "core")),
                leave(1, 0), leave(0, 0)]
    else:
        corrected["layout"]["files"][argv[0]] |= 0o100
        source = args[0]
        # The positive tree has the same continuation, with the successful status expanded.
        tree, _, _ = compile_job(pack, blobs, source, 0, None, routes, dict(corrected["layout"]["files"]))
    call = [source, *args[1:]]
    require(expected_output != sha256(b"").hexdigest(), "empty control oracle")
    return dict(args=call, input_sha256=fingerprint(dict(corrected, args=call)), events=tree,
                output_sha256=checked_sha(expected_output))
