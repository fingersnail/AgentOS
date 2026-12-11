"""Create the timestamped listener and build its Linux recvmsg binding."""
from functools import cache
import os
from pathlib import Path
import shutil
import socket
import subprocess
from tempfile import TemporaryDirectory


@cache
def receiver_module():
    build = TemporaryDirectory(prefix="q1-recvmsg-")
    node = Path(shutil.which("node")).resolve()
    includes = (node.parent.parent/"include/node", Path("/usr/include/node"))
    include = next((p for p in includes if (p/"node_api.h").is_file()), None)
    if include is None:
        raise RuntimeError("fixed gateway needs Node C headers in the Node prefix or /usr/include/node")
    module = Path(build.name)/"fixed_rx.node"
    subprocess.run([os.getenv("CC", "cc"), "-std=gnu11", "-O2", "-Wall", "-Wextra", "-fPIC", "-shared",
                    "-I", str(include), str(Path(__file__).with_name("fixed_rx.c")), "-o", str(module)], check=True)
    return build, module


def listen(port, backlog=256):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        sock.setsockopt(socket.SOL_SOCKET, getattr(socket, "SO_TIMESTAMPNS", 35), 1)
        sock.bind(("127.0.0.1", port))
        sock.listen(backlog)
        sock.setblocking(False)
        return sock
    except BaseException:
        sock.close()
        raise
