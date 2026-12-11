"""Pinned Terminal-Bench inputs and the same upstream pytest oracle for both systems."""
import hashlib
from contextlib import ExitStack
import json
import math
import random
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
from urllib.request import urlopen

import yaml

from .tasks import Task
from .selection_reasons import reason_for


COMMIT = "d28711d0da2675d0bb1d56de45ae5df6082438a3"
SELECTION_SHA256 = "e8ec7f22fb460c4cde9a8bd548b529677614db9c2aefecedd88840c2f70b86dc"
INVENTORY_SHA256 = "e0ed8803bff3aa1d44ee76bcbc930b6fc6e952e930e6ee783b4119268c2c546d"
SCALE_SHA256 = "153042eb999988daca0edd5fc194b1bca4760edeebbc1f8e47665d69016eb442"
REPO = "harbor-framework/terminal-bench-1"
CACHE = Path(os.environ.get("XDG_CACHE_HOME", Path.home()/".cache"))/"agent-os"/"terminal-bench"/COMMIT
SCRIPTS = ("collect_data.sh", "process_data.sh", "generate_report.sh", "run_pipeline.sh")
SUITE = {
    "log-summary": ("data", "summary.csv", ("logs/app1.log", "logs/app2.log", "logs/db.log")),
    "regex-log": ("text", "regex.txt", ()),
    "cancel-async-tasks": ("program", "run.py", ("tests/test.py",)),
    "processing-pipeline": ("repair", "bundle.json", SCRIPTS),
}
QUALITY_SUITE = {
    **SUITE,
    "heterogeneous-dates": ("data","avg_temp.txt",("task-deps/daily_temp_sf_high.csv","task-deps/daily_temp_sf_low.csv")),
    "organization-json-generator": ("data","organization.json",("departments.csv","employees.csv","projects.csv","schema.json")),
    "constraints-scheduling": ("data","meeting_scheduled.ics",tuple(f"inputs/{n}_calendar.ics" for n in ("alice","bob","carol"))),
    "hello-world": ("text","hello.txt",()),
    "classifier-debug": ("text","answer.txt",("code.py",)),
    "countdown-game": ("program","output.txt",()),
    "aimo-airline-departures": ("program","bundle.json",()),
    "fix-permissions": ("repair","bundle.json",("process_data.sh",)),
}
TASK_SETS = {"scale":SUITE,"quality":QUALITY_SUITE}
INITIAL_MODES = dict(zip(SCRIPTS, (0o311, 0o644, 0o755, 0o644)))


def scale_batch(task_map, names, seed, size):
    order = list(names or SUITE)
    random.Random(seed).shuffle(order)
    return [task_map[order[i % len(order)]] for i in range(size)]


def select_tasks(group, requested=None):
    suite = TASK_SETS[group]
    tasks = list(dict.fromkeys(requested or suite))
    if outside := set(tasks)-set(suite):
        raise ValueError(f"{', '.join(sorted(outside))} outside the {group} task set")
    return tasks


def first_by_family(tasks):
    first = {}
    for name in tasks:
        first.setdefault(QUALITY_SUITE[name][0],name)
    return list(first.values())


def selected_paths(suite=QUALITY_SUITE):
    return ["LICENSE", *(f"original-tasks/{task}/{p}" for task, (_, _, inputs) in suite.items()
                         for p in ("task.yaml", "tests/test_outputs.py", *inputs))]


def get(url):
    with urlopen(url, timeout=45) as response:
        return response.read()


def verified(data, sha):
    return hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest() == sha


def read_index(root, group="scale"):
    index = json.loads((root/"index.json").read_bytes())
    blobs = index["blobs"]
    digest = hashlib.sha256(json.dumps(blobs, sort_keys=True).encode()).hexdigest()
    legacy = digest==SCALE_SHA256
    suite = SUITE if legacy else QUALITY_SUITE
    roster = hashlib.sha256(json.dumps(index["candidates"],sort_keys=True).encode()).hexdigest()
    if (digest not in {SCALE_SHA256,SELECTION_SHA256} or index["commit"]!=COMMIT
            or set(blobs)!=set(selected_paths(suite)) or roster!=INVENTORY_SHA256):
        raise ValueError("Terminal-Bench source index differs from the pinned selection")
    if legacy and group=="quality":
        fetch(root)
        return read_index(root,group)
    return index


def fetch(root):
    """Only public instructions, inputs, checks and the upstream license enter the cache."""
    root.mkdir(parents=True, exist_ok=True)
    tree = json.loads(get(f"https://api.github.com/repos/{REPO}/git/trees/{COMMIT}?recursive=1"))
    if tree.get("truncated"):
        raise ValueError("upstream task index is incomplete")
    paths = {entry["path"]: entry for entry in tree["tree"]}
    blobs = {p: paths[p]["sha"] for p in selected_paths()}
    if hashlib.sha256(json.dumps(blobs, sort_keys=True).encode()).hexdigest() != SELECTION_SHA256:
        raise ValueError("unexpected Terminal-Bench task or verifier version")
    for path, sha in blobs.items():
        dest = root/path
        if dest.is_file() and verified(dest.read_bytes(), sha):
            continue
        data = get(f"https://raw.githubusercontent.com/{REPO}/{COMMIT}/{path}")
        if not verified(data, sha):
            raise ValueError("Git blob mismatch: " + path)
        dest.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as staged:
            staged.write(data)
        Path(staged.name).replace(dest)
    candidates = sorted(p.split("/")[1] for p, entry in paths.items()
                        if p.startswith("original-tasks/") and p.count("/") == 1 and entry["type"] == "tree")
    candidates_info = {}
    for name in candidates:
        prefix = f"original-tasks/{name}/"
        inputs = [entry for p, entry in paths.items() if p.startswith(prefix) and entry["type"] == "blob"
                  and not p[len(prefix):].startswith(("tests/", "solution", "task.yaml", "run-tests.",
                                                      "Dockerfile", "docker-compose."))]
        candidates_info[name] = dict(files=len(inputs), bytes=sum(e["size"] for e in inputs))
    index = dict(commit=COMMIT, blobs=blobs, candidates=candidates_info)
    if hashlib.sha256(json.dumps(candidates_info,sort_keys=True).encode()).hexdigest()!=INVENTORY_SHA256:
        raise ValueError("upstream candidate inventory differs from the pinned snapshot")
    if not (root/"verifier"/"pytest").is_dir():
        subprocess.run(["uv", "pip", "install", "--target", str(root/"verifier"), "pytest==8.4.1"], check=True)
    with tempfile.NamedTemporaryFile(mode="w",dir=root,delete=False) as staged:
        json.dump(index,staged,sort_keys=True)
    Path(staged.name).replace(root/"index.json")


def inventory(root, group="quality"):
    rows = []
    for name,size in sorted(read_index(root)["candidates"].items()):
        rows.append(dict(task=name,selected=name in TASK_SETS[group],scale=name in SUITE,
                         quality=name in QUALITY_SUITE,family=QUALITY_SUITE[name][0] if name in QUALITY_SUITE else "",
                         reason=reason_for(name,size),**size))
    return rows


def file_mode(value):
    if not isinstance(value, str) or len(value) not in (3, 4) or any(c not in "01234567" for c in value):
        raise ValueError("expected an octal permission mode")
    mode = int(value, 8)
    if mode > 0o777:
        raise ValueError("expected ordinary permission bits")
    return mode


def repaired_files(content):
    state = json.loads(content)
    if not isinstance(state, dict) or not isinstance(state.get("files"), dict) or set(state["files"]) != set(SCRIPTS):
        raise ValueError("expected all four pipeline scripts")
    files = {name:(state["files"][name]["text"].encode("utf-8"), file_mode(state["files"][name]["mode"]))
             for name in SCRIPTS}
    return files, file_mode(state["output_dir_mode"])


def bundle_files(name, content):
    if name=="processing-pipeline":
        return repaired_files(content)
    state = json.loads(content)
    if name=="fix-permissions":
        return {"process_data.sh":(state["text"].encode("utf-8"),file_mode(state["mode"]))},None
    if name=="aimo-airline-departures":
        names = ("airline_analysis.py","results.txt")
        if not isinstance(state,dict) or set(state)!=set(names):
            raise ValueError("expected both airline_analysis.py and results.txt")
        return {path:(state[path].encode("utf-8"),0o644) for path in names},None
    raise ValueError("unknown task output bundle")


class UpstreamTask(Task):
    def __init__(self, name, root):
        family, output, inputs = QUALITY_SUITE[name]
        self.root = root
        self.source = root/"original-tasks"/name
        meta = yaml.safe_load((self.source/"task.yaml").read_bytes())
        self.checker_timeout_s = float(meta.get("max_test_timeout_sec", 75))
        files = {}
        for path in inputs:
            if path.startswith("tests/"):
                continue
            target = path
            if name in ("heterogeneous-dates","constraints-scheduling"):
                target = Path(path).name
            if name=="organization-json-generator" and path.endswith(".csv"):
                target = "data/"+path
            files[target] = (self.source/path).read_bytes().decode()
        if len(files)>4 or sum(len(text.encode()) for text in files.values())>8192:
            raise ValueError(f"{name} exceeds the budget for materialized initial files")
        if name == "processing-pipeline":
            files["process_data.sh"] = files["process_data.sh"].replace("\r\n", "\n").replace("\n", "\r\n")
            files["generate_report.sh"] = files["generate_report.sh"].replace("#!/bin/bash", "#!/bin/nonexistent", 1)
        super().__init__(name, family, meta["instruction"], files, output, None,
                         timeout_s=int(meta.get("max_agent_timeout_sec", 180)))

    def prompt(self, base_url="", delivery="message"):
        if self.name=="fix-permissions":
            return (super().prompt(base_url,delivery) + '\nInitial process_data.sh mode: 644. '
                    'Submit the final script as {"text": full script text, "mode": octal string} in bundle.json.')
        if self.name=="aimo-airline-departures":
            return (super().prompt(base_url,delivery) + '\nSubmit the final contents of both files as a JSON object '
                    'mapping "airline_analysis.py" and "results.txt" to their full text.')
        if self.name!="processing-pipeline":
            return super().prompt(base_url, delivery)
        modes = {"/app/"+n:format(m, "03o") for n,m in INITIAL_MODES.items()} | {"/data/output":"000"}
        return (self.instruction + "\nOriginal file modes " + json.dumps(modes) +
                "\nInitial /app file contents " + json.dumps(self.files) +
                '\nReturn the final filesystem in one JSON object with keys "files" and "output_dir_mode". '
                'In "files", map each of the four script basenames to {"text": full text, "mode": octal string}. '
                '"output_dir_mode" is an octal string for /data/output. The checker runs the repaired pipeline.')

    def check_output(self, content, stdout=None, stderr=None):
        if not isinstance(content, str) or len(content.encode()) > 65536:
            return False, "missing or oversized task output"
        with tempfile.TemporaryDirectory(prefix="q1-oracle-") as tmp:
            work = Path(tmp)/"app"
            data = Path(tmp)/"data"
            work.mkdir()
            (data/"output").mkdir(parents=True)
            try:
                if self.output=="bundle.json":
                    files, output_mode = bundle_files(self.name,content)
                    for name,(contents,mode) in files.items():
                        (work/name).write_bytes(contents)
                        (work/name).chmod(mode)
                    if output_mode is not None:
                        (data/"output").chmod(output_mode)
                else:
                    self.materialize(work)
                    (work/self.output).write_text(content)
                if self.name=="cancel-async-tasks":
                    shutil.copyfile(self.source/"tests/test.py", work/"test.py")
                # Upstream checks see the exact container paths. Only these temporary outputs are writable.
                args = ["bwrap", "--die-with-parent", "--unshare-all", "--new-session", "--clearenv",
                        "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                        "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                        "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--dir", "/tools",
                        "--symlink", "/usr/bin/python3", "/tools/python", "--setenv", "PATH", "/tools:/usr/bin:/bin",
                        "--setenv", "LANG", "C.UTF-8", "--setenv", "PYTHONPATH", "/pytest",
                        "--setenv", "PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1", "--setenv", "PYTHONDONTWRITEBYTECODE", "1",
                        "--ro-bind", str(self.root/"verifier"), "/pytest", "--ro-bind", str(self.source/"tests"), "/tests",
                        "--bind", str(work), "/app", "--dir", "/data", "--bind", str(data/"output"), "/data/output",
                        "--chdir", "/app",
                        "/usr/bin/python3", "-P", "-m", "pytest", "-q", "--tb=line", "-p", "no:cacheprovider",
                        "/tests/test_outputs.py"]
                with ExitStack() as stack:
                    log = stdout or stack.enter_context(tempfile.TemporaryFile())
                    errors = stderr or stack.enter_context(tempfile.TemporaryFile())
                    args = ["prlimit", f"--cpu={math.ceil(self.checker_timeout_s)}", "--as=1073741824",
                            "--fsize=2097152", "--nofile=128", "--", *args]
                    completed = subprocess.run(args, stdout=log, stderr=errors, timeout=self.checker_timeout_s)
                    log.seek(0, 2)
                    log.seek(max(0, log.tell()-1200))
                    detail = log.read().decode(errors="replace").strip()
                failed = re.findall(r"^FAILED (\S+::\w+)", detail, re.M)
                stats = re.findall(r"\b\d+ (?:failed|passed|errors?|skipped)\b", detail)
                return completed.returncode == 0, ", ".join([*stats, *failed]) or f"pytest exit {completed.returncode}"
            except (KeyError, TypeError, ValueError, AttributeError, OSError, subprocess.TimeoutExpired) as error:
                return False, str(error)
            finally:
                (data/"output").chmod(0o700)


def catalog(root, group="scale"):
    index = read_index(root,group)
    suite = TASK_SETS[group]
    for path in selected_paths(suite):
        sha = index["blobs"][path]
        if not verified((root/path).read_bytes(), sha):
            raise ValueError("modified Terminal-Bench input or verifier: " + path)
    if not (root/"verifier"/"pytest").is_dir():
        raise ValueError("fetch the pinned host-side verifier first")
    return {n:UpstreamTask(n,root.resolve()) for n in suite}
