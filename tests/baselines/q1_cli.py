"""Execute one installed Codex or Claude Code CLI in an isolated Linux workspace."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time

from .q1_relay import outside
from q1.grading import assess
from q1.tasks import read_output
from q1.workloads import reply_content, request


def codex_flags(model, endpoint):
    return ["exec", "--json", "--ephemeral", "--skip-git-repo-check", "--sandbox", "workspace-write",
            "-m", model, "-c", 'model_provider="q1"',
            "-c", 'model_providers.q1.name="Q1 recorder"', "-c", f'model_providers.q1.base_url="{endpoint}"',
            "-c", 'model_providers.q1.wire_api="responses"', "-c", 'model_providers.q1.env_key="Q1_LOCAL_KEY"',
            "-c", "analytics.enabled=false", "-"]


def command(cli, model, endpoint):
    resolved = shutil.which(os.environ.get("M7_EXEC_"+cli.upper(), cli))
    binary = Path(resolved or "").resolve()
    if not resolved or not shutil.which("bwrap"):
        raise FileNotFoundError(f"{cli} and bwrap are required")
    mounts = []
    if binary.suffix == ".js" and cli == "codex":
        package = binary.parent.parent
        mounts += ["--ro-bind", str(package), "/cli/package", "--ro-bind", shutil.which("node"), "/cli/node"]
        executable = ["/cli/node", "/cli/package/" + str(binary.relative_to(package))]
    else:
        mounts += ["--ro-bind", str(binary), "/cli/" + cli]
        executable = ["/cli/" + cli]
    if cli == "codex":
        flags = codex_flags(model, endpoint)
        env = {"Q1_LOCAL_KEY": "local-fixture"}
    elif cli == "claude":
        flags = ["--print", "--bare", "--restricted", "--no-session-persistence", "--strict-mcp-config",
                 "--permission-mode", "dontAsk", "--tools", "Read,Write,Edit,Bash", "--allowedTools",
                 "Read,Write,Edit,Bash", "--model", model, "--output-format", "json"]
        env = {"ANTHROPIC_BASE_URL": endpoint.removesuffix("/v1"), "ANTHROPIC_API_KEY": "local-fixture",
               "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"}
    else:
        raise ValueError("unknown CLI " + cli)
    return mounts, executable + flags, env


def final_text(cli, out):
    if cli == "dsh":
        final, = [e for e in map(json.loads, out.splitlines()) if e.get("type") == "final"]
        if not isinstance(final.get("text"), str) or (final.get("reason") or {}).get("kind") != "completed":
            raise ValueError(f"dsh failed to complete: {final.get('reason')}")
        return final["text"]
    if cli == "claude":
        data = json.loads(out)
        if data.get("is_error") or not isinstance(data.get("result"), str):
            raise ValueError("Claude Code did not report a final answer")
        return data["result"]
    answer = None
    for line in out.splitlines():
        event = json.loads(line)
        item = event.get("item", {})
        if event.get("type") == "item.completed" and item.get("type") == "agent_message":
            answer = item.get("text")
    if not isinstance(answer, str):
        raise ValueError("Codex did not report a final answer")
    return answer


def namespace(work, sockets, directory, mounts, *, trace_lanes=False):
    here = Path(__file__).resolve().parent
    home = str(Path.home())
    lane_env = []
    if trace_lanes and "Q1_LANE_NOFILE" in os.environ:
        lane_env = ["--setenv", "Q1_LANE_NOFILE", os.environ["Q1_LANE_NOFILE"]]
    return ["bwrap", "--die-with-parent", "--unshare-all", "--new-session", "--clearenv",
            "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib64", "/lib64", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
            "--dir", home, "--setenv", "HOME", home, "--setenv", "PATH", "/cli:/usr/bin:/bin", *lane_env,
            "--setenv", "LANG", "C.UTF-8", "--bind", str(work), "/work", "--chdir", "/work",
            "--ro-bind", str(sockets), "/relay", "--bind", str(directory.resolve()), "/measure",
            "--ro-bind", str(here/"q1_relay.py"), "/driver/relay.py",
            "--ro-bind", str(here.parent/"q1"/"account.py"), "/driver/account.py",
            "--ro-bind", str(here.parents[1]/"tools/linux-ext/process_account.py"), "/ext/process_account.py", *mounts]


def execute(cli, task, index, fixture_port, proxy, directory, timeout=None, delivery="message", trace_steps=False, sample_wait=False, fixed=False, cli_nofile=None):
    directory = Path(directory)
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    mounts, argv, env = command(cli, proxy.model, f"http://127.0.0.1:{proxy.port}/task-{index}/v1")
    ports = [proxy.port, fixture_port]
    here = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="q1-linux-") as tmp:
        root = Path(tmp)
        work, sockets = root/"work", root/"sockets"
        work.mkdir()
        sockets.mkdir()
        args = namespace(work, sockets, directory, mounts)
        if os.environ.get("M7_INTERPRETER_MODE") == "on":
            ext = here.parents[1]/"tools/linux-ext"
            stats = Path(os.environ["M7_INTERPRETER_STATS"]).resolve(strict=True)
            args += ["--ro-bind",str(ext),"/ext","--bind",str(stats),"/measure/interpreter.jsonl",
                     "--setenv","M7_INTERPRETER_MODE","on","--setenv","M7_INTERPRETER_STATS","/measure/interpreter.jsonl",
                     "--setenv","M7_EXEC_"+cli.upper(),argv[1] if argv[0]=="/cli/node" else argv[0]]
            argv = ["python3","/ext/client.py",cli,*argv[2 if argv[0]=="/cli/node" else 1:]]
        if sample_wait:
            args += ["--setenv", "Q1_WAIT_SAMPLE", "1"]
        for k, v in env.items():
            args += ["--setenv", k, v]
        measured = ["python3", "-B", "/driver/account.py", "/measure/usage.json", *argv]
        if trace_steps:
            measured = ["strace", "-ff", "-qq", "-ttt", "-T", "-s", "0", "-e", "trace=execve,openat,read,close",
                        "-o", "/measure/step", *measured]
        args += ["python3", "-B", "/driver/relay.py"]
        if cli_nofile is not None:
            args += ["--nofile", str(cli_nofile)]
        args += [",".join(map(str, ports)), *measured]
        prompt = request(task, index, fixture_port, False)["prompt"]
        if delivery == "files":
            task.materialize(work)
            prompt = task.prompt(f"http://127.0.0.1:{fixture_port}", "files")
        with outside(sockets, ports):
            started = time.monotonic_ns()
            proc = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, start_new_session=True)
            try:
                out, err = proc.communicate(prompt, timeout=timeout or task.timeout_s)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.communicate()
                raise TimeoutError(f"{cli} task {task.name} timed out")
        elapsed = time.monotonic_ns()-started
        if proc.returncode:
            raise RuntimeError(f"{cli} exited {proc.returncode}: {err.strip()[-280:] or out.strip()[-280:]}")
        reply = final_text(cli, out)
        content = read_output(task, work, binary=True) if delivery == "files" else reply_content(reply)
        grade = assess(task,content,directory.parent/"answers"/f"{index:04d}-{task.name}",fixed=fixed)
        usage = json.loads((directory/"usage.json").read_text())
        return dict(id=index, task=task.name, **grade, reply=reply, elapsed_ns=elapsed, start_ns=started, end_ns=started+elapsed, completed=True, usage=usage)
