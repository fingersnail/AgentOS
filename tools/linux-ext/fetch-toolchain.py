#!/usr/bin/env python3
"""Extract signed-index Ubuntu packages in a user cache; no system install."""

import argparse
import hashlib
from pathlib import Path
import platform
import shlex
import subprocess
import urllib.error
import urllib.request
from urllib.parse import urlsplit

parser = argparse.ArgumentParser()
parser.add_argument("--cache", type=Path, required=True)
parser.add_argument("--kernel", default=platform.release())
args = parser.parse_args()
args.cache.mkdir(parents=True, exist_ok=True)
packages = ["clang-18", "libclang-common-18-dev", "libbpf-dev", "libelf-dev", "linux-image-" + args.kernel]
uris = subprocess.check_output(["apt-get", "--print-uris", "download", *packages], text=True)
for row in uris.splitlines():
    url, name, size, digest = shlex.split(row)
    algorithm, expected = digest.lower().split(":")
    deb = args.cache / name

    def valid():
        return (
            deb.is_file()
            and deb.stat().st_size == int(size)
            and hashlib.new(algorithm, deb.read_bytes()).hexdigest() == expected
        )

    if not valid():
        address = urlsplit(url)
        sources = [
            "https://" + address.netloc + address.path,
            "https://archive.ubuntu.com" + address.path,
            url,
        ]
        for src in dict.fromkeys(sources):
            try:
                with urllib.request.urlopen(src, timeout=12) as response:
                    deb.write_bytes(response.read())
                if valid():
                    break
            except (OSError, urllib.error.URLError) as exc:
                print(f"{name}: {exc}", flush=True)
        if not valid():
            raise SystemExit(f"verified package unavailable: {name}")
    subprocess.run(["dpkg-deb", "-x", deb, args.cache], check=True)
    print(name, flush=True)
