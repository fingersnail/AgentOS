from contextlib import contextmanager
from copy import copy
from http.server import BaseHTTPRequestHandler
from q1.tcp import ThreadingHTTPServer
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
import time

from .row_archive import checkpoint_pack, read_rows
from .boot_snapshot import boot_mechanisms
from .tasks import check
from .grading import assess, delivery_failure


@contextmanager
def fixture_service(fixtures):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            name = self.path.removeprefix("/")
            if name not in fixtures:
                self.send_error(404)
                return
            body = json.dumps(fixtures[name], sort_keys=True).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()


def request(task, index, port, guest):
    host = "10.0.2.2" if guest else "127.0.0.1"
    return dict(id=index, prompt=f"任务 {index}（{task.name}）\n" + task.prompt(f"http://{host}:{port}"))


def reply_content(text):
    lines = text.strip().splitlines()
    if len(lines) >= 2 and lines[0].startswith("```") and lines[-1] == "```":
        return "\n".join(lines[1:-1])
    return text


def qemu_account(directory, account_dir, env=None):
    env = dict(env or {})
    if not account_dir:
        return env, None
    account_dir = Path(account_dir).resolve()
    account_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    (directory/"qemu-system-x86_64").symlink_to(Path(__file__).with_name("account.py").resolve())
    search_path = env.get("PATH", os.environ["PATH"])
    emulator = shutil.which("qemu-system-x86_64", path=search_path)
    if not emulator:
        raise FileNotFoundError("qemu-system-x86_64")
    env.update(PATH=str(directory)+os.pathsep+search_path, Q1_EMULATOR=emulator,
               Q1_USAGE=str(account_dir/"usage.json"))
    if "Q1_NATIVE_LAUNCH" in env:
        env["Q1_NATIVE_EMULATOR"] = emulator
        env["Q1_EMULATOR"] = str(Path(__file__).with_name("native_launch.py").resolve())
    return env, str(account_dir/"qemu-host.json")


def file_batch_inputs(tasks, model_stops):
    attachment_sets = []
    by_task = {}
    inputs = []
    for i, task in enumerate(tasks):
        identity = id(task)
        if identity not in by_task:
            by_task[identity] = len(attachment_sets)
            attachments = (task.attachments() if hasattr(task, "attachments") else
                           [dict(path="app/" + path, bytes=list(data.encode("utf-8")))
                            for path, data in sorted(task.files.items())])
            attachment_sets.append(attachments)
        inputs.append(dict(
            id=i, prompt=f"任务 {i}（{task.name}）\n" + task.prompt(delivery="files"),
            attachment_set=by_task[identity], delivery_path="app/"+task.output,
            model_stops=str(model_stops) if model_stops is not None else None,
            workspace_metadata=getattr(task, "workspace_metadata", False),
            workspace_roots=[path[1:] for path in getattr(task, "workspace_roots", ("/app", "/data"))],
            delivery_paths=[p[1:] for p in task.delivery_paths]
            if getattr(task, "file_set", False) or getattr(task, "workspace_metadata", False) else None))
    return dict(tasks=inputs, attachment_sets=attachment_sets)


def guest_batch(tasks, port, config, env=None, timeout_s=None, account_dir=None, kernel=None, public_outputs=None,
                answer_dir=None, fixed=False, drain_url=None, file_delivery=False, boot_files=None, collect_only=False,
                model_stops=None, on_guest_exit=None, on_batch_error=None, guest_vcpus=8, guest_memory_mib=4096):
    if collect_only and (not file_delivery or public_outputs is None):
        raise ValueError("deferred checks require archived gateway files")
    if file_delivery:
        batch = file_batch_inputs(tasks, model_stops)
    else:
        batch = dict(tasks=[request(t, i, port, True) for i, t in enumerate(tasks)])
    timeout = timeout_s or max(t.timeout_s for t in tasks)
    with TemporaryDirectory(prefix="q1-guest-") as folder:
        directory = Path(folder)
        spec = directory / "request.json"
        env, host_stats = qemu_account(directory, account_dir, env)
        progress = public_outputs or directory/"partial.json"
        spec.write_text(json.dumps(dict(**batch, timeout_s=timeout, config=str(config), file_delivery=file_delivery,
                                        guest_vcpus=guest_vcpus, guest_memory_mib=guest_memory_mib,
                                        env=env, host_stats=host_stats, drain_url=drain_url, boot_files=boot_files,
                                        kernel=str(kernel) if kernel else None,
                                        public_outputs=str(progress.resolve()))), encoding="utf-8")
        final = directory / "final.json"
        errors = directory / "stderr.log"
        with checkpoint_pack(progress) as pack:
            try:
                with final.open("wb") as stdout, errors.open("w+b") as stderr:
                    result = subprocess.run(["node", str(Path(__file__).with_name("guest.mjs")), str(spec)],
                                            stdout=stdout, stderr=stderr, timeout=timeout+15,
                                            env={**os.environ, "Q1_ARCHIVE_TMPDIR": str(directory),
                                                 "Q1_CHECKPOINT_PACK": str(pack.resolve())})
                    failure = ""
                    if result.returncode:
                        stderr.seek(max(0, stderr.tell() - 2048))
                        failure = stderr.read().decode(errors="replace").strip()[-500:] or f"gateway exited {result.returncode}"
            except subprocess.TimeoutExpired:
                failure = "gateway timed out"
            finally:
                if on_guest_exit is not None:
                    on_guest_exit()
        if failure and env.get("Q1_SESSION_CLOCK"):
            # Node normally records the VM stop. A killed observer only has its host exit boundary.
            clock = Path(env["Q1_SESSION_CLOCK"])
            observed = time.monotonic_ns()
            if not any(line.startswith("-1 stopped ") for line in clock.read_text().splitlines()):
                with clock.open("a") as stream:
                    stream.write(f"-1 host_exit {observed}\n")
        if failure:
            if on_batch_error is not None:
                on_batch_error(failure)
            if not progress.is_file():
                raise RuntimeError(failure)
        effective = boot_mechanisms(progress) if failure else None
        if answer_dir is None and account_dir is not None:
            answer_dir = Path(account_dir).parent/"answers"
        rows = []
        for i, (task, row) in enumerate(zip(tasks, read_rows(progress if failure else final), strict=True)):
            if row["id"] != i:
                raise ValueError("gateway result identities differ from submitted tasks")
            if failure:
                if effective is not None and row.get("effective") is None:
                    row["effective"] = effective
                if on_batch_error is None or (row.get("elapsed_ns") is None and not row.get("observer_finished")):
                    row["gateway_error"] = failure
            answer = reply_content(row["reply"]) if isinstance(row.get("reply"),str) else None
            if file_delivery:
                artifact = row.get("file")
                answer = base64.b64decode(artifact.pop("base64"), validate=True) if artifact else None
                if artifact and (artifact["path"] != "app/"+task.output or artifact["bytes"] != len(answer)
                                 or artifact["sha256"] != hashlib.sha256(answer).hexdigest()):
                    raise ValueError("exported task file does not match its manifest")
                if model_stops is not None and getattr(task, "workspace_metadata", False):
                    task = copy(task)
                    task.live_delivery = True
            if collect_only:
                row["answer_sha256"] = hashlib.sha256(answer).hexdigest() if answer is not None else None
            elif answer_dir is not None:
                row.update(assess(task,answer,answer_dir/f"{row['id']:04d}-{task.name}",fixed=fixed))
            else:
                row["passed"],row["reason"] = check(task,answer.decode() if isinstance(answer,bytes) else answer)
            if answer is None and (cause := delivery_failure(row)):
                row["reason"] = cause
            row["task"] = task.name
            rows.append(row)
        return rows
