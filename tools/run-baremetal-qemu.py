#!/usr/bin/env python3
"""Exercise a diagnostics ESP on q35, with QMP guest-shutdown evidence."""
import argparse
import contextlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading


@contextlib.contextmanager
def http_peer():
    requests = []

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            requests.append((self.path, json.loads(body)))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    with HTTPServer(("127.0.0.1", 18081), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield requests
        finally:
            server.shutdown()
            thread.join()


def disk_arguments(kind, disk):
    with disk.open("xb") as f:
        f.truncate(16 << 20)
        f.write(b"wAgent DMA test!")
    args = ["-drive", f"if=none,id=test,file={disk},format=raw,cache=writeback"]
    if kind == "nvme":
        return args + ["-device", "nvme,drive=test,serial=SCRATCH,mdts=10"]
    return args + ["-device", "ich9-ahci,id=hba", "-device", "ide-hd,bus=hba.0,drive=test"]


def check_disk(disk):
    with disk.open("rb") as f:
        if f.read(16) != b"wAgent DMA test!":
            raise ValueError("scratch marker changed")
        f.seek(1024)
        for page in range(768):
            expected = bytes((i + page) & 255 for i in range(256)) * 16
            if f.read(4096) != expected:
                raise ValueError(f"host readback mismatch at page {page}")


def run(args, directory):
    serial = directory / "serial.log"
    scratch = directory / "scratch.raw"
    variables = directory / "vars.fd"
    shutil.copyfile(args.ovmf_vars, variables)
    storage = args.device in ("ahci", "nvme")
    nic = args.device in ("e1000e", "igb")
    scenario = args.scenario or ("physical-block" if storage else "tcp-client" if nic else "smp")
    command = [args.qemu, "-machine", f"q35,accel={args.accel}",
               "-cpu", "host" if args.accel == "kvm" else "max", "-m", "512", "-smp", "4",
               "-nodefaults", "-display", "none", "-serial", f"file:{serial}", "-qmp", "stdio",
               "-drive", f"if=pflash,unit=0,file={args.ovmf_code},format=raw,readonly=on",
               "-drive", f"if=pflash,unit=1,file={variables},format=raw",
               "-device", "qemu-xhci,id=xhci",
               "-drive", f"if=none,id=esp,file={args.image},format=raw,readonly=on",
               "-device", "usb-storage,bus=xhci.0,drive=esp,bootindex=1"]
    if storage:
        command += disk_arguments(args.device, scratch)
    if nic:
        command += ["-netdev", "user,id=lan", "-device", f"{args.device},netdev=lan"]
    context = http_peer() if scenario == "tcp-client" else contextlib.nullcontext()
    with context as requests, subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                               text=True) as vm:
        try:
            # Keep stdio open after negotiation. Closing the QMP character
            # device before S5 would lose the reason for process exit.
            vm.stdin.write('{"execute":"qmp_capabilities"}\n')
            vm.stdin.flush()
            vm.wait(timeout=args.timeout)
            messages = [json.loads(line) for line in vm.stdout]
        except BaseException:
            vm.kill()
            vm.wait()
            raise
        finally:
            if serial.is_file():
                print(serial.read_text(errors="replace")[-1800:], flush=True)
        shutdown = [m.get("data", {}) for m in messages if m.get("event") == "SHUTDOWN"]
        if vm.returncode or not any(m.get("reason") == "guest-shutdown" for m in shutdown):
            raise RuntimeError(f"QEMU exit {vm.returncode}, shutdown {shutdown}")
        lines = serial.read_text(errors="replace").splitlines()
        if f"{scenario}: ok" not in lines:
            raise RuntimeError(f"missing {scenario} completion")
        if scenario == "smp":
            for cpu in range(4):
                if f"smp: wake from=0 run={cpu}" not in lines:
                    raise RuntimeError(f"missing wake on logical CPU {cpu}")
        if scenario == "boot-files":
            for name, path in args.expect_file:
                body = Path(path).read_bytes()
                fingerprint = hashlib.sha256(body).hexdigest()
                if f"boot-files: name={name} len={len(body)} sha256={fingerprint}" not in lines:
                    raise RuntimeError(f"guest file differs from {name}")
            if f"boot-files: count={len(args.expect_file)}" not in lines:
                raise RuntimeError("unexpected ESP boot file count")
        if args.device == "nvme" and not any(line.startswith("physical-block: completion interrupts=")
                                              and int(line.rsplit("=", 1)[1]) > 0 for line in lines):
            raise RuntimeError("NVMe completed without a recorded interrupt")
        if storage:
            check_disk(scratch)
        if requests is not None and not any(path == "/v1/chat/completions" and body.get("model") == "mock"
                                            for path, body in requests):
            raise RuntimeError("host did not receive the expected HTTP request")
    print(f"{args.device}/{args.accel}: {scenario} verified, guest-shutdown")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--image", required=True, type=Path)
    p.add_argument("--device", required=True, choices=("smp", "nvme", "ahci", "e1000e", "igb"))
    p.add_argument("--scenario", choices=("arp", "tcp-client", "boot", "smp", "physical-block", "boot-files"))
    p.add_argument("--accel", choices=("kvm", "tcg"), default="kvm")
    p.add_argument("--ovmf-code", type=Path, default="/usr/share/OVMF/OVMF_CODE_4M.fd")
    p.add_argument("--ovmf-vars", type=Path, default="/usr/share/OVMF/OVMF_VARS_4M.fd")
    p.add_argument("--qemu", default=os.environ.get("QEMU_BIN", "qemu-system-x86_64"))
    p.add_argument("--expect-file", nargs=2, action="append", default=[], metavar=("NAME", "PATH"),
                   help="compare the boot-files guest fingerprint to this host file")
    p.add_argument("--timeout", type=int, default=60)
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix="wagent-baremetal-") as tmp:
        run(args, Path(tmp))


if __name__ == "__main__":
    main()
