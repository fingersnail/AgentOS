"""Test package startup, unknown exports and comprehension scopes over v1."""
import base64
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from differential import exercise
from isolation import probe_lease
from probe import boot


def package(image, args):
    with tempfile.TemporaryDirectory() as dir_name:
        root = Path(dir_name)
        files = {}
        for name, src in {
            "foo/__init__.py": "from . import values\nprint('init')",
            "foo/values.py": "n=17",
            "foo/lib/__init__.py": "from ..values import n",
            "foo/lib/run.py": "from . import n\nprint(__package__, n)",
            "foo/__main__.py": "import foo.lib.run\nfrom . import values\nprint(__name__, __package__, values.n)",
        }.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(src)
            files[str(path)] = dict(mode=0o600, data_b64=base64.b64encode(src.encode()).decode())
        ref = subprocess.run([sys.executable, "-B", *args], cwd=root, env={}, capture_output=True, check=True)
        req = dict(v=1, argv=["python", "-B", *args], files=files, cwd=dir_name)
        result = json.loads(boot(image, json.dumps(req).encode(), 15))
        assert result["status"] == 0, base64.b64decode(result["stderr_b64"])
        assert base64.b64decode(result["stdout_b64"]) == ref.stdout
        assert not any(result[k] for k in ("writes","removes","mkdirs","stderr_b64"))


if __name__ == "__main__":
    image = Path(sys.argv[1])
    with probe_lease():
        package(image, ["-m", "foo"])
        package(image, ["-m", "foo.lib.run"])
        package(image, ["-c", "import foo.values; print(foo.values.n)"])
        exercise(image, ["-c", "from math import nonexistent"], failure=b"ImportError")
        exercise(image, ["-c", "import random; print(random.missing)"], failure=b"AttributeError")
        exercise(image, ["-c", """x=5
a = [[3], [2,4,6], [], [5,7]]
print([(x,y) for x in range(x) if x>1 for y in range(x) if y<2 if x+y>2], x)
print({v:i for i,row in enumerate(a) for v in row if v>2})
print(sum(u for row in a if row for u in row if u%2))
"""])
    print("6 module and comprehension QEMU comparisons passed")
