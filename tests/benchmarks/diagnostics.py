"""Boot diagnostic guests and record each selected acceptance case on one ELF."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shlex
import shutil
import subprocess
import sys
import tempfile

from benchmarks.artifacts import digest_file, save_json as save
from benchmarks.core import ROOT
from m8.readings import missing_entry

MIB = 1024**2


class MissingEntry(Exception):
    pass


def boot_status(serial, code, entries):
    if code == 0:
        return
    for name in entries:
        if code == 1 and missing_entry(serial, name):
            raise MissingEntry("缺入口：" + name)
    tail = [line for line in serial.splitlines() if not line.startswith("qemu-host ")]
    raise ValueError(f"expected guest exit 33, launcher returned {code}: " + " | ".join(tail[-4:]))


def old_contents(path, original):
    if original:
        shutil.copyfile(original, path)
    else:
        rng = random.Random(55)
        with path.open("wb") as stream:
            for _ in range(64):
                stream.write(rng.randbytes(MIB))
    # Reject an all-zero or malformed fixture, even if it happens to boot.
    size = path.stat().st_size
    if size < 1024 or size % 512:
        raise ValueError(f"old image size {size} is not a sector-aligned volume")
    digest = hashlib.sha256()
    nonzero = False
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(MIB), b""):
            digest.update(chunk)
            nonzero = nonzero or chunk.count(0) != len(chunk)
    if not nonzero:
        raise ValueError("old image is entirely blank")
    return {"source": str(original) if original else "Python Random(55), 64 MiB",
            "bytes": size, "sha256": digest.hexdigest()}


def boot(a, folder, entry, *, disks="both", trace=False, files=None, config="", old=False,
         size=None, extra_entries=()):
    folder.mkdir()
    real = shutil.which("qemu-system-x86_64")
    if not real:
        raise FileNotFoundError("qemu-system-x86_64")
    env = dict(os.environ, PATH=str(ROOT / "tests/d55") + os.pathsep + os.environ["PATH"],
               D55_QEMU=real, D55_ARGV=str(folder / "qemu-argv.json"), D55_DISKS=disks,
               D55_CAPTURE=str(folder / "block.bin") if trace else "")
    with tempfile.TemporaryDirectory(prefix="disks-", dir=folder) as tmp:
        system, scratch = (Path(tmp) / name for name in ("system.raw", "scratch.raw"))
        for disk in (system, scratch):
            with disk.open("wb") as stream:
                stream.truncate(size or 64 * MIB)
        if old:
            save(folder / "old-input.json", old_contents(system, a.old_disk))
        cfg = folder / "boot.cfg"
        cfg.write_text(config + ("BLOCK_TIMELINE=1\n" if trace else ""))
        cmd = [str(ROOT / "tools/run-qemu.sh"), "--kernel", str(a.kernel), "--scenario", entry,
               "--smp", "8", "--memory-mib", "512", "--accel", a.accel,
               "--no-forward", "--disk", str(system), "--scratch-disk", str(scratch),
               "--timeout", str(a.timeout), "--config", str(cfg)]
        for name, value in (files or {}).items():
            if isinstance(value, Path):
                path = value
            else:
                path = folder / name
                path.write_text(value)
            cmd.extend(("--file", f"{name}={path}"))
        with (folder / "serial.log").open("w") as log:
            proc = subprocess.run(cmd, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT,
                                  timeout=a.timeout + 30)
    serial = (folder / "serial.log").read_text(errors="replace")
    if not (folder / "qemu-argv.json").is_file():
        raise RuntimeError("QEMU did not start with the requested devices: " + serial[-400:])
    boot_status(serial, proc.returncode, (entry, *extra_entries))
    return serial


def case_parser(suite, description, names, timeout):
    parser = argparse.ArgumentParser(prog=f"tests/bench.py {suite}", description=description)
    parser.set_defaults(suite=suite)
    parser.add_argument("--case", choices=names, action="append")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--kernel", type=Path, help="exact diagnostics ELF; default builds the suite probes")
    parser.add_argument("--out", type=Path, help="new or empty result directory")
    parser.add_argument("--timeout", type=int, default=timeout, help="seconds per boot")
    parser.add_argument("--accel", choices=("kvm", "tcg", "auto"), default="kvm")
    return parser


def record_cases(parser, args, names, run_case, extra_options):
    if args.out:
        out = args.out.resolve()
        out.mkdir(parents=True, exist_ok=True)
        if any(out.iterdir()):
            parser.error(f"result directory is not empty: {out}")
    else:
        base = ROOT / "tests/results"
        base.mkdir(exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix=args.suite + "-", dir=base))
    sha = digest_file(args.kernel)
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    suite = dict(runner_commit=commit, kernel=str(args.kernel), kernel_sha256=sha, cases=[])
    result = out / "results.json"
    with result.open("x") as stream:
        json.dump(suite, stream)
    print(out, flush=True)
    for name in names:
        folder = out / name
        folder.mkdir()
        cmd = [sys.executable, "-B", "tests/bench.py", args.suite, "--case", name,
               "--kernel", str(args.kernel), "--accel", args.accel, "--timeout", str(args.timeout),
               *extra_options(name)]
        row = dict(case=name, reproduce=shlex.join(cmd), observations={})
        try:
            run_case(name, folder, sha, row["observations"])
            row["status"] = "PASS"
        except MissingEntry as exc:
            row.update(status="SKIP", reason=str(exc))
        except Exception as exc:
            row.update(status="FAIL", reason=f"{type(exc).__name__}: {exc}")
        suite["cases"].append(row)
        save(result, suite)
        print(row["status"], name, row.get("reason", ""), flush=True)
        if row["status"] != "PASS":
            print(" ", row["reproduce"], flush=True)
    return int(any(row["status"] == "FAIL" for row in suite["cases"]))
