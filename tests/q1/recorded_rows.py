"""Check the two recorded query-optimize shell results whose status alone is ambiguous."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys


SCRIPT = "e2df9456768de2b0749aa78a206d129683d6c237c7975182c329d225c6473206"
COMMANDS = {1: "7f5a4e666dca1e939e95a7518a6202241a570b27377f698fc625eea2852ec780",
            9: "7357fd24b4aec13be7b9ee980e1ea47913a172ab7362d514510e6ef56cee16ab"}


def check(ordinal, output, status, left, right):
    result = dict(round=ordinal, exit_code=status, stdout_bytes=len(output),
                  stdout_sha256=hashlib.sha256(output).hexdigest())
    if status != 0:
        raise ValueError("registered SQL command failed")
    lines = output.splitlines()
    if ordinal == 1:
        if (not shutil.which("which") or shutil.which("sqlite3") or len(lines) != 2
                or not lines[0].endswith(b"sqlite3: command not found") or lines[1] != b"status=0"):
            raise ValueError("registered sqlite3 absence probe differs")
    elif ordinal == 9:
        if len(lines) != 2 or lines[0].split()[-2:] != [b"rows", b"500"] or lines[1] != b"SAME":
            raise ValueError("registered comparison did not report 500 rows and SAME")
        original, candidate = left.read_bytes(), right.read_bytes()
        if original != candidate or len(original.splitlines()) != 500:
            raise ValueError("candidate row set differs from the original query result")
        result.update(rows=500, row_bytes=len(original),
                      original_sha256=hashlib.sha256(original).hexdigest(),
                      candidate_sha256=hashlib.sha256(candidate).hexdigest())
    else:
        raise ValueError("unknown comparison round")
    return result


def run(ordinal, command):
    actual = subprocess.run(["/bin/bash", "-s"], input=command.encode(),
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    sys.stdout.buffer.write(actual.stdout)
    sys.stdout.flush()
    receipt = check(int(ordinal), actual.stdout, actual.returncode, Path("/tmp/orig_rows.txt"), Path("/tmp/cand_rows.txt"))
    print("SQL rows " + json.dumps(receipt), flush=True)


if __name__ == "__main__":
    run(*sys.argv[1:])
