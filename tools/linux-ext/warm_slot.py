"""A preloaded Python image in a networkless bubblewrap slot. Each lease gets a fresh fork."""
import asyncio
import contextlib
import ctypes
import json
import os
from pathlib import Path
import resource
import shutil
import signal
import socket
import subprocess
import tempfile
import time

from mcp import serve
from terminal_tasks import volume_mounts, workspace_mounts, workspace_paths


def reap_session():
    # The template is PID 1 in this slot. Orphans from a tool stay in its PID namespace.
    while True:
        for child in Path("/proc/self/task/1/children").read_text().split():
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(child), signal.SIGKILL)
        try:
            os.waitpid(-1, 0)
        except ChildProcessError:
            return


def template():
    if os.getpid() != 1:
        raise RuntimeError("the template requires its own PID namespace")
    if ctypes.CDLL(None).prctl(4, 0, 0, 0, 0):  # PR_SET_DUMPABLE for the control process
        raise OSError("could not protect template descriptors")
    control = socket.socket(fileno=0)
    control.send(b"ready")
    active = False
    while True:
        msg, fds, _, _ = socket.recv_fds(control, 64, 1)
        if not msg:
            return
        if msg in (b"off", b"on") and len(fds) == 1 and not active:
            listener = socket.socket(fileno=fds[0])
            if os.fork() == 0:
                try:
                    control.close()
                    os.sched_setscheduler(0, 7 if msg == b"on" else 0, os.sched_param(0))
                    with listener, listener.accept()[0] as stream:
                        os.dup2(stream.fileno(), 0)
                        os.dup2(stream.fileno(), 1)
                        asyncio.run(serve("/work", "/stats.jsonl", warm_python=True))
                finally:
                    os._exit(0)
            listener.close()
            active = True
            control.send(b"leased")
        elif msg == b"release" and active and not fds:
            reap_session()
            active = False
            usage = resource.getrusage(resource.RUSAGE_CHILDREN)
            control.send(json.dumps(dict(children_cpu_ns=round((usage.ru_utime + usage.ru_stime)*1e9))).encode())
        else:
            raise ValueError("invalid slot control message")


def idle_services(slots):
    def sample():
        pids = [slot.proc.pid for slot in slots]
        rss = ticks = processes = 0
        while pids:
            pid = pids.pop()
            path = Path("/proc") / str(pid)
            stat = (path/"stat").read_text().rsplit(")", 1)[1].split()
            ticks += int(stat[11]) + int(stat[12])
            rss += int(stat[21]) * os.sysconf("SC_PAGE_SIZE")
            processes += 1
            pids.extend(map(int, (path/f"task/{pid}/children").read_text().split()))
        return ticks, rss, processes

    start = time.monotonic_ns()
    first, rss, _ = sample()
    time.sleep(1)
    last, end_rss, processes = sample()
    return dict(slots=len(slots), processes=processes, rss_bytes=max(rss, end_rss),
                idle_cpu_ns=(last-first)*1_000_000_000//os.sysconf("SC_CLK_TCK"),
                idle_wall_ns=time.monotonic_ns()-start,
                startup_ns=[s.ready_ns-s.started_ns for s in slots])


class WarmSlot:
    def __init__(self, *, workspace_roots=None, volume_digest=None):
        self.volume_digest = volume_digest
        self.workspace_roots = workspace_roots
        self.resources = contextlib.ExitStack()
        try:
            root = Path(self.resources.enter_context(tempfile.TemporaryDirectory(prefix="m7-slot-")))
            self.work, self.scratch, self.stats = root/"work", root/"tmp", root/"steps"
            self.measure = root / "measure"
            self.data = root / "data"
            roots = workspace_paths(workspace_roots, self.work, self.data) if workspace_roots is not None else {}
            # The guest's temporary directory is tmpfs. Keep POSIX semaphores
            # private to the lease without making the device tree writable.
            shm = root / "shm"
            self.directories = {self.work, self.scratch, self.measure, shm, *roots.values()}
            for directory in self.directories:
                directory.mkdir()
            self.stats.touch(mode=0o600)
            self.control, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            self.resources.callback(self.control.close)
            self.control.settimeout(30)
            cmd = ["bwrap", "--unshare-all", "--new-session", "--die-with-parent", "--as-pid-1",
                   "--clearenv", "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                   "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                   "--proc", "/proc", "--dev", "/dev", "--bind", str(shm), "/dev/shm", "--remount-ro", "/dev",
                   "--ro-bind", str(Path(__file__).resolve().parent), "/ext",
                   *(["--ro-bind", "/m7/mirror", "/opt/tbmirror"] if Path("/m7/mirror").is_dir() else []),
                   *volume_mounts(volume_digest),
                   *(workspace_mounts(roots) if workspace_roots is not None else []),
                   "--bind", str(self.work), "/work", "--bind", str(self.scratch), "/tmp",
                   "--bind", str(self.measure), "/measure",
                   "--bind", str(self.stats), "/stats.jsonl", "--remount-ro", "/", "--chdir", "/work",
                   "--setenv", "HOME", "/tmp", "--setenv", "PATH", "/usr/bin:/bin",
                   "--setenv", "LANG", "C.UTF-8", "/usr/bin/python3", "-Bu", "/ext/warm_slot.py"]
            self.started_ns = time.monotonic_ns()
            with child:
                self.proc = subprocess.Popen(cmd, stdin=child, stdout=subprocess.DEVNULL)
            self.resources.callback(self.stop)
            if self.control.recv(128) != b"ready":
                raise RuntimeError("interpreter template did not become ready")
            self.ready_ns = time.monotonic_ns()
            self.cpu_ns = 0
        except BaseException:
            self.resources.close()
            raise

    def stop(self):
        self.control.close()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()

    def close(self):
        self.resources.close()

    def clear(self):
        # The previous lease has been reaped, including background jobs and open descriptors.
        for directory in self.directories:
            for path in directory.iterdir():
                if path.is_dir() and not path.is_symlink():
                    shutil.rmtree(path)
                else:
                    path.unlink()
        self.stats.write_bytes(b"")

    def save_recorded_sessions(self, out):
        # The warm interpreter uses its own mount namespace for the whole lease.
        saved = self.measure / "recorded-sessions"
        if saved.is_dir():
            if saved.is_symlink() or any(p.is_symlink() or not p.is_file() for p in saved.iterdir()):
                raise ValueError("invalid recorded session files")
            shutil.copytree(saved, out / "recorded-sessions")

    @contextlib.contextmanager
    def lease(self, listener, policy):
        socket.send_fds(self.control, [policy.encode()], [listener.fileno()])
        if self.control.recv(128) != b"leased":
            raise RuntimeError("failed to isolate interpreter session")
        counters = {}
        try:
            yield counters
        finally:
            self.control.send(b"release")
            total = json.loads(self.control.recv(512))["children_cpu_ns"]
            counters["worker_cpu_ns"] = total - self.cpu_ns
            self.cpu_ns = total


if __name__ == "__main__":
    template()
