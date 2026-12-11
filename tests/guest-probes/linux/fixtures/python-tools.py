from collections import Counter
from itertools import chain
from pathlib import Path
import errno
import os
import re
import subprocess
import sys
import threading

import late_module

if library := os.getenv("CHECK_READONLY"):
    try:
        with open(library, "r+b"):
            raise AssertionError("library binding opened for writing")
    except OSError as error:
        assert error.errno == errno.EROFS

directory = Path(sys.argv[1])
words = re.findall(r"[a-z]+", (directory / "words").read_text())
counts = Counter(chain(words, [late_module.word]))
result = []
worker = threading.Thread(target=lambda: result.append(sorted(counts.items())))
worker.start()
worker.join()
print(result[0], flush=True)
text = subprocess.check_output(["/bin/busybox", "printf", "child:%s\n", words[0]])
target = directory / "output"
target.write_bytes(text)
print(target.read_bytes().decode(), end="")
