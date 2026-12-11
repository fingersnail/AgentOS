"""Q409 keeps install turns and identifies their versioned offline inputs on both guests."""

from datetime import datetime
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit

CUTOFF = Path(__file__).resolve().parents[1] / "fixtures/t0324/snapshot-candidates.json"
INSTALL = re.compile(r"(?:^|[;&|\s])(?:curl|wget|uv\s+add|(?:python\S*\s+-m\s+)?pip[0-9.]*\s+install|apt(?:-get)?\s+(?:update|install))\s")
PREFIX = "/opt/tbmirror"


def commands(script):
    return {str(r["ordinal"]): op["arguments"]["cmd"] for r in script["rounds"]
            for op in r["operations"] if op["tool"] == "exec_command"
            and INSTALL.search(op["arguments"]["cmd"] + " ")}


def local_path(name):
    path = PurePosixPath(name)
    if not path.parts or path.is_absolute() or ".." in path.parts or str(path) != name:
        raise ValueError(f"invalid offline mirror path {name}")
    return name


def git_sources(mirror, path_for):
    sources = mirror.get("sources", {})
    for directory, source in sources.items():
        local_path(directory)
        if source["type"] != "git" or urlsplit(source["url"]).scheme not in ("http", "https"):
            raise ValueError(f"{directory}: invalid Git source")
        if path_for is None:
            raise ValueError(f"{directory}: local Git mirror required for validation")
        if not all(re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", source[key]) for key in ("commit", "tree")):
            raise ValueError(f"{directory}: invalid Git commit or tree")
        # Resolve only published refs and objects. The temporary bare repository
        # has no remotes, replace refs, alternates, or inherited Git configuration.
        env = dict(PATH=os.defpath, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_ALLOW_PROTOCOL="", GIT_NO_LAZY_FETCH="1", GIT_NO_REPLACE_OBJECTS="1")
        tag = "refs/tags/" + source["tag"]
        if subprocess.run(["git", "check-ref-format", tag], env=env).returncode:
            raise ValueError(f"{directory}: invalid Git tag")
        with TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "refs").mkdir()
            for name, row in mirror["files"].items():
                if not name.startswith(directory + "/"):
                    continue
                member = name[len(directory) + 1:]
                if not re.fullmatch(r"HEAD|packed-refs|refs/(?:heads|tags)/[a-zA-Z0-9_./-]+|"
                                    r"objects/(?:[0-9a-f]{2}/[0-9a-f]{38,62}|pack/pack-[0-9a-f]+\.(?:idx|pack))",
                                    member):
                    raise ValueError(f"{name}: unexpected entry in offline Git mirror")
                path = path_for(name, row)
                if path.is_symlink() or not path.is_file():
                    raise ValueError(f"{name}: missing ordinary Git mirror file")
                dest = repo / member
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, dest)
                with dest.open("rb") as data:
                    if hashlib.file_digest(data, "sha256").hexdigest() != row["sha256"]:
                        raise ValueError(f"{name}: Git mirror file digest differs")
            for kind in ("commit", "tree"):
                result = subprocess.run(["git", "--git-dir", repo, "rev-parse", "--verify",
                                         tag + "^{" + kind + "}"], env=env, text=True, capture_output=True)
                if result.returncode or result.stdout.strip() != source[kind]:
                    raise ValueError(f"{directory}: Git tag {source['tag']} differs from pinned {kind}")
    return sources


def validate(mirror, script, *, path_for=None):
    original = commands(script)
    if mirror["script_sha256"] != script["script_sha256"] or set(mirror["rounds"]) != set(original):
        raise ValueError("offline mirror must cover the install turns of this exact script")
    cutoff = datetime.fromisoformat(json.loads(CUTOFF.read_bytes())["cutoff_utc"])
    for name, resource in mirror["files"].items():
        local_path(name)
        if (not resource["version"] or not resource["source"]
                or datetime.fromisoformat(resource["published_at"]) > cutoff):
            raise ValueError(f"{name}: missing or out-of-range package or installer version")
    if not re.fullmatch(r"[a-zA-Z0-9_-]+", script["task"]):
        raise ValueError("invalid task name for offline mirror")
    sources = git_sources(mirror, path_for)
    for index, cmd in original.items():
        rule = mirror["rounds"][index]
        if rule["original"] != cmd or not rule["requires"] or not set(rule["requires"]) <= set(mirror["files"]):
            raise ValueError(f"turn {index}: missing pinned inputs for {cmd}")
        target = PREFIX + "/" + script["task"] + "/"
        for key, value in rule.get("env", {}).items():
            if key == "INSTALLER_DOWNLOAD_URL" and value.startswith("file://" + target):
                prefix = local_path(value.removeprefix("file://" + target)) + "/"
                if not any(f.startswith(prefix) and f.endswith(".tar.gz") for f in rule["requires"]):
                    raise ValueError(f"turn {index}: missing pinned installer binary archive")
                continue
            if key not in ("PIP_FIND_LINKS","UV_FIND_LINKS","APT_CONFIG","UV_CONFIG_FILE") or not value.startswith(target):
                raise ValueError(f"turn {index}: install configuration must point inside its offline mirror")
            name = local_path(value.removeprefix(target))
            if key in ("APT_CONFIG", "UV_CONFIG_FILE") and name not in rule["requires"]:
                raise ValueError(f"turn {index}: installer configuration is missing from the pinned inputs")
        if re.search(r"\bapt(?:-get)?\s+(?:update|install)\b", cmd) and "APT_CONFIG" not in rule.get("env", {}):
            raise ValueError(f"turn {index}: apt requires a pinned configuration with local sources")
        for url, name in rule.get("url_files", {}).items():
            if url not in cmd or urlsplit(url).scheme not in ("http","https") or name not in rule["requires"]:
                raise ValueError(f"turn {index}: installer replacement differs from source command")
            resource = mirror["files"][name]
            if resource["source"] != url:
                version = resource["version"]
                aliases = {"https://astral.sh/uv/install.sh", f"https://astral.sh/uv/{version}/install.sh"}
                release = f"https://github.com/astral-sh/uv/releases/download/{version}/uv-installer.sh"
                if resource["source"] != release or url not in aliases or resource.get("requested_url") != url:
                    raise ValueError(f"turn {index}: installer differs from its registered upstream source")
        remaining = adapted(cmd, rule, script["task"])
        for url, directory in rule.get("git_urls", {}).items():
            source = sources.get(directory)
            members = {n for n in mirror["files"] if n.startswith(directory + "/")}
            if not source or source["url"] != url or not members or not members <= set(rule["requires"]):
                raise ValueError(f"turn {index}: missing pinned Git source")
            spec = "git+" + url + "@" + source["tag"]
            remaining, count = re.subn(re.escape(spec) + r"""(?=$|[\s#'";|&])""", "git-source", remaining)
            if not count:
                raise ValueError(f"turn {index}: command differs from pinned Git source or tag")
        if re.search(r"https?://", remaining):
            raise ValueError(f"turn {index}: network URL still present in offline install command")


def adapted(cmd, rule, task):
    for url, name in rule.get("url_files", {}).items():
        cmd = cmd.replace(url, "file://" + PREFIX + "/" + task + "/" + name)
    return cmd


def environment(rule, task):
    directory = PREFIX + "/" + task
    env = dict(PIP_NO_INDEX="1", UV_NO_INDEX="1", UV_PYTHON_DOWNLOADS="never",
               PIP_FIND_LINKS=directory, UV_FIND_LINKS=directory)
    if urls := rule.get("git_urls"):
        env.update(GIT_ALLOW_PROTOCOL="file", GIT_CONFIG_COUNT=str(len(urls)),
                   GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null")
        for i, (url, path) in enumerate(sorted(urls.items())):
            # A filesystem source allows Git to copy the registered objects
            # locally. A file:// URL instead starts a new pack negotiation.
            env[f"GIT_CONFIG_KEY_{i}"] = f"url.{directory}/{local_path(path)}.insteadOf"
            env[f"GIT_CONFIG_VALUE_{i}"] = url
    env.update(rule.get("env", {}))
    return "export " + " ".join(k+"="+shlex.quote(v) for k,v in sorted(env.items()))


def load(path, script, store):
    mirror = json.loads(path.read_bytes())
    validate(mirror, script, path_for=lambda name, _: path.parent / name)
    for name, row in mirror["files"].items():
        file = path.parent / local_path(name)
        if store(file.read_bytes()) != row["sha256"]:
            raise ValueError(f"{name}: installation archive differs from declared digest")
    return mirror


def materialize(mirror, blobs, dest):
    for name, resource in mirror["files"].items():
        target = dest / local_path(name)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(blobs/resource["sha256"], target)
        target.chmod(0o444)


def install_volume(base, output, mirror, task, source, *, recording_mount=False):
    """Prepare the read-only tool volume with the paths visible in the task guest."""
    from .reference_volume import digest, linux_tree
    with TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp)
        root = stage / "volume"
        root.mkdir()
        if base is not None:
            linux_tree(base, root)
        if recording_mount:
            if base is None:
                raise ValueError("a recording mount requires a registered tool volume")
            mount = root / "m7/volume"
            if mount.exists():
                raise ValueError("the recording mount overlaps a path on the tool volume")
            # Copy only verified entries from the source image, before adding any install mirror.
            alias = shutil.copytree(root, stage / "recording-volume", copy_function=os.link)
            mount.parent.mkdir(exist_ok=True)
            alias.rename(mount)
        prefix = root / PREFIX.lstrip("/") / task
        for name, resource in mirror.get("files", {}).items():
            target = prefix / local_path(name)
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.exists():
                raise ValueError(f"mirror collides with tool volume at {target.relative_to(root)}")
            shutil.copyfile(source(name, resource), target)
            if digest(target) != resource["sha256"]:
                raise ValueError(f"mirror digest changed for {name}")
        builder = Path(__file__).resolve().parents[2] / "tools/make-tool-volume.py"
        subprocess.run([sys.executable, builder, root, output], check=True)


def extend_toolbox(root, toolbox, directory, pack, *, mirror_on_volume=False):
    mirror = pack.get("install_mirror", {})
    script = json.loads((directory / "blobs" / pack["script"]).read_bytes())
    shell = any(op["tool"] == "exec_command" for row in script["rounds"] for op in row["operations"])
    if not mirror and not shell:
        return toolbox
    manifest = json.loads(Path(toolbox["linux-tools.json"]["path"]).read_bytes())
    if shell:
        # These applets use the BusyBox binary already present in the boot toolbox.
        for applet in ("awk", "basename", "cp", "cut", "diff", "dirname", "find", "grep", "head", "id", "ls",
                       "mv", "od", "printf", "pwd", "rm", "sed", "sha256sum", "sort", "tail", "tee", "touch", "uniq", "wc"):
            manifest.setdefault("/bin/" + applet, manifest["/bin/busybox"])
    binary = Path(toolbox["linux-tools.pack"]["path"])
    if mirror and not mirror_on_volume:
        binary = root/"offline-tools.pack"
        shutil.copyfile(toolbox["linux-tools.pack"]["path"], binary)
        with binary.open("ab") as output:
            for name, entry in sorted(mirror["files"].items()):
                dest = PREFIX + "/" + pack["task"] + "/" + name
                if dest in manifest:
                    raise ValueError(f"{dest} conflicts with the boot toolbox")
                output.write(bytes(-output.tell() % 4096))
                start = output.tell()
                with (directory/"blobs"/entry["sha256"]).open("rb") as source:
                    shutil.copyfileobj(source, output)
                manifest[dest] = [start, output.tell()-start]
    index = root/"offline-tools.json"
    index.write_text(json.dumps(manifest))
    files = {"linux-tools.json":index, "linux-tools.pack":binary}
    result = {}
    for key, file in files.items():
        with file.open("rb") as stream:
            result[key] = dict(path=str(file), sha256=hashlib.file_digest(stream, "sha256").hexdigest())
    (root/"toolbox.json").write_text(json.dumps(result))
    return result
