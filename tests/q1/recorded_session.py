"""Observe one real process through the registered E1 foreground waits and input."""
import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import zlib


def publish(path, value):
    temp = path.with_suffix(".new")
    temp.write_text(json.dumps(value))
    temp.replace(path)


def send_group(child, sig):
    try:
        os.killpg(child.pid, sig)
    except ProcessLookupError:
        return False
    return True


def wait_for_exit(job, child, deadline):
    sent_kill = False
    try:
        publish(job / "started", time.monotonic_ns())
        request = job / "interrupt"
        while child.poll() is None:
            if deadline and time.monotonic_ns() >= deadline:
                # The supervisor can be descheduled after poll. Even a
                # successful killpg can race an already waitable leader.
                if child.poll() is None:
                    sent_kill = send_group(child, signal.SIGKILL)
                    child.wait()
                break
            if request.exists():
                ordinal = json.loads(request.read_bytes())
                if send_group(child, signal.SIGINT):
                    publish(job / "delivered", ordinal)
                request.unlink()
            time.sleep(0.025)
    finally:
        # The command owns a new session. A failed leader or supervisor
        # must not leave helpers holding the output or workspace open.
        if not sent_kill and child.returncode != 0:
            send_group(child, signal.SIGKILL)
    return sent_kill and child.returncode == -signal.SIGKILL


def keep(job, argv, deadline):
    os.setsid()
    with open(os.devnull, "rb") as stdin, (job / "output").open("wb") as output:
        for number, stream in enumerate((stdin, output, output)):
            os.dup2(stream.fileno(), number)
        with subprocess.Popen(argv, stdin=stdin, stdout=output,
                              stderr=output, start_new_session=True) as child:
            expired = wait_for_exit(job, child, deadline)
            code = child.returncode
            publish(job / "exit", dict(state="timed_out" if expired else "exited",
                                        exit_observed_ns=time.monotonic_ns(), returncode=code,
                                        exit_code=code if code >= 0 else 128 - code,
                                        total_bytes=os.fstat(output.fileno()).st_size))


def start_supervisor(job, argv, registration):
    # The child inherits its parent's locked open description. Its last close
    # also releases the lock after an exit that cannot publish a result.
    with (job / "supervisor").open("xb") as holder:
        fcntl.flock(holder, fcntl.LOCK_EX)
        publish(job / "registration", registration)
        pid = os.fork()
        if pid:
            return pid
        try:
            keep(job, argv, registration["deadline_ns"])
        except BaseException as exc:
            try:
                publish(job / "error", type(exc).__name__)
            finally:
                os._exit(1)
        os._exit(0)


def supervisor_ended(job):
    try:
        with (job / "supervisor").open("rb") as holder:
            fcntl.flock(holder, fcntl.LOCK_SH | fcntl.LOCK_NB)
    except (FileNotFoundError, BlockingIOError):
        # Older registrations have no owner marker. A live owner holds the lock.
        return False
    return True


def observe(job, wait_ms, ordinal, operation, interrupt, expected, readonly):
    begin = time.monotonic_ns()
    wait_until = begin + wait_ms * 1_000_000
    registration = json.loads((job / "registration").read_bytes())
    deadline = registration["deadline_ns"]
    status, error = job / "exit", job / "error"
    if interrupt and not status.exists():
        publish(job / "interrupt", ordinal)
    next_owner_check = begin
    while not status.exists() and not error.exists():
        now = time.monotonic_ns()
        if now >= next_owner_check:
            if supervisor_ended(job):
                # The owner may have sealed the result between the probes.
                if status.exists() or error.exists():
                    break
                raise RuntimeError("recorded supervisor exited without publishing the process result")
            next_owner_check = now + 1_000_000_000
        if deadline and now > deadline + 5_000_000_000:
            raise RuntimeError("recorded supervisor did not publish a terminal result after job expiry")
        if now >= wait_until and expected in (None, "running") and (job / "started").is_file():
            break
        time.sleep(min(0.025, (wait_until - now) / 1e9) if now < wait_until else 0.025)
    if error.exists():
        raise RuntimeError("recorded process could not run: " + json.loads(error.read_bytes()))
    started = json.loads((job / "started").read_bytes())
    cursor = job / "offset"
    offset = int(cursor.read_text()) if cursor.exists() else 0
    terminal = json.loads(status.read_bytes()) if status.exists() else None
    with (job / "output").open("rb") as output:
        output.seek(offset)
        content = output.read(terminal["total_bytes"] - offset if terminal else -1)
        next_offset = output.tell()
    publish(cursor, next_offset)
    interrupted = interrupt and (job / "delivered").exists() and json.loads((job / "delivered").read_bytes()) == ordinal
    result = dict(registration, ordinal=ordinal, operation=operation, started_ns=started, wait_ms=wait_ms, observe_start_ns=begin,
                  observed_ns=time.monotonic_ns(), state="running", exit_code=None,
                  offset=offset, next_offset=next_offset, output_bytes=len(content),
                  output_sha256=hashlib.sha256(content).hexdigest(),
                  output_zlib_base64=base64.b64encode(zlib.compress(content)).decode(),
                  interrupted=interrupted)
    if terminal:
        result.update(terminal)
        result["early_exit"] = expected == "running" and terminal["state"] == "exited"
    if directory := os.environ.get("Q593_OBSERVATIONS"):
        archive = Path(directory)
        archive.mkdir(exist_ok=True)
        with (archive / f"{registration['session']}-{ordinal}-{operation}.json").open("x") as output:
            json.dump(result, output)
    print("Q593 " + json.dumps(result), flush=True)
    if interrupt and not interrupted:
        raise ValueError("recorded Ctrl-C was not delivered to its live process")
    if result["state"] == "timed_out":
        raise ValueError("recorded job expired")
    if expected == "running" and terminal and not readonly:
        raise ValueError("early exit before a registered live process operation")
    if expected not in (None, "running") and result["exit_code"] != int(expected):
        raise ValueError(f"recorded process exited {result['exit_code']}, expected {expected}")


def main(action, script, session, ordinal, operation, wait, workdir, limit, readonly, *args):
    if len(script) != 64 or any(c not in "0123456789abcdef" for c in script) or int(session) <= 0:
        raise ValueError("invalid registered session identity")
    os.chdir(workdir)
    workspace = os.stat(".")
    # Linux lanes own separate workspaces. A gateway worker has its own file view.
    namespace = f"{os.getuid()}-{workspace.st_dev}-{workspace.st_ino}-{script}-{int(session)}"
    job = Path("/tmp") / ("e1-session-" + namespace)
    if action == "open":
        expected = "running"
        command, *launcher = args
        job.mkdir(mode=0o700)
        submitted = time.monotonic_ns()
        deadline = submitted + int(limit) * 1_000_000 if int(limit) else None
        start_supervisor(job, [*launcher, "/bin/bash", "-c", command], dict(script=script, session=int(session),
                                            submitted_ns=submitted, deadline_ns=deadline))
    elif action in ("poll", "interrupt") and len(args) <= 1 and job.is_dir():
        expected = args[0] if args else None
    else:
        raise ValueError("no such recorded session operation")
    observe(job, int(wait), int(ordinal), int(operation), action == "interrupt", expected, bool(int(readonly)))


if __name__ == "__main__":
    main(*sys.argv[1:])
