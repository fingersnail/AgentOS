"""Synchronous QMP session for a local guest's private Unix monitor."""
import json
import socket


class Monitor:
    """Take ownership of a connected socket, or connect to a Unix socket path."""

    def __init__(self, address, timeout=8, on_event=None):
        self.on_event = on_event
        self.sock = address if isinstance(address, socket.socket) else socket.socket(socket.AF_UNIX)
        self.stream = None
        try:
            if self.sock is not address:
                self.sock.settimeout(timeout)
                self.sock.connect(str(address))
            self.stream = self.sock.makefile("rwb")
            if "QMP" not in self._read():
                raise ValueError("missing QMP greeting")
            self.call("qmp_capabilities")
        except BaseException:
            self.close()
            raise

    def _read(self):
        line = self.stream.readline()
        if not line:
            raise EOFError("QMP socket closed")
        return json.loads(line)

    def call(self, name, **arguments):
        self.stream.write(json.dumps({"execute": name, "arguments": arguments}).encode() + b"\n")
        self.stream.flush()
        while True:
            message = self._read()
            if "return" in message:
                return message["return"]
            if "error" in message:
                raise RuntimeError(f"QMP {name}: {message['error']}")
            if "event" in message and self.on_event is not None:
                self.on_event(message)

    def vcpu_threads(self):
        rows = sorted(self.call("query-cpus-fast"), key=lambda row: row["cpu-index"])
        return [row["thread-id"] for row in rows]

    def close(self):
        if self.stream is not None:
            self.stream.close()
        self.sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
