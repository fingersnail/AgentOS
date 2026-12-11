"""Build a scenario kernel and print its ELF path."""
import argparse
from hashlib import sha256
import os
from pathlib import Path
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
PROBES = Path(__file__).resolve().parent


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--d55", action="store_true", help="measure paging around the canonical Q1 trace dispatch")
    parser.add_argument("--debug", action="store_true", help="use the debug profile for a standalone scenario kernel")
    parser.add_argument("--features", help="Cargo features; the standalone probe ELF includes Linux scenarios by default")
    parser.add_argument("--retention", action="store_true", help="include retention observers")
    args = parser.parse_args(argv)
    requested = "linux-scenarios" if args.features is None else args.features
    features = {"acceptance", "diagnostics", *requested.replace(",", " ").split()}
    if args.d55:
        features.add("paging-trace")
    if args.retention:
        features.add("retention")
    feature_list = ",".join(sorted(features))

    target = (ROOT / os.environ.get("CARGO_TARGET_DIR", "target")).resolve()
    if target != ROOT / "target":
        target = target / ("guest-probes-" + sha256(os.fsencode(ROOT)).hexdigest()[:16])
    # A concurrent build with different probes must not replace a running trial's ELF.
    target = target / "scenario-kernels" / sha256(feature_list.encode()).hexdigest()[:16]
    binary = "agent-probe-kernel"
    command = ["cargo", "build", "-j", os.environ.get("CARGO_BUILD_JOBS", "6"), "--target-dir", target,
               "--target", "x86_64-unknown-none", "--manifest-path", PROBES / "Cargo.toml", "--bin", binary,
               "--quiet" if args.debug else "--release", "--features", feature_list]
    subprocess.run(["bash", "-c", 'source scripts/env.sh && exec "$@"', "build", *command],
                   cwd=ROOT, stdout=sys.stderr, check=True)
    return target / "x86_64-unknown-none" / ("debug" if args.debug else "release") / binary


if __name__ == "__main__":
    print(main())
