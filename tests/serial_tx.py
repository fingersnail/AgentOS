"""Check two large buffered writes and the final write immediately before shutdown."""
import argparse
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel", type=Path, required=True)
    args = parser.parse_args()
    launcher = Path(__file__).resolve().parents[1] / "tools/run-qemu.sh"
    payload = b"".join(f"{i:08x}\n".encode("ascii") for i in range(24 * 1024))
    with TemporaryDirectory() as directory:
        fixture = Path(directory) / "tx"
        fixture.write_bytes(payload)
        result = subprocess.run(
            [str(launcher), "--kernel", str(args.kernel.resolve()), "--scenario", "serial-tx",
             "--no-forward", "--smp", "4", "--file", f"tx={fixture}"],
            stdout=subprocess.PIPE, check=True, timeout=120,
        )
    start, end = b"serial-tx begin\n", b"serial-tx end\n"
    output = result.stdout
    if output.count(start) != 1 or output.count(end) != 1 or start + payload + end not in output:
        raise ValueError("guest serial data was missing, duplicated, or out of order")
    print(f"serial-tx passed ({len(payload)} payload bytes)")


if __name__ == "__main__":
    main()
