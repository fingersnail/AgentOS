"""Launch the mapped CLI and its recorded shells as siblings inside one offline lane."""
import contextlib
import json
import os
import select
import signal
import socket
import socketserver
import subprocess
import sys
import threading

SOCKET = "/run/m7-recorded-exec.sock"
TASK_USR = "/run/m7-task-usr"
TASK = ["/usr/bin/bwrap", "--unshare-user", "--uid", "0", "--gid", "0", "--unshare-pid",
        "--die-with-parent", "--bind", "/", "/", "--dev-bind", "/dev", "/dev", "--proc", "/proc",
        "--bind", TASK_USR, "/usr", "--tmpfs", TASK_USR]
SIGNALS = {b"i": signal.SIGINT, b"t": signal.SIGTERM, b"h": signal.SIGHUP}


def kill_group(pid, sig):
    with contextlib.suppress(ProcessLookupError):
        os.killpg(pid, sig)


class Shell(socketserver.BaseRequestHandler):
    def handle(self):
        peer = self.request
        with contextlib.ExitStack() as resources:
            header, fds, flags, _ = socket.recv_fds(peer, 1, 4)
            for fd in fds:
                resources.callback(os.close, fd)
            if header != b"F" or len(fds) != 4 or flags & socket.MSG_CTRUNC:
                return
            # Keep shell setup and the caller's descriptors inside this lane. The
            # workload receives its own procfs and cannot contact the launcher.
            with os.fdopen(fds[3], "rb", closefd=False) as request:
                argv, cwd, env = json.load(request)
            if not (argv == ["/bin/bash", "-s"] or len(argv) == 3 and argv[:2] == ["/bin/bash", "-c"]):
                return
            # Pass the recorded environment to the payload. Keep it out of the
            # launcher's environment and its visible command line in procfs.
            options = ["--ro-bind", "/dev/null", SOCKET, "--chdir", cwd, "--clearenv"]
            for key, value in env.items():
                options.extend(("--setenv", key, value))
            with os.fdopen(os.memfd_create("recorded-shell"), "w+b") as config:
                config.write(b"\0".join(map(os.fsencode, options)) + b"\0")
                config.seek(0)
                child = subprocess.Popen([*TASK, "--args", str(config.fileno()), "--", *argv],
                                         pass_fds=(config.fileno(),), stdin=fds[0], stdout=fds[1],
                                         stderr=fds[2], start_new_session=True)
            try:
                child_fd = os.pidfd_open(child.pid)
                resources.callback(os.close, child_fd)
                while True:
                    ready, _, _ = select.select([peer, child_fd], [], [])
                    if child_fd in ready:
                        peer.sendall(str(child.wait()).encode() + b"\n")
                        return
                    sig = SIGNALS.get(peer.recv(1))
                    if sig is None:  # The native tool exited, timed out or lost its client.
                        return
                    kill_group(child.pid, sig)
            finally:
                if child.poll() is None:
                    kill_group(child.pid, signal.SIGKILL)
                    child.wait()


class LaneServer(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True


def run_lane(argv):
    # This outer process has the fixture UID. Each child gets the registered
    # UID 0 from bubblewrap, without giving namespace setup rights to the CLI.
    with LaneServer(SOCKET, Shell) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return subprocess.call([*TASK, "--", *argv])


def run_shell(argv):
    with socket.socket(socket.AF_UNIX) as peer:
        peer.connect(SOCKET)
        previous = signal.pthread_sigmask(signal.SIG_BLOCK, SIGNALS.values())
        try:
            for token, sig in SIGNALS.items():
                signal.signal(sig, lambda _sig, _frame, byte=token: peer.sendall(byte))
            with os.fdopen(os.memfd_create("recorded-request"), "w+") as request:
                json.dump([argv, os.getcwd(), dict(os.environ)], request)
                request.seek(0)
                socket.send_fds(peer, [b"F"], [0, 1, 2, request.fileno()])
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)
        with peer.makefile("rb") as reply:
            status = reply.readline()
            if not status:
                raise RuntimeError("recorded shell launcher closed before reporting its exit")
            return int(status)


if __name__ == "__main__":
    action, *command = sys.argv[1:]
    rc = {"lane": run_lane, "shell": run_shell}[action](command)
    if rc < 0:
        sig = -rc
        if sig not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(sig, signal.SIG_DFL)
        os.kill(os.getpid(), sig)
    sys.exit(rc)
