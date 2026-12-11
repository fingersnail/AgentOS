"""Locate the actual Linux mount and probe the medium used for this trial."""
import json
import os
from pathlib import Path
import re
from statistics import median
import sys
import tempfile
import time

MEDIA = ("disk", "tmpfs")


def filesystem(path):
    path = path.resolve(strict=True)
    dev = path.stat().st_dev
    device = f"{os.major(dev)}:{os.minor(dev)}"
    matches = []
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        left, right = line.split(" - ", 1)
        fields = left.split()
        if fields[2] != device:
            continue
        mount = Path(re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), fields[4]))
        if path.is_relative_to(mount):
            fstype, source = right.split()[:2]
            matches.append((len(mount.parts), int(fields[0]), str(mount), fstype, source))
    if not matches:
        raise ValueError(f"no mount information for {path}")
    _, _, mount, fstype, source = max(matches)
    return {"directory": str(path), "mount": mount, "filesystem": fstype, "source": source}


def location(medium):
    if medium not in MEDIA:
        raise ValueError(f"unknown storage medium: {medium}")
    override = os.environ.get(f"AGENT_OS_{medium.upper()}_DIR")
    candidates = [Path(override)] if override else (
        [Path("/dev/shm")] if medium == "tmpfs" else [Path(tempfile.gettempdir()), Path(__file__).resolve().parents[1]])
    for path in candidates:
        if not path.is_dir() or not os.access(path, os.W_OK | os.X_OK):
            continue
        info = filesystem(path)
        fstype = info["filesystem"]
        if (medium == "tmpfs" and fstype == "tmpfs") or (medium == "disk" and fstype not in ("tmpfs", "ramfs", "devtmpfs")):
            return {"medium": medium, **info}
    raise ValueError(f"no writable {medium} directory among {candidates}, set AGENT_OS_{medium.upper()}_DIR")


def sync_probe(directory):
    samples = []
    with tempfile.TemporaryFile(dir=directory) as stream:
        fd = stream.fileno()
        for i in range(6):
            if os.pwrite(fd, bytes([i]) * 4096, 0) != 4096:
                raise OSError("short write during 4 KiB fdatasync probe")
            start = time.monotonic_ns()
            os.fdatasync(fd)
            if i:
                samples.append(time.monotonic_ns() - start)
    return {"median_ns": median(samples), "samples_ns": samples}


if __name__ == "__main__":
    print(json.dumps(location(sys.argv[1])))
