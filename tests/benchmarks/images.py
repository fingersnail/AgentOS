"""Create a new, zero-initialized raw image for the scenario and benchmark runners."""
import argparse
import os
from pathlib import Path


def create_image(path, size, sparse=False):
    if size <= 0:
        raise ValueError("image size must be positive")
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as stream:
            if sparse:
                stream.truncate(size)
            else:
                zeros = bytes(min(size, 1024 * 1024))
                remaining = size
                while remaining:
                    remaining -= stream.write(zeros[:min(remaining, len(zeros))])
            stream.flush()
            os.fdatasync(stream.fileno())
    except BaseException:
        path.unlink()
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sparse", action="store_true")
    parser.add_argument("size", type=int)
    parser.add_argument("paths", type=Path, nargs="+")
    options = parser.parse_args()
    for path in options.paths:
        create_image(path, options.size, options.sparse)
