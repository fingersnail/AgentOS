"""Participant inputs and pinned original checker for an offline replay bundle."""
import base64
from contextlib import contextmanager
from functools import cache
import csv
import hashlib
import json
import os
import shlex
from pathlib import Path, PurePosixPath
import subprocess
from tempfile import TemporaryDirectory

from .file_plan import canonical
from .recorded_plan import round_identity
from .reference_guests import checker_argv
from .reference_snapshot import write_contents
from .reference_volume import digest as volume_digest, linux_tree
from .replay_bundle import validate
from .tasks import Task
from .terminalbench import CACHE, COMMIT
from .task_protocol import declaration
from .workspace_archive import FORMAT, restore


@cache
def legacy_checker_timeouts():
    path = Path(__file__).resolve().parents[1] / "fixtures/terminal-checker-timeouts.json"
    policy = json.loads(path.read_bytes())
    if policy["commit"] != COMMIT:
        raise ValueError("checker timeouts belong to a different upstream revision")
    return policy["max_test_timeout_sec"]


def checker_timeout(spec):
    if "checker_timeout_s" in spec:
        return spec["checker_timeout_s"]
    return legacy_checker_timeouts().get(spec["task"], 75)


def workspace_capture(pack, blobs, single):
    old_sha = os.environ.get("AGENT_OS_T0329_SINGLE_FILE_SHA256")
    if not old_sha:
        return True
    # These five original receipts hashed one exported file. Only their exact
    # archived bundles can select that wire format during a historical replay.
    ledger = Path(__file__).resolve().parents[1] / "fixtures/t0332/tasks.csv"
    with ledger.open(newline="") as stream:
        registered = any(r["task"] == pack["task"] and r["bundle_sha256"] == old_sha
                         for r in csv.DictReader(stream))
    if not (registered and single and volume_digest(blobs.parent / "bundle.json") == old_sha):
        raise ValueError(f"{pack['task']}: bundle has no registered T0329 single-file receipt")
    return False


def delivery_paths(pack, script):
    declared = [path for turn in script["rounds"] for op in turn["operations"]
                if op["tool"] == "declare_delivery" for path in op["outputs"]]
    if declared or pack["provider_source"] != "recorded":
        return declared
    # This recording builds against the unchanged sources in /app/src.
    # The reference solution copies them to /app and declares those copies too.
    if (pack["task"] == "modernize-fortran-build"
            and script["script_sha256"] == "2f5961341e05fb73c80741e5c02466626d9b80f90d7dc48636b867e5c376b34f"):
        return ["/app/Makefile", "/app/output.txt", "/app/test_program"]
    from .reference_plan import INDEX
    return json.loads(INDEX.read_bytes())["deliveries"][pack["task"]]


def logical_replies(script, replay_script_sha256, recorded):
    rounds = script["rounds"]
    registered_recording = (bool(replay_script_sha256) and replay_script_sha256 == script["script_sha256"]
                            and recorded)
    final_tool_reply = False
    logical = []
    for index, row in enumerate(rounds):
        ops = [{k: v for k, v in op.items() if k != "call_id"} for op in row["operations"]]
        complete = any(op["tool"] == "complete" for op in ops)
        if complete and any(op["tool"] not in ("message", "complete") for op in ops):
            raise ValueError("unexpected tool call in the terminal completion reply")
        wire = b"complete" if ops == [{"tool": "complete"}] else canonical(ops)
        last = index == len(rounds) - 1
        if last and not complete:
            final_tool_reply = (registered_recording and row.get("http_status") == 200
                                and any(op["tool"] != "message" for op in ops))
        if ((complete or final_tool_reply) != last or row["ordinal"] != index
                or row["status"] != "complete" or
                any(row.get(k) != v for k, v in round_identity(wire).items())):
            raise ValueError(f"invalid logical reply at round {index}")
        logical.append(ops)
    return logical, final_tool_reply


def native_exit(op, result):
    """Recover the exit checked by an interactive adapter without running its wrapper."""
    from .recorded_tools import EXIT, OUTPUT
    if op["tool"] != "exec_command" or "recorded_session" in op or not isinstance(result, str):
        return None
    # The command's output can itself contain a line resembling an exit header.
    code = EXIT.search(OUTPUT.split(result, maxsplit=1)[0])
    if code and int(code[1]) != 0:
        return dict(code=int(code[1]), command=op["arguments"]["cmd"])
    return None


def participant(pack, blobs, *, job_lifetime_ms=None, terminal_images=False, replay_script_sha256=None,
                session_launcher=(), native_tools=False):
    protocol = declaration(pack["task"])
    script = json.loads((blobs / pack["script"]).read_bytes())
    rounds = script["rounds"]
    outputs = delivery_paths(pack, script)
    if not outputs or len(set(outputs)) != len(outputs):
        raise ValueError("missing or duplicate delivery paths")
    for name in outputs:
        path = PurePosixPath(name)
        if (not path.is_absolute() or len(path.parts) < 3 or "/" + path.parts[1] not in protocol["roots"]
                or ".." in path.parts or str(path) != name):
            raise ValueError(f"invalid delivery path {name}")
    single = len(outputs) == 1 and PurePosixPath(outputs[0]).parent == PurePosixPath("/app")
    output = PurePosixPath(outputs[0]).name if single else ".terminal-bench-submission.json"
    if replay_script_sha256 is None:
        replay_script_sha256 = os.environ.get("AGENT_OS_D77_SCRIPT_SHA256")
    logical, final_tool_reply = logical_replies(script, replay_script_sha256, pack["provider_source"] == "recorded")
    from .offline_install import adapted, commands, environment
    mirror = pack.get("install_mirror", {})
    installs = commands(script)
    if installs and not mirror:
        raise ValueError("需要联网安装：缺少离线来源 " + " | ".join(installs.values()))
    from .recorded_tools import RecordedTools
    recorded_tools = None
    if pack["provider_source"] == "recorded":
        recorded_tools = RecordedTools(script, protocol["workdir"], outputs, job_lifetime_ms,
                                       terminal_images=terminal_images, session_launcher=session_launcher)
    # Keep translated argument dictionaries separate from the bytes that
    # identify the fixed model's original logical response on both arms.
    from copy import deepcopy
    adapter_rounds = []
    for i, row in enumerate(logical):
        calls = []
        rule = mirror.get("rounds", {}).get(str(i))
        for index, original_op in enumerate(row):
            op = deepcopy(original_op)
            if op["tool"] == "message":
                continue
            if native_tools:
                # Keep the recorded command and its exit / preview checks. Never
                # execute the Linux adapters, generated wrappers or offline installers.
                if recorded_tools:
                    from .recorded_tools import rejected
                    # Logical actions omit the wire call id. Only the original
                    # row can associate an action with a pre-spawn rejection.
                    original = script["rounds"][i]["operations"][index]
                    result = recorded_tools.results.get(original.get("call_id"))
                    if rejected(result):
                        # Use the same non-executable event as the original
                        # adapter. Never put the denied command into a job.
                        event = recorded_tools.translate(i, index, op)
                        event["pre_spawn"] = hashlib.sha256(result.encode()).hexdigest()
                        calls.append(event)
                        continue
                    translated = recorded_tools.translate(i, index, op)
                    if op["tool"] == "view_image":
                        header, data = result[0]["image_url"].split(",", 1)
                        op["image"] = dict(format=header.removeprefix("data:image/").removesuffix(";base64").upper(),
                                           sha256=hashlib.sha256(base64.b64decode(data, validate=True)).hexdigest())
                    for key in ("terminal_observation", "shell_preview", "recorded_exit", "recorded_session"):
                        if key in translated:
                            op[key] = translated[key]
                    if "recorded_exit" in op:
                        op["recorded_exit"] = dict(op["recorded_exit"], command=op["arguments"]["cmd"])
                    elif recorded_tools.interactive:
                        expected = native_exit(op, result)
                        if expected:
                            op["recorded_exit"] = expected
                calls.append(op)
                continue
            if op["tool"] == "exec_command" and pack["provider_source"] == "recorded" and pack["task"] == "log-summary":
                # The recording guest exposes BusyBox awk at /early/awk. The
                # CLI replay image has the same applet, without that symlink.
                args = op["arguments"]
                fallback = 'if [[ -z "$(type -P awk)" && -x /usr/bin/busybox ]]; then awk() { /usr/bin/busybox awk "$@"; }; fi\n'
                op = dict(op, arguments=dict(args, cmd=fallback + args["cmd"]))
            if (op["tool"] == "write_file" and pack["provider_source"] == "reference_solution"
                    and pack.get("snapshot_sha256")):
                # A Bash redirection creates a file with the invoking shell's umask
                # and keeps an existing file's mode. The native text writer has
                # different creation semantics. Preserve the single logical write.
                args = op["arguments"]
                cmd = "printf '%s' " + shlex.quote(args["text"]) + " > " + shlex.quote(args["path"])
                op = dict(tool="exec_command", arguments=dict(cmd=cmd))
            if rule and op["tool"] == "exec_command":
                cmd = adapted(op["arguments"]["cmd"], rule, pack["task"])
                op = dict(op, arguments=dict(op["arguments"], cmd=environment(rule, pack["task"])+"\n"+cmd))
            calls.append(recorded_tools.translate(i, index, op) if recorded_tools else op)
        adapter_rounds.append(calls)
    if not any(op["tool"] == "declare_delivery" for op in adapter_rounds[0]):
        adapter_rounds[0].insert(0, dict(tool="declare_delivery", mode="ordinary", outputs=outputs))
    if recorded_tools and pack["task"] == "tree-directory-parser":
        from .recorded_preview import registered_tree_recording, tree_preview
        if registered_tree_recording(pack, script) and "shell_preview" not in adapter_rounds[3][0]:
            call = script["rounds"][3]["operations"][0]
            preview = tree_preview(pack, blobs, call, recorded_tools.results.get(call["call_id"]))
            if preview:
                adapter_rounds[3][0]["shell_preview"] = preview
    if recorded_tools and pack["task"] == "recover-accuracy-log":
        from .recorded_listing import SCRIPT, SNAPSHOT, register_listing
        if script["script_sha256"] == SCRIPT and pack.get("snapshot_sha256") == SNAPSHOT:
            call = script["rounds"][0]["operations"][0]
            register_listing(pack, script, blobs, adapter_rounds[0][1], recorded_tools.results[call["call_id"]])
    if pack["provider_source"] == "reference_solution" and not native_tools:
        from .reference_shell import import_variables, shell_turn
        shell_ops = [(i, j) for i, row in enumerate(adapter_rounds) for j, op in enumerate(row)
                     if op["tool"] == "exec_command" and pack.get("native_steps", {}).get(str(i), {}).get("kind") != "compute"]
        previous = -1
        for n, (i, j) in enumerate(shell_ops):
            op = adapter_rounds[i][j]
            names = dict.fromkeys(out["shell"] for turn in range(previous + 1, i)
                                  for out in pack.get("native_steps", {}).get(str(turn), {}).get("io", {}).get("outputs", [])
                                  if isinstance(out, dict) and "shell" in out)
            previous = i
            command = import_variables(script["script_sha256"], names, op["arguments"]["cmd"])
            command = shell_turn(command, script["script_sha256"], first=n==0, last=n+1==len(shell_ops),
                                 directory=protocol["workdir"])
            if source_file := pack.get("reference_argv0_sha256"):
                path = "/tmp/terminal-bench-" + source_file + ".sh"
                prefix = "BASH_ARGV0=" + shlex.quote(path) + "\n"
                if n == 0:
                    source = (blobs / source_file).read_text()
                    prefix += "printf %s " + shlex.quote(source) + ' > "$0" || exit 1\n'
                command = prefix + command
            if pack.get("tool_volume_sha256"):
                # Linux mounts the same image under its digest, wAgent mounts it at /.
                volume_root = "/opt/tbvolumes/" + pack["tool_volume_sha256"]
                if pack.get("offline_cli"):
                    from .replay_tools import shell_environment
                    if pack.get("replay_budget") and pack["task"] == "count-dataset-tokens":
                        cache = 'export HF_DATASETS_CACHE=/tmp/tb-datasets\n'
                        if n == 0:
                            cache += ('mkdir -p "$HF_DATASETS_CACHE" && '
                                      'cp -R "$tb_volume/opt/d70/hf/datasets/." "$HF_DATASETS_CACHE/" || exit 1\n')
                        command = cache + command
                    command = shell_environment(volume_root, uv_home=pack["task"] == "pandas-sql-query") + command
                else:
                    lib = volume_root + "/lib/x86_64-linux-gnu"
                    command = f'if [ -d "{lib}" ]; then export LD_LIBRARY_PATH="{lib}"; fi\n' + command
                if pack["task"] == "openssl-selfsigned-cert":
                    config = "/opt/d70/etc/openssl.cnf"
                    command = (f'if [ -r "{volume_root}{config}" ]; then export OPENSSL_CONF="{volume_root}{config}"; '
                               f'else export OPENSSL_CONF="{config}"; fi\n') + command
            if pack["task"] in ("distribution-search", "regex-chess", "openssl-selfsigned-cert", "recover-accuracy-log"):
                # The upstream Python images expose this executable under both names.
                command = 'if [[ -z "$(type -P python)" ]]; then python() { /usr/bin/python3 "$@"; }; fi\n' + command
            if pack["task"] == "puzzle-solver":
                # The gateway already sets this. Match it when Linux imports the supplied helper in /app.
                command = "export PYTHONDONTWRITEBYTECODE=1\n" + command
            if pack["task"] == "rare-mineral-allocation":
                # Use the common x86-64 numerical path for the same solver and inputs.
                command = "export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 OPENBLAS_CORETYPE=NEHALEM\n" + command
            if pack.get("numeric_threads") == 1:
                command = "export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 MKL_NUM_THREADS=1\n" + command
            adapter_rounds[i][j] = dict(op, arguments=dict(op["arguments"], cmd=command))
    return dict(task_protocol=protocol, checker_timeout_s=checker_timeout(pack), delivery_paths=outputs,
                file_set=not single, workspace_metadata=workspace_capture(pack, blobs, single),
                tool_volume_sha256=pack["tool_volume_sha256"], adapter_rounds=adapter_rounds, native_steps=pack.get("native_steps", {}),
                task=pack["task"], family="terminal-bench", output=output,
                instruction=(blobs / pack["instruction"]).read_text(),
                files={name: base64.b64encode((blobs / sha).read_bytes()).decode()
                       for name, sha in pack["initial"].items()}, layout=pack["layout"],
                file_plan=dict(version="file-interface-v2", task=pack["task"], rounds=logical,
                               **({"final_tool_reply": True} if final_tool_reply else {}),
                               **({"recorded_ns": pack["recorded_ns"]} if "recorded_ns" in pack else {}),
                               **({"terminal_session": script["terminal_session"]} if "terminal_session" in script else {}),
                               **({"foreground_wait_ms": 1000 * pack["replay_budget"]["foreground_wait_s"]}
                                  if "replay_budget" in pack else {}),
                               sha256=script["script_sha256"],
                               logical_bytes=[r["logical_bytes"] for r in rounds],
                               round_sha256=[r["logical_sha256"] for r in rounds]))


class BundleTask(Task):
    def __init__(self, spec, checker, verifier, packages):
        super().__init__(spec["task"], spec["family"], spec["instruction"], {}, spec["output"], None)
        self.delivery_paths = spec["delivery_paths"]
        self.workspace_roots = spec["task_protocol"]["roots"]
        self.file_set = spec["file_set"]
        self.workspace_metadata = spec.get("workspace_metadata", False)
        self.checker_timeout_s = checker_timeout(spec)
        self.checker = checker
        self.verifier = verifier
        self.packages = packages
        self.layout = spec["layout"]
        self.initial = {k: base64.b64decode(v, validate=True) for k, v in spec["files"].items()}

    def prompt(self, base_url="", delivery="message"):
        if delivery == "files" and self.file_set:
            # The bundle filename belongs to the host-side checker. The worker
            # receives the original task and delivers its files in place.
            return self.instruction
        return super().prompt(base_url, delivery)

    def attachments(self):
        files = [dict(path=path[1:], kind="file", mode=self.layout["files"][path], bytes=list(data))
                 for path, data in sorted(self.initial.items())]
        return files + [dict(path=path[1:], kind="directory", mode=mode)
                        for path, mode in sorted(self.layout["directories"].items())]

    def check_output(self, content, stdout, stderr):
        return self.check_bytes(content.encode(), stdout, stderr)

    def check_bytes(self, content, stdout, stderr):
        with TemporaryDirectory(prefix="m9-bundle-grade-") as tmp:
            root = Path(tmp)
            archive = None
            if self.workspace_metadata or content.lstrip().startswith(b"{"):
                try:
                    envelope = json.loads(content)
                except ValueError:
                    envelope = None
                if isinstance(envelope, dict) and envelope.get("format") == FORMAT:
                    archive = envelope
            if archive is not None:
                initial = {p: (b, self.layout["files"][p]) for p, b in self.initial.items()}
                try:
                    paths = self.delivery_paths
                    if getattr(self, "live_delivery", False) and "published_paths" in archive:
                        paths = archive["published_paths"]
                        if not isinstance(paths, list) or not paths or paths != sorted(set(paths)):
                            raise ValueError("invalid published output paths")
                    restore(root, archive, set(paths), initial, declaration(self.name)["roots"])
                except (ValueError, KeyError, TypeError, OSError) as error:
                    return False, f"invalid delivered workspace: {error}"
            else:
                # Only older captures used a raw file or a v1 file set.
                if self.workspace_metadata or self.name in ("fix-permissions", "processing-pipeline"):
                    return False, "the original checker requires delivered permission metadata"
                write_contents(root, self.initial, self.layout)
                for path, mode in self.layout["files"].items():
                    (root / path[1:]).chmod(mode)
                if self.file_set:
                    members = json.loads(content)
                    if [entry["path"] for entry in members] != sorted(self.delivery_paths):
                        raise ValueError("archived file set differs from declared deliveries")
                    for entry in members:
                        path = root / entry["path"][1:]
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_bytes(base64.b64decode(entry["base64"], validate=True))
                else:
                    (root / "app" / self.output).write_bytes(content)
                for path, mode in sorted(self.layout["directories"].items(), reverse=True):
                    (root / path[1:]).chmod(mode)
            return self.check_workspace(root, stdout, stderr)

    def check_workspace(self, root, stdout, stderr):
        """Execute the pinned original checker on an already restored submission."""
        if self.name == "cancel-async-tasks":
            # The upstream verifier runs its private test driver from /app.
            (root / "app/test.py").write_bytes((self.checker / "test.py").read_bytes())
        args = ["bwrap", "--die-with-parent", "--unshare-all", "--new-session", "--clearenv",
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
                "--ro-bind", str(self.checker), "/tests", "--ro-bind", str(self.verifier), "/verifier",
                "--dir", "/tools", "--symlink", "/usr/bin/python3", "/tools/python",
                "--setenv", "PATH", "/tools:/usr/bin:/bin", "--setenv", "LC_ALL", "C.UTF-8",
                "--setenv", "PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1", "--setenv", "PYTHONDONTWRITEBYTECODE", "1",
                "--setenv", "PYTHONHASHSEED", "17", "--setenv", "OPENBLAS_NUM_THREADS", "1"]
        protocol = declaration(self.name)
        if self.name == "audio-synth-stft-peaks":
            # Its original awk shim execs /usr/bin/awk, which on Debian points outside /usr.
            awk = Path("/usr/bin/awk")
            if awk.is_symlink() and os.readlink(awk) == "/etc/alternatives/awk":
                args += ["--symlink", str(awk.resolve(strict=True)), "/etc/alternatives/awk"]
        for directory in protocol["roots"]:
            args += ["--bind", str(root / directory[1:]), directory]
        search = "/verifier"
        if self.packages:
            args += ["--ro-bind", str(self.packages), "/volume"]
            search += ":/volume/usr/lib/python3.12"
            if (self.packages / "opt/d70/bin").is_dir():
                args += ["--ro-bind", str(self.packages / "opt/d70"), "/opt/d70",
                         "--setenv", "PATH", "/opt/d70/bin:/tools:/usr/bin:/bin"]
            if (self.packages / "lib/x86_64-linux-gnu").is_dir():
                args += ["--setenv", "LD_LIBRARY_PATH", "/volume/lib/x86_64-linux-gnu"]
            if (self.packages / "opt/d70/etc/openssl.cnf").is_file():
                args += ["--setenv", "OPENSSL_CONF", "/volume/opt/d70/etc/openssl.cnf"]
        try:
            proc = subprocess.run([*args, "--setenv", "PYTHONPATH", search, "--chdir", protocol["workdir"],
                                   "/usr/bin/python3", *checker_argv(self.name)[1:]], stdout=stdout, stderr=stderr, timeout=self.checker_timeout_s)
        except subprocess.TimeoutExpired:
            return False, "original checker timed out"
        stdout.seek(0, 2)
        stdout.seek(max(0, stdout.tell()-1200))
        return proc.returncode == 0, stdout.read().decode(errors="replace").strip()[-1000:]


@contextmanager
def checked_task(directory, sha, volume=None, cache=CACHE, *, replay_script_sha256=""):
    pack = validate(directory, sha)
    if (volume_digest(volume) if volume else None) != pack["tool_volume_sha256"]:
        raise ValueError("checker tool volume differs from pinned task volume")
    blobs = directory / "blobs"
    spec = participant(pack, blobs, replay_script_sha256=replay_script_sha256)
    if replay_script_sha256:
        if replay_script_sha256 != spec["file_plan"]["sha256"]:
            raise ValueError("collect-only input differs from its D77 script")
        yield BundleTask(spec, None, None, None), spec
        return
    verifier = cache.resolve() / "verifier"
    if not (verifier / "pytest-8.4.1.dist-info/METADATA").is_file():
        raise ValueError("the pinned pytest 8.4.1 verifier is missing")
    with TemporaryDirectory(prefix="m9-bundle-oracle-") as tmp:
        root = Path(tmp)
        write_contents(root, {k: (blobs / v).read_bytes() for k, v in pack["oracle"].items()}, None)
        packages = None
        if volume:
            packages = root / "volume"
            linux_tree(volume, packages)
        yield BundleTask(spec, root / "tests", verifier, packages), spec
