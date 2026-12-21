"""Capture safe boot milestones and the emulator's exit independently of the scenario checker."""
import json
import os
from pathlib import Path
import re
import sys
import threading
import time

# Configured guests can print private data. Only persist fixed protocol labels.
MARKERS = {b"connections-established", b"connections-ready", b"connections-result",
           b"agent-os", b"scenario", b"boot", b"panic", b"agent-os panic"}


class ExitRecord:
    def __init__(self, scenario):
        target = os.environ.get("AGENT_OS_DIAGNOSTICS")
        self.directory = Path(target or Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "qemu-exit")
        self.keep = bool(target) or scenario == "bench-connections"
        self.path = self.directory / f"{scenario}-{time.time_ns()}-{os.getpid()}.json"
        self.marker = None
        self.shutdown = None
        self.threads = []
        self.failure = None
        self.session = os.environ.get("AGENT_OS_BOOT_ID")
        self.fd = None
        if self.session:
            if not re.fullmatch("[0-9a-f]{32}", self.session):
                raise ValueError("invalid boot session")
            # The host owns creation. Append one small record per transition,
            # never a command, a QMP message, a path or guest output.
            self.fd = os.open(os.environ["AGENT_OS_BOOT_TRACE"], os.O_APPEND | os.O_WRONLY | os.O_NOFOLLOW)
            self.event("launcher-start", pid=os.getpid())

    def event(self, event, **fields):
        if self.fd is None:
            return
        row = dict(session=self.session, source="launcher", ns=str(time.monotonic_ns()), event=event, **fields)
        try:
            os.write(self.fd, (json.dumps(row, separators=(",", ":")) + "\n").encode("ascii"))
        except OSError:
            # A failed sink must never prevent reaping a process. The host
            # checks for a complete journal independently of the exit code.
            os.close(self.fd)
            self.fd = None

    def fail(self, phase, kind, **fields):
        if self.failure is None:
            self.failure = dict(phase=phase, kind=kind, **fields)
            self.event("failure", **self.failure)

    def exception(self, phase, error):
        # Even an exception message can contain a complete private QMP reply.
        kind = next((label for cls, label in (
            (TimeoutError, "timeout"), (EOFError, "eof"), (ConnectionError, "connection"),
            (PermissionError, "permission"), (OSError, "os-error"), (ValueError, "invalid"),
            (RuntimeError, "rejected")) if isinstance(error, cls)), "unknown")
        self.fail(phase, kind, errno=error.errno if isinstance(error, OSError) else None)

    def observe(self, action, stream):
        def run():
            with stream:
                action(stream)
        thread = threading.Thread(target=run, daemon=True)
        self.threads.append(thread)
        thread.start()

    def serial(self, source):
        prefix = bytearray()
        forwarded = True
        while chunk := os.read(source.fileno(), 65536):
            if forwarded:
                try:
                    sys.stdout.buffer.write(chunk)
                    sys.stdout.buffer.flush()
                except BrokenPipeError:
                    forwarded = False
            lines = chunk.split(b"\n")
            for index, line in enumerate(lines):
                prefix.extend(line[:max(0, 64 - len(prefix))])
                if index < len(lines) - 1:
                    label = bytes(prefix).partition(b":")[0].strip()
                    if label in MARKERS:
                        self.marker = label.decode("ascii")
                    prefix.clear()

    def events(self, source):
        try:
            for line in source:
                msg = json.loads(line)
                if msg.get("event") == "SHUTDOWN":
                    self.shutdown = msg["data"]
        except (ConnectionError, OSError):
            pass

    def finish(self, rc, signal_sent):
        if self.fd is not None:
            self.event("emulator-exit", status=rc, signal_source="unknown" if rc is not None and rc < 0 else None)
            if self.fd is not None:
                os.close(self.fd)
                self.fd = None
        for thread in self.threads:
            thread.join(timeout=1)
        if self.keep or rc != 33 or signal_sent or self.failure:
            self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
            event = self.shutdown or {}
            data = dict(exit_code=rc if rc is not None and rc >= 0 else None,
                        signal=-rc if rc is not None and rc < 0 else None,
                        launcher_signal=signal_sent or None, last_serial_marker=self.marker,
                        shutdown_reason=event.get("reason"),
                        guest_shutdown=event.get("guest", True if rc in (33, 35) else None))
            if self.session:
                data["session"] = self.session
            if self.failure:
                data["first_failure"] = self.failure
            self.path.write_text(json.dumps(data) + "\n")
            print(f"qemu-exit {self.path}", file=sys.stderr, flush=True)
