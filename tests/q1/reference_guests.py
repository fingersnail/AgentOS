"""Run reviewed Terminal-Bench reference files through the same pytest in two VMs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile

from .eligibility import GUEST_MEMORY_MIB
from .reference_snapshot import read_tree, snapshot_digest, stage_tree
from .reference_state import ADDITIONAL, oracle_files, reference_files, source_files
from .task_protocol import declaration, directory_digests
from .terminalbench import CACHE, COMMIT, QUALITY_SUITE, UpstreamTask, read_index, verified

ROOT = Path(__file__).resolve().parents[2]
# The legacy cases use a single archived reference artifact.
LEGACY = ("log-summary", "regex-log", "cancel-async-tasks")
CASES = (*LEGACY, "hello-world", "classifier-debug", "countdown-game", "constraints-scheduling",
         "heterogeneous-dates", "organization-json-generator", *ADDITIONAL)
PYTHON = "/usr/bin/python3"
CHECK = ["/usr/bin/python", "-P", "-B", "-c",
         'import os,sys; os.chdir("/app"); import pytest; sys.exit(pytest.main(sys.argv[1:]))',
         "-q", "-s", "--tb=short", "--color=no", "--assert=plain", "-p", "no:cacheprovider", "-p", "no:faulthandler",
         "--log-file=/tmp/pytest.log", "--rootdir=/tests", "--confcutdir=/tests", "/tests/test_outputs.py"]
ENV = {"PYTHONPATH": "/verifier.zip", "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1",
       "PYTHONHOME": "/usr", "PYTHONHASHSEED": "17", "PATH": "/usr/bin:/bin",
       "PYTHONDONTWRITEBYTECODE": "1", "LC_ALL": "C", "TMPDIR": "/tmp"}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def submitted_files(directory, layout_path=None, roots=("/app", "/data")):
    """Read only the participant directories in the upstream declaration."""
    if not directory.is_dir() or directory.is_symlink() or not (directory / roots[0][1:]).is_dir():
        raise ValueError(f"a submission needs a snapshot directory containing {roots[0]}")
    if any("/" + path.name not in roots for path in directory.iterdir()):
        raise ValueError("unexpected path outside the declared submission directories")
    files, digest, actual = read_tree(directory, roots=roots)
    if layout_path is None:
        return files, digest, actual
    layout = json.loads(layout_path.read_bytes())
    if set(layout) != set(actual) or any(set(layout[k]) != set(actual[k]) for k in actual):
        raise ValueError("saved permissions and submission contain different paths")
    for kind, entries in layout.items():
        for name, mode in entries.items():
            if type(mode) is not int or not 0 <= mode <= 0o7777 or (kind == "files" and mode & 0o6000):
                raise ValueError(f"unsupported archived mode for {name}")
    return files, snapshot_digest(files, layout), layout


def checker_argv(task):
    argv = list(CHECK)
    protocol = declaration(task)
    if protocol["checker"]["kind"] == "upstream-shell":
        return [PYTHON, "-P", "-B", "-c", SWE_CHECK, protocol["workdir"],
                protocol["checker"]["path"], protocol["checker"]["pytest_target"]]
    if "paths" in protocol["checker"]:
        argv[-1:] = protocol["checker"]["paths"]
    if protocol["workdir"] != "/app":
        pos = argv.index("-c") + 1
        argv[pos] = argv[pos].replace('os.chdir("/app")', f'os.chdir({protocol["workdir"]!r})')
    if task == "aimo-airline-departures":
        argv[0] = PYTHON
    if task == "largest-eigenval":
        # Upstream invokes pytest in /app and imports the submitted eigen.py.
        start = argv.index("-c") + 1
        argv[start] = 'import sys; sys.path.append("/app");' + argv[start]
    return argv


# The script contains its own test patch and install commands. Its shell can
# continue after a failed patch, so attest the resulting named test as well.
SWE_CHECK = """
import hashlib, os, subprocess, sys
cwd, script, target = sys.argv[1:]
os.chdir(cwd)
os.environ["TEST_DIR"] = "/tests"
if os.path.isfile("/opt/d70/python39/bin/python3.9"):
    # The four pinned images use Python 3.9. Let its own venv select its
    # standard library and install the original editable project offline.
    for key in ("PYTHONHOME", "PYTHONPATH", "PIP_TARGET", "PYTEST_DISABLE_PLUGIN_AUTOLOAD"):
        os.environ.pop(key, None)
    os.environ.update(PATH="/opt/d70/python39/bin:" + os.environ["PATH"],
                      PIP_NO_INDEX="1", PIP_FIND_LINKS="/opt/d70/wheelhouse",
                      PIP_DISABLE_PIP_VERSION_CHECK="1", HOME="/tmp",
                      CC="/opt/d70/bin/gcc", CXX="/opt/d70/bin/g++",
                      LDSHARED="/opt/d70/bin/gcc -shared")
proc = subprocess.run(["/bin/bash", script], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
output = proc.stdout.decode(errors="replace")
if len(output) > 14000:
    diagnostics = [line for line in output.splitlines() if line.startswith(("E ", "ERROR:", "error:"))]
    print(output[:3500], *diagnostics[:8], sep=chr(10))
print(output[-10000:], flush=True)
if proc.returncode == 0:
    with open("/tests/.d70-test-sha256") as stream:
        expected = stream.read().strip()
    with open(target, "rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            sys.exit("named pytest did not see the original test patch")
sys.exit(proc.returncode)
"""


def checked_files(cache, name, fetch=False, submission=None, volume=None, *, layout_path=None):
    if name == "count-dataset-tokens" and submission is None:
        if not volume:
            raise ValueError("count-dataset-tokens needs the Q371 cache on --tool-volume")
        tests = source_files(cache, name, fetch, tests_only=True)
        script = Path(__file__).with_name("reference_token_count.py").read_bytes()
        files = {"/" + path: data for path, data in tests.items()}
        files.update({"/tests/.d70-count.py": script, "/app/answer.txt": b" " * 32})
        return files, None, {"directories": {"/app": 0o755}, "files": {"/app/answer.txt": 0o644}}
    if name in ADDITIONAL:
        if submission is None:
            return reference_files(cache, name, fetch, volume)
        files, digest, layout = submitted_files(submission, layout_path, declaration(name)["roots"])
        originals = source_files(cache, name, fetch, tests_only=True)
        files.update(oracle_files(name, originals))
        return files, digest, layout
    if name not in CASES:
        raise ValueError(f"no reviewed reference-file adapter for {name}")
    index = read_index(cache)["blobs"]
    source = "original-tasks/" + name + "/"
    def read(path):
        key = source + path
        data = (cache / key).read_bytes()
        if not verified(data, index[key]):
            raise ValueError(f"pinned Git blob mismatch for {key}")
        return data

    _, output, inputs = QUALITY_SUITE[name]
    read("task.yaml")
    if submission is None:
        task = UpstreamTask(name, cache)
        files = {"/app/" + path: value.encode() for path, value in task.files.items()}
    else:
        files, digest, layout = submitted_files(submission, layout_path)
    for path in inputs:
        data = read(path)
        if path.startswith("tests/"):
            files["/" + path] = data
            if name == "cancel-async-tasks" and path == "tests/test.py":
                files["/app/test.py"] = data
    files["/tests/test_outputs.py"] = read("tests/test_outputs.py")
    if submission is not None:
        return files, digest, layout
    archive_name = "terminal-bench-reference.json" if name in LEGACY else "terminal-bench-m9-reference.json"
    archive = json.loads((ROOT / "tests/fixtures" / archive_name).read_bytes())
    answer = archive["answers"][name]
    data = answer["text"].encode()
    if archive["upstream_commit"] != COMMIT or output != answer["output"] or sha(data) != answer["sha256"]:
        raise ValueError("reference bytes differ from the pinned submission")
    files["/app/" + output] = data
    return files, answer["sha256"], None


def verifier_zip(cache, destination):
    # Bundle the cached pinned verifier with its own dependencies and distribution metadata.
    source = cache / "verifier"
    if not (source / "pytest-8.4.1.dist-info/METADATA").is_file():
        raise ValueError("fetch the pinned Terminal-Bench pytest 8.4.1 verifier first")
    with zipfile.ZipFile(destination, "w") as archive:
        for path in sorted(source.rglob("*")):
            if path.is_file() and (path.suffix == ".py" or ".dist-info" in path.parent.name):
                entry = zipfile.ZipInfo(path.relative_to(source).as_posix())
                archive.writestr(entry, path.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)


def run_logged(command, log, timeout, stop_file=None):
    with log.open("wb") as stream:
        if stop_file is None:
            try:
                return subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT,
                                      timeout=timeout, cwd=ROOT).returncode
            except subprocess.TimeoutExpired:
                return None
        # Let the guest archive the actual submission after the checkpoint. If
        # boot or the guest itself is stuck, release this VM after the grace period.
        import time
        deadline = time.monotonic() + timeout
        with subprocess.Popen(command, stdout=stream, stderr=subprocess.STDOUT, cwd=ROOT) as guest:
            while time.monotonic() < deadline:
                if stop_file.is_file():
                    deadline = min(deadline, time.monotonic() + 90)
                try:
                    return guest.wait(timeout=min(1, max(0, deadline - time.monotonic())))
                except subprocess.TimeoutExpired:
                    pass
            guest.kill()
            guest.wait()
            return None


def assessment(status, output):
    plain = re.sub(r"\x1b\[[0-9;]*m", "", output)
    matches = re.findall(r"\b(\d+) passed\b", plain)
    checked = bool(re.search(r"\b\d+ (?:passed|failed|errors?)\b", plain))
    return dict(status=status, passed=status == 0 and bool(matches) and int(matches[-1]) > 0,
                checker_ran=checked, pytest_passed=int(matches[-1]) if matches else 0, output=output[-2400:])


def linux_qemu(system, job, out, kernel, initrd, *, model_network=False):
    network = (["-netdev", "user,id=model,ipv6=off", "-device", "virtio-net-pci,netdev=model"]
               if model_network else ["-net", "none"])
    command = ["qemu-system-x86_64", "-enable-kvm", "-cpu", "host", "-smp", "2",
               "-m", str(GUEST_MEMORY_MIB), "-nodefaults", "-no-reboot", "-display", "none",
               "-serial", "stdio", *network, "-kernel", str(kernel), "-initrd", str(initrd),
               "-append", "console=ttyS0 rdinit=/init panic=-1"]
    for tag, path in [("system", system), ("job", job), ("results", out)]:
        share = f"local,path={str(path).replace(',', ',,')},mount_tag={tag},security_model=none"
        command.extend(["-virtfs", share + ("" if tag == "results" else ",readonly=on")])
    return command


def linux(work, job, out, timeout, argv, volume=None, roots=("/app", "/data"), *, replay_volume_sha=None, runner=None):
    sys.path.insert(0, str(ROOT / "tools/linux-ext"))
    from guest import RELEASE, ramdisk, system_runtime
    system = work / "system"
    system_runtime(system)
    (system / "bin/python").symlink_to("python3")
    kernel = Path(os.environ.get("AGENT_OS_LINUX_CACHE", Path.home() / ".cache/agent-os-linux-ext")) / "boot" / ("vmlinuz-" + RELEASE)
    env = ENV
    if volume:
        from .reference_volume import linux_tree
        linux_tree(volume, job / "volume")
        env = dict(ENV, PYTHONPATH="/verifier.zip:/m7/volume/usr/lib/python3.12",
                   PATH="/opt/d70/bin:/usr/bin:/bin",
                   HF_HOME="/opt/d70/hf", HF_HUB_OFFLINE="1", HF_DATASETS_OFFLINE="1",
                   RAYON_NUM_THREADS="1", TOKENIZERS_PARALLELISM="false",
                   LD_LIBRARY_PATH="/m7/volume/lib/x86_64-linux-gnu:/opt/d70/replay/lib", OPENBLAS_NUM_THREADS="1", OMP_NUM_THREADS="1")
        if (job / "volume/opt/d70/etc/openssl.cnf").is_file():
            env["OPENSSL_CONF"] = "/opt/d70/etc/openssl.cnf"
        if (job / "volume/usr/bin/awk").is_file():
            (system / "bin/awk").symlink_to("/opt/d70/bin/awk")
    ownership = ""
    if (job / "tests/.d70-snapshot/layout.json").is_file():
        ownership = (f'[os.chown(os.path.join(root,n),1000,1000) for d in {list(roots)!r} '
                     'for root,dirs,files in os.walk(d) for n in dirs+files];')
    setup = (
        'import os,shutil,sys;'
        f'[shutil.copytree("/m7"+d,d) for d in {[*roots, "/tests"]!r} if os.path.isdir("/m7"+d)];'
        f'[os.chown(d,1000,1000) for d in {list(roots)!r} if os.path.isdir(d)];'
        + ownership + 'os.symlink("/m7/verifier.zip","/verifier.zip");'
        'os.setgroups([]);os.setgid(1000);os.setuid(1000);'
        'os.execve(sys.argv[1],sys.argv[1:],' + repr(env) + ')'
    )
    if volume and (job / "volume/opt/d70").is_dir():
        setup = ('import os;os.makedirs("/opt",exist_ok=True);os.symlink("/m7/volume/opt/d70","/opt/d70");' + setup)
    if replay_volume_sha is None and volume and (job / "volume/opt/tbmirror").is_dir():
        setup = ('import os;os.makedirs("/opt",exist_ok=True);'
                 'os.symlink("/m7/volume/opt/tbmirror","/opt/tbmirror");' + setup)
    if replay_volume_sha is not None:
        if not volume or not re.fullmatch(r"[0-9a-f]{64}", replay_volume_sha):
            raise ValueError("invalid replay volume mount")
        setup = ('import os;os.makedirs("/opt/tbvolumes",exist_ok=True);'
                 f'os.symlink("/m7/volume","/opt/tbvolumes/{replay_volume_sha}");'
                 'os.symlink("/m7/mirror","/opt/tbmirror");' + setup)
    initrd = ramdisk(work, [PYTHON, "-c", setup, *argv])
    command = linux_qemu(system, job, out, kernel, initrd)
    log = out / "console.log"
    rc = (runner or run_logged)(command, log, timeout)
    exit_file = out / "guest-exit"
    text = out / "command.log"
    status = int(exit_file.read_text()) if rc == 0 and exit_file.is_file() else None
    return {**assessment(status, text.read_text(errors="replace") if text.exists() else ""),
            "qemu_status": rc, "kernel": kernel.name}


def native_snapshot(work, job, files):
    # Small snapshots keep their historical boot bindings. Bound firmware usage
    # for larger trees by using the linux-compat scene's writable file windows.
    if len(files) <= 8:
        paths = {f"input{i}": name for i, name in enumerate(sorted(files))}
        return paths, {key: job / name.removeprefix("/") for key, name in paths.items()}, {}
    source = work / "window-source"
    windows = {}
    with source.open("wb") as stream:
        stream.write(b"\0")  # Give each logical file an identity distinct from the backing file.
        for name in sorted(files):
            offset = stream.tell()
            with (job / name.removeprefix("/")).open("rb") as data:
                shutil.copyfileobj(data, stream)
            length = stream.tell() - offset
            windows[name] = [offset, length]
            if not length:
                stream.write(b"\0")  # Consecutive empty files need distinct offsets too.
    return {}, {"window-source": source}, windows


def native(work, job, out, kernel, timeout, name, argv, *, startup_bytecode=True, runner=None):
    sys.path.insert(0, str(ROOT / "tests/host/linux"))
    from python3 import make_library, STDLIB
    # The main Python ELF is transported once as "program". The case manifest
    # maps the other readonly paths into one boot-file object.
    library = work / "library.pack"
    dyn = STDLIB / "lib-dynload"
    used = ("_ssl.", "_hashlib.", "_sqlite3.", "_ctypes.", "_bz2.", "_lzma.", "_uuid.")
    if name == "log-summary-date-ranges":
        # This text-only checker uses the space for the complete generated log directory.
        used = tuple(prefix for prefix in used if prefix != "_sqlite3.")
    windows = make_library(library, [p for p in dyn.glob("*.so") if p.name.startswith(used)],
                           startup_bytecode=startup_bytecode)
    layout = job / "tests/.d70-snapshot/layout.json"
    mutable = json.loads(layout.read_bytes())["files"] if layout.is_file() else {}
    paths, inputs, local_windows = native_snapshot(work, job, mutable)
    paths.update(program=argv[0], log="/tmp/pytest.log")
    with library.open("ab") as stream:
        for path in sorted(job.rglob("*")):
            if path.is_file():
                guest_path = "/" + path.relative_to(job).as_posix()
                if guest_path in mutable:
                    continue
                stream.write(bytes(-stream.tell() % 4096))
                windows[guest_path] = [stream.tell(), stream.write(path.read_bytes())]
    writable_log = work / "pytest.log"
    writable_log.write_bytes(b"\n")
    manifest = work / "case.json"
    alias = PYTHON if argv[0] != PYTHON else "/usr/bin/python"
    manifest.write_text(json.dumps(dict(argv=argv, envp=[f"{k}={v}" for k,v in ENV.items()],
                                        files=paths, late={},
                                        late_files={alias: "program"}, library=windows,
                                        local_windows=local_windows, workers=1)))
    inputs.update(case=manifest, library=library, program=Path(PYTHON), log=writable_log)
    size = sum(p.stat().st_size for p in inputs.values())
    if size > 32 << 20:
        if startup_bytecode:
            # Repack before creating the disk. Large existing workloads can
            # still use the complete source library under the original limit.
            return native(work, job, out, kernel, timeout, name, argv, startup_bytecode=False, runner=runner)
        return {**assessment(None, f"boot files exceed 32 MiB: {size} bytes"), "boot_bytes": size}
    disk = work / "objects.raw"
    with disk.open("wb") as stream:
        stream.truncate(192 << 20)
    command = [ROOT / "tools/run-qemu.sh", "--scenario", "linux-compat", "--no-forward",
               "--smp", "2", "--memory-mib", str(GUEST_MEMORY_MIB), "--kernel", kernel,
               "--disk", disk, "--accel", "kvm", "--timeout", str(timeout)]
    for key, path in inputs.items():
        command.extend(["--file", f"{key}={path}"])
    log = out / "console.log"
    rc = (runner or run_logged)(command, log, timeout + 5)
    lines = log.read_text(errors="replace").splitlines()
    rows = [json.loads(line.removeprefix("linux-compat: ")) for line in lines if line.startswith("linux-compat: {")]
    row = rows[-1] if len(rows) == 1 else {}
    output = bytes(row["bytes"]).decode(errors="replace") if row else "\n".join(lines[-12:])
    return {**assessment(row.get("status") if rc == 0 else None, output), "qemu_status": rc,
            "boot_bytes": size, "enosys": row.get("enosys"), "kernel_sha256": sha(kernel.read_bytes())}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--task", choices=CASES, required=True)
    parser.add_argument("--side", choices=("linux", "wagent", "both"), required=True,
                        help="both grades the very same prepared snapshot in two independent guests")
    parser.add_argument("--cache", type=Path, default=CACHE)
    parser.add_argument("--fetch-reference", action="store_true", help="cache pinned inputs used to reconstruct a reference")
    parser.add_argument("--submission", type=Path, help="grade the participant's complete app/ and optional data/ snapshot")
    parser.add_argument("--submission-layout", type=Path, help="original guest modes for a transported submission")
    parser.add_argument("--kernel", type=Path)
    parser.add_argument("--tool-volume", type=Path, help="T0325 read-only AGTOOLS1 image for either guest")
    parser.add_argument("--pack", type=Path, help="production boot pack for a volume-backed wAgent guest")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()
    if args.side != "linux" and (not args.kernel or not args.kernel.is_file()):
        parser.error("wagent needs --kernel built with linux-scenarios")
    if args.tool_volume and not args.tool_volume.is_file():
        parser.error("--tool-volume needs the immutable AGTOOLS1 image")
    if args.tool_volume and args.side != "linux" and not args.pack:
        parser.error("the wAgent tool-volume scene also needs --pack")
    if args.submission_layout and not args.submission:
        parser.error("--submission-layout needs --submission")
    files, digest, layout = checked_files(args.cache, args.task, args.fetch_reference, args.submission, args.tool_volume,
                                          layout_path=args.submission_layout)
    out = args.out.resolve()
    if args.side == "both":
        out.mkdir(parents=True, exist_ok=False)
        passed = [grade(args, side, out / side, files, digest, layout) for side in ("linux", "wagent")]
        return int(not all(passed))
    return int(not grade(args, args.side, out, files, digest, layout))


def grade(args, side, out, files, digest, layout):
    out.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        job = work / "job"
        protocol = declaration(args.task)
        (job / protocol["roots"][0][1:]).mkdir(parents=True)
        stage_tree(job, files, layout)
        verifier_zip(args.cache, job / "verifier.zip")
        # Match the executable name used by the upstream checker's child process.
        argv = checker_argv(args.task)
        count_reference = args.task == "count-dataset-tokens" and args.submission is None
        if count_reference:
            argv = list(argv)
            i = argv.index("-c") + 1
            argv[i] = "exec(open('/tests/.d70-count.py').read());" + argv[i]
        html_resource = None
        if args.task == "html-finance-verify" and args.submission is None:
            from .reference_cache import CATALOG, matches
            html_resource, = (r for r in json.loads(CATALOG.read_bytes())["resources"] if r["task"] == args.task)
            asset, = html_resource["files"]
            path = "/app/" + asset["path"]
            if not matches(files[path], asset):
                raise ValueError("MHTML input differs from the original Dockerfile's pinned object")
            expected = sha(files[path])
            argv = list(argv)
            start = argv.index("-c") + 1
            argv[start] = (
                "import hashlib,json\n"
                f"with open({path!r}, 'rb') as stream: resource=hashlib.file_digest(stream,'sha256').hexdigest()\n"
                "with open('/app/value.txt','rb') as stream: answer=hashlib.file_digest(stream,'sha256').hexdigest()\n"
                "reference=hashlib.sha256(json.dumps({'/app/value.txt':answer},sort_keys=True).encode()).hexdigest()\n"
                "print('D70_MHTML',json.dumps(dict(input_sha256=resource,reference_sha256=reference)),flush=True)\n"
                + argv[start])
        if layout:
            argv = list(argv)
            start = argv.index("-c") + 1
            argv[start] = "exec(open('/tests/.d70-snapshot/restore.py').read());" + argv[start]
        if side == "linux":
            result = linux(work, job, out, args.timeout, argv, args.tool_volume, protocol["roots"])
        elif args.tool_volume:
            from .reference_volume import original
            result = original(work, job, out, args.kernel.resolve(), args.timeout, args.tool_volume, args.pack, argv,
                              compress_workspace=args.task == "movie-helper")
        else:
            result = native(work, job, out, args.kernel.resolve(), args.timeout, args.task, argv)
        if args.tool_volume:
            from .reference_volume import digest as volume_digest
            result["tool_volume_sha256"] = volume_digest(args.tool_volume)
        result.update(commit=COMMIT, task=args.task, side=side, memory_mib=GUEST_MEMORY_MIB,
                      pytest_argv=argv, oracle_sha256=sha(files[protocol["checker"]["path"]]),
                      task_protocol=protocol, directory_sha256=directory_digests(protocol["roots"], files, layout),
                      verifier_sha256=sha((job / "verifier.zip").read_bytes()))
        if "paths" in protocol["checker"]:
            result["oracle_files_sha256"] = {p: sha(files[p]) for p in protocol["checker"]["paths"]}
        hashes = {p: sha(data) for p, data in files.items()}
        snapshot = {"layout": layout, "sha256": hashes} if layout else hashes
        result["snapshot_sha256"] = sha(json.dumps(snapshot, sort_keys=True).encode())
        if layout:
            result["file_modes_sha256"] = sha(json.dumps(layout, sort_keys=True).encode())
        if html_resource:
            result["upstream_resources"] = [dict(html_resource, files=[dict(asset, sha256=expected,
                url=html_resource["url"].replace("/tree/", "/resolve/") + "/" + asset["path"])])]
            evidence = re.search(r"^D70_MHTML (\{.*\})$", result["output"], re.MULTILINE)
            proof = json.loads(evidence[1]) if evidence else {}
            if proof == {"input_sha256": expected, "reference_sha256": digest}:
                result["offline_reference"] = proof
            else:
                result.update(passed=False, error="guest did not attest to the pinned MHTML input and reference")
        if count_reference:
            evidence = re.search(r"^D70_OFFLINE (\{.*\})$", result["output"], re.MULTILINE)
            resources = (ROOT / "tests/fixtures/t0324/hf-resources.json").read_bytes()
            proof = json.loads(evidence[1]) if evidence else {}
            if proof.get("resources_sha256") == sha(resources):
                digest = proof["reference_sha256"]
                result.update(offline_reference=proof, upstream_resources=json.loads(resources))
            else:
                result.update(passed=False, error="guest did not attest to the pinned upstream snapshot")
        result["submission_sha256" if args.submission is not None else "reference_sha256"] = digest
    (out / "check.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, ensure_ascii=False))
    return result["passed"]


if __name__ == "__main__":
    sys.exit(main())
