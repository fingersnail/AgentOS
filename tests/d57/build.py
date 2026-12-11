"""Build the development kernel with the retention observers enabled."""
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]


def build():
    command = [sys.executable, "-B", ROOT / "tests/guest-probes/build.py", "--retention"]
    return Path(subprocess.check_output(command, cwd=ROOT, text=True).strip())


if __name__ == "__main__":
    print(build())
