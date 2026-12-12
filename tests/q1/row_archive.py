"""Read live checkpoints and publish the original gateway array after the observer exits."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import stat
from tempfile import NamedTemporaryFile
from uuid import uuid4


_BLOCK = 256 * 1024
_HEADER = b'{"q1_row_pack":1,'


def _expand(index, stream):
    size = os.fstat(stream.fileno()).st_size
    for part in index["segments"]:
        if isinstance(part, str):
            yield part.encode("utf-8")
            continue
        offset, length = part
        if (type(offset) is not int or type(length) is not int or
                offset < 0 or length <= 0 or offset + length > size):
            raise ValueError("invalid gateway checkpoint file range")
        stream.seek(offset)
        while length:
            block = stream.read(min(length, _BLOCK))
            if not block:
                raise ValueError("incomplete gateway checkpoint file")
            yield block
            length -= len(block)


def _blocks(path, stream):
    if not stream.peek(len(_HEADER)).startswith(_HEADER):
        yield from iter(lambda: stream.read(_BLOCK), b"")
        return
    index = json.load(stream)
    name = index["pack"]
    if not re.fullmatch(re.escape(f".{path.name}.") + r"[a-f0-9]{32}\.pack", name):
        raise ValueError("invalid gateway checkpoint pack name")
    try:
        fd = os.open(path.with_name(name), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        # The host may have replaced the index with its standalone array
        # between the reader opening the index and opening the pack.
        with path.open("rb") as current:
            if os.path.samestat(os.fstat(stream.fileno()), os.fstat(current.fileno())):
                raise
            yield from _blocks(path, current)
        return
    with os.fdopen(fd, "rb") as packed:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError("gateway checkpoint pack must be a regular file")
        yield from _expand(index, packed)


@contextmanager
def checkpoint_pack(path):
    pack = path.with_name(f".{path.name}.{uuid4().hex}.pack")
    pack.touch(mode=0o600, exist_ok=False)
    try:
        yield pack
    finally:
        if path.is_file():
            with path.open("rb") as current:
                index = json.load(current) if current.peek(len(_HEADER)).startswith(_HEADER) else None
                if index is not None and index["pack"] == pack.name:
                    with NamedTemporaryFile(dir=path.parent, delete=False) as output:
                        tmp = Path(output.name)
                        try:
                            with pack.open("rb") as data:
                                output.writelines(_expand(index, data))
                            os.fchmod(output.fileno(), stat.S_IMODE(os.fstat(current.fileno()).st_mode))
                            output.flush()
                            os.replace(tmp, path)
                        finally:
                            tmp.unlink(missing_ok=True)
        # Keep the pack if publication raised. The last atomic index still
        # references the captured bytes and remains readable for recovery.
        pack.unlink()


def read_rows(path):
    # Frame objects on unquoted braces. json.loads validates each complete
    # object, including nested arrays, escapes and UTF-8 crossing read blocks.
    structural = re.compile(rb'[{}"]')
    strings = re.compile(rb'["\\]')
    whitespace = re.compile(rb'[ \t\r\n]*')
    with path.open("rb") as stream:
        state = "array"
        depth = 0
        quoted = escaped = False
        row = bytearray()
        for block in _blocks(path, stream):
            pos = start = 0
            while pos < len(block):
                if not depth:
                    pos = whitespace.match(block, pos).end()
                    if pos == len(block):
                        break
                    token = block[pos]
                    if state == "array" and token == ord("["):
                        state = "first"
                    elif state in ("first", "comma") and token == ord("]"):
                        state = "end"
                    elif state == "comma" and token == ord(","):
                        state = "row"
                    elif state in ("first", "row") and token == ord("{"):
                        depth = 1
                        start = pos
                    else:
                        raise ValueError(f"{path}: invalid gateway array at {state}")
                    pos += 1
                    continue
                if escaped:
                    escaped = False
                    pos += 1
                    continue
                hit = (strings if quoted else structural).search(block, pos)
                if hit is None:
                    break
                pos = hit.end()
                token = hit[0]
                if token == b'"':
                    quoted = not quoted
                elif quoted:
                    escaped = True
                elif token == b'{':
                    depth += 1
                else:
                    depth -= 1
                    if depth == 0:
                        row.extend(block[start:pos])
                        value = json.loads(row)
                        row.clear()
                        state = "comma"
                        yield value
            if depth:
                row.extend(block[start:])
        if state != "end" or depth:
            raise ValueError(f"{path}: incomplete gateway array")
