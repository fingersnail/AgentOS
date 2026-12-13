"""Host-side registration for content-addressed Terminal-Bench task inputs."""
import hashlib
import inspect
import json
from pathlib import Path
import shutil

from q1.bundle_task import participant
from q1.file_plan import canonical
from q1.recorded_listing import check_listing, compact_preview, registered_listing
from q1.recorded_preview import check_linux_preview, registered_clock
from q1.recorded_tools import SESSION, ordinary_terminal_command, shell_deadlines
from q1.reference_shell import bash_stdin
from q1.reference_volume import digest as volume_digest, linux_tree
from q1.replay_bundle import validate


# A recorded exec owns its PID view. The CLI and session supervisor stay outside,
# while the command keeps the lane's filesystem, working directory and task UID.
RECORDED_EXEC = ("/ext/bin/recorded-exec",)


def run_session_observer(source, argv, volume_root=None):
    """Run the registered observer in a private child of the active Python interpreter."""
    import os
    import subprocess
    import sys
    import traceback

    archive = os.environ.get("Q593_OBSERVATIONS") or "/measure/recorded-sessions"
    child_env = dict(Q593_OBSERVATIONS=archive, PYTHONDONTWRITEBYTECODE="1")
    if volume_root:
        # Only the supervised command needs the task packages. Inherit the
        # same paths as a regular terminal command without polluting the worker.
        lib = volume_root + "/usr/lib/python3.12"
        shared = volume_root + "/lib/x86_64-linux-gnu"
        child_env["PYTHONPATH"] = lib
        child_env["PATH"] = volume_root + "/opt/d70/bin:" + os.environ["PATH"]
        if os.path.isdir(shared) and (os.path.isdir(lib + "/numpy") or os.path.isfile(shared + "/libgfortran.so.5")):
            previous = os.environ.get("LD_LIBRARY_PATH")
            child_env["LD_LIBRARY_PATH"] = shared + (":" + previous if previous else "")
    if len(os.listdir("/proc/self/task")) > 1:
        # A library in this worker can own native threads and locks across turns.
        program = "import sys\nsys.argv[1:] = " + repr(argv) + "\n" + source
        subprocess.run(["/usr/bin/python3", "-B", "-"], input=program.encode(),
                       env=dict(os.environ, **child_env), check=True)
        return
    sys.stdout.flush()
    sys.stderr.flush()
    pid = os.fork()
    if pid == 0:
        code = 1
        try:
            # A detached job supervisor can outlive this call. It must never
            # retain the CLI control stream or a descriptor from a previous turn.
            os.closerange(3, os.sysconf("SC_OPEN_MAX"))
            os.environ.update(child_env)
            module = {"__name__": "recorded_session"}
            exec(compile(source, "<recorded_session>", "exec"), module)
            module["main"](*argv)
            code = 0
        except BaseException:
            traceback.print_exc()
        finally:
            os._exit(code)
    _, status = os.waitpid(pid, 0)
    code = os.waitstatus_to_exitcode(status)
    if code:
        raise RuntimeError(f"recorded session {argv[0]} exited {code}")


def run_terminal_job(argv, *, input, cwd, lifetime_ms, stdout=None, stderr=None, check=False,
                     recorded_launcher=False):
    """Give the command and its descendants one deadline, independent of CLI polling."""
    import os
    import signal
    import subprocess
    import time

    def terminate(signum, _frame):
        raise SystemExit(128 + signum)

    deadline = time.monotonic() + lifetime_ms / 1000
    previous = signal.signal(signal.SIGTERM, terminate)
    child = None
    try:
        # recorded-exec supervises the payload separately. Its connection must close
        # when the native interpreter terminates its own process group.
        child = subprocess.Popen(argv, cwd=cwd, stdin=subprocess.PIPE, stdout=stdout,
                                 stderr=stderr, start_new_session=not recorded_launcher)
        out, err = child.communicate(input, timeout=max(0, deadline - time.monotonic()))
    except BaseException:
        if child is not None:
            if recorded_launcher:
                child.kill()
            else:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            child.communicate()
        raise
    finally:
        signal.signal(signal.SIGTERM, previous)
    result = subprocess.CompletedProcess(argv, child.returncode, out, err)
    if check:
        result.check_returncode()
    return result


def linux_plan(spec, *, terminal_job_lifetime_ms=None, observe_reference_shells=False, reference_budget=None):
    if terminal_job_lifetime_ms is not None and (
            type(terminal_job_lifetime_ms) is not int or terminal_job_lifetime_ms <= 0):
        raise ValueError("terminal job lifetime must be a positive integer")
    plan = dict(spec["file_plan"])
    if reference_budget is not None:
        plan["reference_shell_budget"] = True
    commands = []
    adapter_waits = {}
    job_lifetimes = {}
    terminal_lifetimes = {}
    recorded_sessions = {}
    checked_previews = {}
    terminal_rounds = []
    volume = spec.get("tool_volume_sha256")
    volume_root = "/opt/tbvolumes/" + volume if volume else None
    adapter_rounds = spec.get("adapter_rounds", plan["rounds"])
    if plan.get("final_tool_reply") is not True:
        adapter_rounds = adapter_rounds[:-1]
    for i, ops in enumerate(adapter_rounds):
        native = spec.get("native_steps", {}).get(str(i), {})
        shells = [op for op in ops if op["tool"] == "exec_command"]
        if reference_budget is not None and len(shells) == 1 and native.get("kind") != "compute":
            # One native Bash call can use exactly the same child cutoff as this signed shell step.
            _, terminal_lifetimes[str(i)] = shell_deadlines(
                shells[0], plan["foreground_wait_ms"], 1000 * reference_budget["total_s"], True)
        if shells and (all(op.get("terminal_observation") for op in shells)
                       or (observe_reference_shells and native.get("kind") != "compute")):
            terminal_rounds.append(i)
        previews = [op["shell_preview"] for op in shells if op.get("shell_preview") and native.get("kind") != "compute"]
        if previews:
            checked_previews[str(i)] = previews[0] if len(previews) == 1 else previews
        statements = ["round_previews = []"] if len(previews) > 1 else []
        for index, op in enumerate(ops):
            tool = op["tool"]
            if tool == "declare_delivery":
                if op.get("outputs") != spec.get("delivery_paths", ["/app/" + spec["output"]]):
                    raise ValueError("unsupported delivery declaration")
                marker = json.dumps(op["outputs"], ensure_ascii=False) if spec.get("file_set") else spec["output"]
                statements.append(f"Path('.declared-output').write_text({marker!r})")
            elif tool == "write_file":
                args = op["arguments"]
                statements.append(f"Path({args['path']!r}).write_bytes({args['text'].encode()!r})")
            elif tool == "exec_command" and native.get("kind") == "compute":
                if "io" not in native and native["output"] not in spec.get("delivery_paths", ["/app/" + spec["output"]]):
                    raise ValueError("native output differs from the registered delivery")
                if volume_root:
                    statements += ["import sys", f"sys.path.insert(0, {volume_root + '/usr/lib/python3.12'!r})"]
                if "io" in native:
                    from q1.replay_bundle import compute_io
                    io = compute_io(native, spec["task"], plan["sha256"])
                    statements.append(f"native_inputs = {{name: Path(path).read_bytes() for name, path in {io['inputs']!r}}}")
                statements.append(native["linux_python"])
                if "io" in native:
                    statements.extend([
                        f"native_outputs = {io['outputs']!r}",
                        "if not isinstance(native_results, (list, tuple)) or len(native_results) != len(native_outputs) "
                        "or not all(isinstance(data, bytes) for data in native_results):\n    raise ValueError('invalid compute results')",
                        "destinations = [Path(item) for item in native_outputs if item != 'stdout']",
                        "if any(p.is_dir() or any(q.is_file() for q in p.parents) for p in destinations):\n"
                        "    raise ValueError('compute output conflicts with the existing file tree')",
                        "import sys\nfor dest, data in zip(native_outputs, native_results):\n"
                        "    if dest == 'stdout':\n        sys.stdout.buffer.write(data)\n        sys.stdout.buffer.flush()\n"
                        "    else:\n        Path(dest).write_bytes(data)",
                    ])
            elif tool == "exec_command":
                preview = op.get("shell_preview")
                cmd = op["arguments"]["cmd"]
                if preview and "recorded_exit" in op:
                    # The verifier needs the original status and bytes, before the CLI success wrapper.
                    cmd = op["recorded_exit"]["command"]
                if "recorded_session" in op:
                    recorded_sessions[f"{i}/{index}"] = op["recorded_session"]
                    # The observer uses only the standard library. Avoid launching
                    # a new Bash and Python process on every observation.
                    if "session_observer_argv" in op and not preview:
                        plan["isolated_terminal_exec"] = True
                        statements.append(inspect.getsource(run_session_observer))
                        statements.append(f"run_session_observer({SESSION.read_text()!r}, "
                                          f"{op['session_observer_argv']!r}, {volume_root!r})")
                        continue
                if "job_lifetime_ms" in op:
                    cmd = 'export Q593_OBSERVATIONS="${Q593_OBSERVATIONS:-/measure/recorded-sessions}"\n' + cmd
                if volume_root:
                    lib = volume_root + "/usr/lib/python3.12"
                    tools = volume_root + "/opt/d70/bin"
                    shared = volume_root + "/lib/x86_64-linux-gnu"
                    cmd = (f'export PYTHONPATH={lib} PATH={tools}:$PATH\n'
                           f'if [[ -d "{shared}" && ( -d "{lib}/numpy" || -f "{shared}/libgfortran.so.5" ) ]]; then\n'
                           f'  export LD_LIBRARY_PATH="{shared}${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"\n'
                           'fi\n' + cmd)
                # The gateway suppresses bytecode writes when a recorded shell imports from the workspace.
                cmd = "export PYTHONDONTWRITEBYTECODE=1\n" + cmd
                statements.append("import subprocess")
                # Open/poll helpers must survive individual observations. Only the
                # child they supervise enters its command namespace at open.
                launcher = RECORDED_EXEC if ordinary_terminal_command(op) else ()
                if launcher or "recorded_session" in op:
                    plan["isolated_terminal_exec"] = True
                argv = [*launcher, "/bin/bash", "-s"]
                arguments = f"{argv!r},input={bash_stdin(cmd).encode()!r},cwd='/app'"
                if terminal_job_lifetime_ms is not None and ordinary_terminal_command(op):
                    if str(i) not in terminal_lifetimes:
                        statements.append(inspect.getsource(run_terminal_job))
                        terminal_lifetimes[str(i)] = terminal_job_lifetime_ms
                    run = f"run_terminal_job({arguments},lifetime_ms={terminal_job_lifetime_ms},recorded_launcher=True"
                else:
                    run = f"subprocess.run({arguments}"
                if preview:
                    if "listing" not in preview:
                        if ("clock" in preview and not registered_clock(plan.get("task"), plan.get("sha256"), i, index,
                                                                        op["arguments"], spec.get("delivery_paths", ()))):
                            raise ValueError("unregistered clock preview")
                        verifier = inspect.getsource(check_linux_preview)
                        check = f"check_linux_preview(result.stdout, result.returncode, {preview!r}, time.time())"
                    else:
                        if not registered_listing(plan.get("task"), plan.get("sha256"), i, index,
                                                  op["arguments"], preview):
                            raise ValueError("unregistered log listing")
                        verifier = inspect.getsource(check_listing)
                        check = f"check_listing(result.stdout, result.returncode, {compact_preview(preview)!r})"
                    statements.extend([verifier, f"result = {run},stdout=subprocess.PIPE,stderr=subprocess.STDOUT)",
                                       "with os.fdopen(os.dup(1), 'wb') as stream: stream.write(result.stdout)",
                                       "shell_preview = " + check])
                    if len(previews) > 1:
                        statements.append(f"round_previews.append(dict(index={index}, **shell_preview))")
                else:
                    statements.append(run + ",check=True)")
            else:
                raise ValueError("unsupported logical tool: " + tool)
        # Linux wraps this round's sequential guest operations in one CLI call.
        # Each recorded poll already carries its own wait and wrapper allowance.
        wait = sum(op.get("adapter_wait_ms", 0) for op in ops)
        lifetimes = {op["job_lifetime_ms"] for op in ops if "job_lifetime_ms" in op}
        if lifetimes:
            lifetime, = lifetimes
            job_lifetimes[str(i)] = lifetime
        if wait:
            adapter_waits[str(i)] = wait
        commands.append("\n".join(statements))
    if recorded_sessions:
        plan["recorded_sessions"] = recorded_sessions
    if job_lifetimes:
        plan["job_lifetime_ms"] = job_lifetimes
    if terminal_lifetimes:
        plan["terminal_job_lifetime_ms"] = terminal_lifetimes
    if adapter_waits:
        plan["adapter_wait_ms"] = adapter_waits
    if checked_previews:
        plan["checked_previews"] = checked_previews
    if terminal_rounds:
        plan["terminal_observations"] = terminal_rounds
    plan["linux"] = commands
    return plan


SYNC_SHELL = Path(__file__).resolve().parents[2] / "tests/fixtures/codex-sync-shell.json"


def select_sync_shell(plan, name):
    script = plan.get("sha256")
    recorded = json.loads(SYNC_SHELL.with_name("codex-recorded-sync-shell.json").read_bytes()).get(script)
    if recorded is not None:
        if (recorded["task"] != name or plan.get("terminal_session") or not plan.get("adapter_wait_ms")
                or plan.get("foreground_wait_ms", 30_000) != recorded["foreground_ms"]):
            raise ValueError(f"{name}: recorded synchronous shell registration does not match")
        foreground = recorded["foreground_ms"]
        # Pin this recording's rule independently of later registrations.
        receipt = hashlib.sha256(canonical({script: recorded})).hexdigest()
    else:
        entry = json.loads(SYNC_SHELL.read_bytes())["tasks"].get(name)
        if not entry or plan.get("terminal_session") or plan.get("foreground_wait_ms") != entry["foreground_ms"]:
            raise ValueError(f"{name}: synchronous shell requires the registered noninteractive task and foreground budget")
        foreground = entry["foreground_ms"]
        receipt = fingerprint(SYNC_SHELL)
    for turn, lifetime in plan.get("terminal_job_lifetime_ms", {}).items():
        if lifetime > max(foreground, plan.get("adapter_wait_ms", {}).get(turn, 0)):
            raise ValueError(f"{name}: Q566 synchronous shell cannot retain a job past its registered foreground budget")
    if recorded is not None:
        plan["codex_sync_wait_ms"] = foreground
    plan["codex_sync_shell"] = True
    return receipt


def register(folder, requested, volumes, *, sync_shell=False, job_lifetime_ms=None, separate_shell_deadlines=False):
    if separate_shell_deadlines and job_lifetime_ms is None:
        raise ValueError("separate shell deadlines require a registered job lifetime")
    locations = {volume_digest(v): str(v.resolve()) for v in volumes}
    entries, plans = {}, {}
    for directory, sha in requested:
        source = Path(directory)
        pack = validate(source, sha)
        name = pack["task"]
        if name in entries:
            raise ValueError("duplicate task bundle: " + name)
        required = pack["tool_volume_sha256"]
        if required is not None and required not in locations:
            raise ValueError("missing pinned tool volume for " + name)
        spec = participant(pack, source / "blobs", job_lifetime_ms=job_lifetime_ms,
                           terminal_images=separate_shell_deadlines, session_launcher=RECORDED_EXEC)
        observe_reference_shells = separate_shell_deadlines and pack["provider_source"] == "reference_solution"
        reference_budget = None
        if observe_reference_shells and not spec["file_plan"].get("terminal_session"):
            reference_budget = pack.get("replay_budget")
        plans[name] = linux_plan(spec, terminal_job_lifetime_ms=job_lifetime_ms if separate_shell_deadlines else None,
                                 observe_reference_shells=observe_reference_shells, reference_budget=reference_budget)
        target = folder / "bundles" / sha
        (target / "blobs").mkdir(parents=True)
        for checksum in pack["blobs"]:
            shutil.copyfile(source / "blobs" / checksum, target / "blobs" / checksum)
            (target / "blobs" / checksum).chmod(0o444)
        shutil.copyfile(source / "bundle.json", target / "bundle.json")
        (target / "bundle.json").chmod(0o444)
        validate(target, sha)
        entries[name] = dict(sha256=sha, volume=locations.get(required), source=pack["provider_source"],
                             workspace_metadata=spec["workspace_metadata"])
        if observe_reference_shells and (plans[name].get("terminal_observations") or reference_budget is not None):
            # The guest reopens this index. Older registrations retain their original foreground behavior.
            entries[name]["observe_reference_shells"] = True
        if reference_budget is not None:
            entries[name]["reference_shell_budget"] = True
        if plans[name].get("job_lifetime_ms"):
            entries[name]["job_lifetime_ms"] = job_lifetime_ms
        if plans[name].get("terminal_job_lifetime_ms"):
            entries[name]["terminal_job_lifetime_ms"] = job_lifetime_ms
            if any(op["tool"] == "view_image" for row in plans[name]["rounds"] for op in row):
                entries[name]["terminal_images"] = True
        if sync_shell:
            entries[name]["sync_shell_sha256"] = select_sync_shell(plans[name], name)
    index = folder / "bundle-index.json"
    index.write_bytes(canonical(entries))
    return entries, plans


def read_index(index, *, mirror_dir=None, volumes_dir=None):
    entries = json.loads(index.read_bytes())
    tasks = {}
    for name, entry in entries.items():
        sha = entry["sha256"]
        if len(sha) != 64 or any(ch not in "0123456789abcdef" for ch in sha):
            raise ValueError("invalid bundle digest in series")
        source = index.parent / "bundles" / sha
        pack = validate(source, sha)
        if pack["task"] != name or pack["provider_source"] != entry["source"]:
            raise ValueError("bundle task or provider differs from registration")
        if volumes_dir is not None and pack["tool_volume_sha256"]:
            volume = Path(entry["volume"])
            if volume_digest(volume) != pack["tool_volume_sha256"]:
                raise ValueError(f"{name}: registered participant tool volume changed")
            destination = volumes_dir / pack["tool_volume_sha256"]
            if not destination.exists():
                linux_tree(volume, destination)
        # Earlier timed registrations used a single foreground wait for images.
        spec = participant(pack, source / "blobs", job_lifetime_ms=entry.get("job_lifetime_ms"),
                           terminal_images=entry.get("terminal_images", False), session_launcher=RECORDED_EXEC)
        observe_reference_shells = entry.get("observe_reference_shells", False)
        if type(observe_reference_shells) is not bool or (observe_reference_shells and entry["source"] != "reference_solution"):
            raise ValueError("reference shell observations require a reference solution")
        reference_budget = None
        if entry.get("reference_shell_budget"):
            if not observe_reference_shells or "replay_budget" not in pack or spec["file_plan"].get("terminal_session"):
                raise ValueError("fixed reference shell limits require a signed noninteractive reference budget")
            reference_budget = pack["replay_budget"]
        spec["file_plan"] = linux_plan(spec, terminal_job_lifetime_ms=entry.get("terminal_job_lifetime_ms"),
                                       observe_reference_shells=observe_reference_shells, reference_budget=reference_budget)
        if "sync_shell_sha256" in entry:
            if entry["sync_shell_sha256"] != select_sync_shell(spec["file_plan"], name):
                raise ValueError(f"{name}: synchronous shell registration changed")
        if mirror_dir is not None and pack.get("install_mirror"):
            from q1.offline_install import materialize
            materialize(pack["install_mirror"], source/"blobs", mirror_dir/name)
        tasks[name] = spec
    return tasks


def fingerprint(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def captured(path, *, providers=False):
    files = [path / "guest/environment.json", path / "guest/host-qemu.json",
             *sorted((path / "guest/raw").glob("*.json")),
             *sorted((path / "guest/cells").glob("*/delay.jsonl")),
             *sorted((path / "guest/cells").glob("*/client-controls.jsonl")),
             *sorted((path / "guest/cells").glob("*/dsh-toolchain.json")),
             *sorted((path / "guest/cells").glob("*/*/*/recorded-sessions/*.json"))]
    if providers:
        files.extend(sorted((path / "guest/cells").glob("*/provider.json")))
    return {str(p.relative_to(path)): fingerprint(p) for p in files if p.is_file()}
