"""Capture safe boot milestones and the emulator's exit independently of the scenario checker."""
import json
import os
from pathlib import Path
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
        for thread in self.threads:
            thread.join(timeout=1)
        if self.keep or rc != 33 or signal_sent:
            self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
            event = self.shutdown or {}
            data = dict(exit_code=rc if rc is not None and rc >= 0 else None,
                        signal=-rc if rc is not None and rc < 0 else None,
                        launcher_signal=signal_sent or None, last_serial_marker=self.marker,
                        shutdown_reason=event.get("reason"),
                        guest_shutdown=event.get("guest", True if rc in (33, 35) else None))
            self.path.write_text(json.dumps(data) + "\n")
            print(f"qemu-exit {self.path}", file=sys.stderr, flush=True)
