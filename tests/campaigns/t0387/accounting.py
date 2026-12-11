"""Add a dedicated cgroup around the existing wait4-accounted CLI tree."""
from contextlib import contextmanager
import os
from pathlib import Path
import socket
import threading

from campaigns.t0385 import coverage


@contextmanager
def meter(sockets, directory):
    parent = Path("/proc/self/cgroup").read_text().split("::", 1)[1].strip().lstrip("/")
    group = Path("/sys/fs/cgroup") / parent / f"e3-cli-{os.getpid()}"
    group.mkdir()
    target = directory / "cgroup.json"
    try:
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(sockets / "coverage.sock"))
            listener.listen(1)
            listener.settimeout(90)
            observer = threading.Thread(target=coverage.observe, args=(listener, group, target), daemon=True)
            observer.start()
            yield
            observer.join(5)
            if observer.is_alive() or not target.is_file():
                raise RuntimeError("missing E3 CLI cgroup receipt")
    finally:
        group.rmdir()
