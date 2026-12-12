"""Build the Linux lane launcher outside the measured replay."""
from pathlib import Path
import subprocess


def build_entry(path):
    # The registered guest contains the stock clients and no build toolchain.
    subprocess.run(["cc", "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-static", "-s",
                    str(Path(__file__).with_suffix(".c")), "-o", str(path)], check=True)
    return path
