"""Connect isolated CLI sessions to the shared loopback model-delay proxy."""

from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import shlex
import socket
import sys
from urllib.parse import urlsplit

GUEST_IP = "10.0.2.15"
PROXY_IP = "10.0.2.100"
PROXY_PORT = 39001
FIRST_FIXTURE_PORT = 41000
ROUTES = "model-routes.json"


def proxy_port(address):
    url = urlsplit(address)
    if (url.scheme != "http" or url.hostname != "127.0.0.1" or not url.port or url.username
            or url.password or url.path not in ("", "/") or url.query or url.fragment):
        raise ValueError("expected a loopback model proxy address such as http://127.0.0.1:8100")
    return url.port


@contextmanager
def host_routes(directory, address, clients):
    port = proxy_port(address)
    bridge = shlex.join([sys.executable, "-ISB", str(Path(__file__).with_name("bridge.py")),
                         "--loopback", str(port)]).replace(",", ",,")
    # Keep the chosen host ports reserved until immediately before starting QEMU.
    with ExitStack() as stack:
        ports = []
        for _ in range(clients):
            listener = stack.enter_context(socket.socket())
            listener.bind(("127.0.0.1", 0))
            ports.append(listener.getsockname()[1])
        (directory / ROUTES).write_text(json.dumps(ports))
        spec = ["user", "id=model", "restrict=on",
                f"guestfwd=tcp:{PROXY_IP}:{PROXY_PORT}-cmd:{bridge}"]
        spec += [f"hostfwd=tcp:127.0.0.1:{p}-{GUEST_IP}:{FIRST_FIXTURE_PORT+i}"
                 for i, p in enumerate(ports)]
        yield ["-netdev", ",".join(spec), "-device", "virtio-net-pci,netdev=model"], stack.close


@contextmanager
def connection(replay, sockets, address, lane):
    from baselines.q1_relay import outside, relay

    if not address:
        with replay.serving() as port, outside(sockets, [port]):
            yield port, f"http://127.0.0.1:{port}/v1"
        return
    routes = Path("/m7") / ROUTES
    external = routes.is_file()
    bind = (GUEST_IP, FIRST_FIXTURE_PORT + lane) if external else ("127.0.0.1", 0)
    target = (PROXY_IP, PROXY_PORT) if external else ("127.0.0.1", proxy_port(address))
    port = target[1]
    with replay.serving(bind) as origin, relay(str(sockets / str(port)), target):
        upstream = json.loads(routes.read_text())[lane] if external else origin
        yield port, f"http://127.0.0.1:{port}/upstream/{upstream}/task-{lane}/v1"
