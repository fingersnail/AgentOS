#!/usr/bin/env python3
"""Serve a local model port over TLS or run the kernel's streaming proxy test."""
import argparse
import contextlib
import json
from pathlib import Path
import re
import secrets
import signal
import subprocess
import sys
import tempfile
import threading

sys.dont_write_bytecode = True
from tls_fixture import fixture, local_settings, write_config
from tls_guest import boot
from tls_relay import proxy

ROOT = Path(__file__).resolve().parents[1]


@contextlib.contextmanager
def mock_model(directory):
    script = directory / "model.json"
    script.write_text(json.dumps([{"text": ["hello ", "tls"], "delay_ms": 45,
                                  "usage": {"prompt_tokens": 4, "completion_tokens": 2}}]))
    proc = subprocess.Popen(["node", str(ROOT / "tests/mock-model.mjs"), str(script), "--port", "0"],
                            stdout=subprocess.PIPE, text=True)
    try:
        ready = re.fullmatch(r"mock model listening at http://127\.0\.0\.1:(\d+)/v1/chat/completions\n", proc.stdout.readline())
        if not ready:
            raise RuntimeError("mock model did not open its listener")
        yield int(ready[1])
    finally:
        proc.terminate()
        proc.wait(timeout=5)
        proc.stdout.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    serve = sub.add_parser("serve", help="forward to an existing HTTP service on loopback")
    serve.add_argument("--upstream-port", type=int, required=True)
    serve.add_argument("--listen-port", type=int, default=0)
    serve.add_argument("--config-out", type=Path, required=True, help="new private configuration outside the repository")
    serve.add_argument("--model-name", default="mock")
    check = sub.add_parser("check", help="start tests/mock-model.mjs and run the QEMU tls-proxy scenario")
    check.add_argument("--kernel", type=Path)
    check.add_argument("--accel", choices=["auto", "kvm", "tcg"], default="auto")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
        directory = Path(directory)
        endpoints = stack.enter_context(fixture(directory))
        if args.action == "check":
            upstream = stack.enter_context(mock_model(directory))
            port = stack.enter_context(proxy(endpoints.server_context, upstream))
            name = "mock"
        else:
            if not 0 < args.upstream_port < 65536 or not 0 <= args.listen_port < 65536:
                parser.error("ports must be in range")
            if args.config_out.resolve().is_relative_to(ROOT):
                parser.error("choose a configuration file outside the repository")
            if not args.model_name or not args.model_name.isprintable():
                parser.error("model name must be printable")
            port = stack.enter_context(proxy(endpoints.server_context, args.upstream_port, args.listen_port))
            name = args.model_name
        sentinel = secrets.token_urlsafe(32)
        settings = local_settings(endpoints, sentinel)
        settings.update(TLS_PROXY_PORT=port, MODEL_BASE_URL=f"https://10.0.2.2:{port}/v1", MODEL_NAME=name)
        if args.action == "check":
            boot(args, "tls-proxy", settings, ["tls-proxy: status=200 deltas=2 total_tokens=6 done=true"], sentinel)
        else:
            write_config(args.config_out, settings)
            stop = threading.Event()
            signal.signal(signal.SIGTERM, lambda *_: stop.set())
            print(f"tls-proxy: listening=127.0.0.1:{port} upstream=127.0.0.1:{args.upstream_port}", flush=True)
            try:
                stop.wait()
            except KeyboardInterrupt:
                pass


if __name__ == "__main__":
    main()
