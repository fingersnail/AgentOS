"""Iterate the original JSON array of gateway objects, retaining one lane at a time."""
import json
import re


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
        while block := stream.read(256 * 1024):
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
