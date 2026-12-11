"""Read measurement tables and identify their source files."""

import csv
import hashlib
import json
import os
import time
from uuid import uuid4


def csv_rows(path):
    with path.open(newline="") as stream:
        return list(csv.DictReader(stream))


def digest_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def read_json(path):
    return json.loads(path.read_text())


def optional_csv_rows(path):
    return csv_rows(path) if path and path.is_file() else []


def _write_atomic(path, emit, mode=None):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{uuid4().hex}.tmp")
    stream = tmp.open("x")
    try:
        with stream:
            emit(stream)
            if mode is not None:
                os.fchmod(stream.fileno(), mode)
        tmp.replace(path)
    finally:
        tmp.unlink(missing_ok=True)


def save_text(path, text):
    _write_atomic(path, lambda stream: stream.write(text), mode=0o644)


def save_json(path, data, *, default=None):
    """Publish a complete, human-readable receipt with the process's normal file permissions."""
    def emit(stream):
        json.dump(data, stream, ensure_ascii=False, indent=2, default=default)
        stream.write("\n")
    _write_atomic(path, emit)


def preserve_partial(directory):
    if directory.exists():
        archive = directory.parent / ".interrupted"
        archive.mkdir(exist_ok=True)
        directory.rename(archive / f"{directory.name}-{time.time_ns()}")
