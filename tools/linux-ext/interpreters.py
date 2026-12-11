"""One session owns two lazy interpreters. Each foreground request has a private output pipe."""
import asyncio
import contextlib
import ctypes
import json
import os
import shlex
import signal
import socket
import sys
import tempfile
import time
import traceback

LIMIT = 64 * 1024


def python_worker():
    scope = {"__name__": "__main__"}
    # Code and command input are distinct. input() observes EOF just as in noninteractive Bash.
    with os.fdopen(os.dup(0)) as requests, os.fdopen(os.dup(1), "w", buffering=1) as replies:
        with open(os.devnull, "rb") as empty:
            os.dup2(empty.fileno(), 0)
        for line in requests:
            request = json.loads(line)
            with open(request["pipe"], "wb", buffering=0) as out:
                os.dup2(out.fileno(), 1)
                os.dup2(out.fileno(), 2)
                rc = 0
                try:
                    exec(compile(request["code"], "<session>", "exec"), scope)
                except SystemExit as err:
                    rc = err.code if isinstance(err.code, int) else int(err.code is not None)
                except BaseException:
                    traceback.print_exc()
                    rc = 1
                finally:
                    sys.stdout.flush()
                    sys.stderr.flush()
                    with open(os.devnull, "wb") as sink:
                        os.dup2(sink.fileno(), 1)
                        os.dup2(sink.fileno(), 2)
            print(rc, file=replies)


class ForkedPython:
    """The slot is single threaded when it forks a pristine task interpreter."""

    @classmethod
    async def start(cls, cwd):
        parent, child = socket.socketpair()
        pid = os.fork()
        if pid == 0:
            try:
                os.setsid()
                os.chdir(cwd)
                os.dup2(child.fileno(), 0)
                os.dup2(child.fileno(), 1)
                os.closerange(3, os.sysconf("SC_OPEN_MAX"))
                signal.signal(signal.SIGINT, signal.default_int_handler)
                python_worker()
            finally:
                os._exit(0)
        child.close()
        proc = cls()
        proc.pid = pid
        proc.stdout, proc.stdin = await asyncio.open_connection(sock=parent)
        proc.returncode = None
        return proc

    async def wait(self):
        if self.returncode is None:
            fd = os.pidfd_open(self.pid)
            loop = asyncio.get_running_loop()
            ready = loop.create_future()
            def exited():
                loop.remove_reader(fd)
                ready.set_result(None)
            loop.add_reader(fd, exited)
            try:
                await ready
                self.returncode = os.waitstatus_to_exitcode(os.waitpid(self.pid, 0)[1])
            finally:
                loop.remove_reader(fd)
                os.close(fd)
        return self.returncode


class Interpreter:
    def __init__(self, language, cwd, stats=None, warm_python=False):
        self.language, self.cwd, self.stats = language, cwd, stats
        self.warm_python = warm_python
        self.lock = asyncio.Lock()
        self.proc = None

    async def start(self):
        # The session server owns orphaned grandchildren when a command and its
        # interpreter are killed together. Reap only this worker's process group.
        if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
            raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
        if self.warm_python and self.language == "python":
            self.proc = await ForkedPython.start(self.cwd)
            return
        argv = (["/bin/bash", "--noprofile", "--norc"] if self.language == "shell" else
                [sys.executable, "-u", __file__, "--worker"])
        self.proc = await asyncio.create_subprocess_exec(
            *argv, cwd=self.cwd, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL, start_new_session=True)

    async def close(self):
        proc, self.proc = self.proc, None
        if proc:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            proc.stdin.close()
            await proc.wait()
            while True:
                try:
                    child, _ = os.waitpid(-proc.pid, os.WNOHANG)
                except ChildProcessError:
                    break
                if not child:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGKILL)
                    await asyncio.sleep(0.005)

    async def execute(self, code, timeout=30, *, receipt=None):
        async with self.lock:
            begin = time.monotonic_ns()
            if not self.proc:
                await self.start()
            pid = self.proc.pid
            with tempfile.TemporaryDirectory(prefix="ext-step-") as tmp:
                pipe = os.path.join(tmp, "output")
                os.mkfifo(pipe, 0o600)
                fd = os.open(pipe, os.O_RDWR | os.O_NONBLOCK)
                buf = bytearray()
                total = 0

                def drain():
                    nonlocal total
                    # Give the dispatch loop a turn even for a continuous producer.
                    for _ in range(32):
                        try:
                            chunk = os.read(fd, 65536)
                        except BlockingIOError:
                            return
                        if not chunk:
                            return
                        total += len(chunk)
                        buf.extend(chunk[:max(0, LIMIT - len(buf))])

                loop = asyncio.get_running_loop()
                loop.add_reader(fd, drain)
                reason, rc = "interpreter_exit", None
                try:
                    if self.language == "shell":
                        cmd = ("{ builtin eval " + shlex.quote(code) + " </dev/null; } >" +
                               shlex.quote(pipe) + " 2>&1\nbuiltin printf '%d\\n' \"$?\"\n")
                    else:
                        cmd = json.dumps(dict(code=code, pipe=pipe)) + "\n"
                    async with asyncio.timeout(timeout):
                        self.proc.stdin.write(cmd.encode())
                        await self.proc.stdin.drain()
                        response = await self.proc.stdout.readline()
                        if response:
                            rc = int(response)
                            reason = "exit"
                        else:
                            rc = await self.proc.wait()
                            await self.close()
                except TimeoutError:
                    await self.close()
                    reason, rc = "timeout", 124
                except asyncio.CancelledError:
                    await self.close()
                    reason, rc = "cancelled", 130
                    raise
                except (BrokenPipeError, ConnectionResetError, ValueError):
                    await self.close()
                    reason, rc = "interpreter_exit", 1
                finally:
                    loop.remove_reader(fd)
                    drain()
                    os.close(fd)
                    elapsed = time.monotonic_ns() - begin
                    if self.stats:
                        with open(self.stats, "a", encoding="utf-8") as log:
                            print(json.dumps(dict(language=self.language, worker=pid, reason=reason, exit_code=rc,
                                                  timeout_s=timeout, started_ns=begin, duration_ns=elapsed,
                                                  bytes=total, **(receipt or {}))), file=log)
            return dict(output=buf.decode(errors="replace"), exit_code=rc, reason=reason,
                        truncated=total > LIMIT, bytes=total, duration_ns=elapsed)


if __name__ == "__main__":
    python_worker()
