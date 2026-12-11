#!/usr/bin/env python3
"""Build a page-aligned read-only tool volume from a guest filesystem tree."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import struct
import tempfile

PAGE = 4096
MAGIC = b'AGTOOLS1'


def build(root, output):
    root = root.resolve(strict=True)
    output = output.resolve()
    if output.is_relative_to(root):
        raise ValueError("place the image outside the source tree")
    entries = []
    with tempfile.NamedTemporaryFile(dir=output.parent, delete=False) as image:
        staging = Path(image.name)
        try:
            image.write(bytes(PAGE))
            for src in sorted(root.rglob('*')):
                if src.is_dir() and not src.is_symlink():
                    continue
                source = src.resolve(strict=True)
                if not source.is_relative_to(root) or not source.is_file():
                    raise ValueError(f"expected a regular file inside the source tree: {src}")
                offset = image.tell()
                digest = hashlib.sha256()
                with source.open('rb') as stream:
                    while data := stream.read(1 << 20):
                        image.write(data)
                        digest.update(data)
                size = image.tell() - offset
                path = '/' + src.relative_to(root).as_posix()
                entries.append((path, offset, size, digest.hexdigest()))
                image.write(bytes(-image.tell() % PAGE))
            index_at = image.tell()
            index = json.dumps(entries, ensure_ascii=False, separators=(',', ':')).encode()
            if len(index) > 32 << 20:
                raise ValueError("tool directory index exceeds 32 MiB")
            image.write(index)
            image.write(bytes(-image.tell() % PAGE))
            image.seek(0)
            image.write(struct.pack('<8sQQ32s', MAGIC, index_at, len(index), hashlib.sha256(index).digest()))
            image.flush()
            with staging.open('rb') as stream:
                fingerprint = hashlib.file_digest(stream, 'sha256').hexdigest()
            os.replace(staging, output)
        finally:
            staging.unlink(missing_ok=True)
    print(f"{fingerprint}  {output}")


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    build(args.root, args.output)
