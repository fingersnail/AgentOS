"""Build one static Linux acceptance input in the specified output directory."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys

HERE = Path(__file__).resolve().parent


def skip(reason):
    print(reason, file=sys.stderr)
    raise SystemExit(77)


def tool(name):
    path = shutil.which(name)
    if not path:
        skip("missing host tool " + name)
    return path


def build(kind, directory):
    directory.mkdir(parents=True, exist_ok=True)
    # BusyBox also dispatches by basename when inspecting the fixture on the host.
    image = directory / ("busybox" if kind == "linux-busybox" else kind)
    if kind == "linux-hello":
        obj = directory / "hello.o"
        subprocess.run([tool("as"), "--64", HERE / "hello.S", "-o", obj], check=True)
        subprocess.run([tool("ld"), "-m", "elf_x86_64", "-static", "-o", image, obj], check=True)
    elif kind == "linux-libc":
        cc = tool(os.environ.get("CC", "gcc"))
        result = subprocess.run([cc, "-static", "-O2", "-Wall", "-Wextra", "-o", image, HERE / "means.c"],
                                capture_output=True, text=True)
        if result.returncode:
            if any(s in result.stderr for s in ("cannot find -lc", "cannot find crt", "stdio.h: No such file")):
                skip("missing host static C library or development headers")
            raise RuntimeError(result.stderr)
    else:
        # The project specifies the already-built static host BusyBox.
        source = tool(os.environ.get("BUSYBOX", "busybox"))
        shutil.copyfile(source, image)
        image.chmod(0o755)
    data = image.read_bytes()
    if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != 62:
        skip("requires a little-endian x86-64 ELF toolchain or BusyBox")
    reader = tool("readelf")
    headers = subprocess.check_output([reader, "-lW", image], text=True)
    dynamic = subprocess.check_output([reader, "-dW", image], text=True)
    if "INTERP" in headers or "(NEEDED)" in dynamic:
        skip("requires a statically linked " + kind)
    return {"path": str(image.resolve()), "sha256": hashlib.sha256(data).hexdigest()}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenario", choices=["linux-hello", "linux-libc", "linux-busybox"])
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    print(json.dumps(build(args.scenario, args.directory)))
