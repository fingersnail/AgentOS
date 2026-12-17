#!/usr/bin/env python3
"""Boot the real v1 dispatcher with one generated request per isolated QEMU."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess

from cases import cases, exercise
from isolation import ROOT, probe_lease, private_output


HERE = Path(__file__).resolve().parent


def build(out, package=None):
    target = "x86_64-unknown-none"
    name = package or "core"
    crate = ROOT / "tools/native" / name
    if not (crate / "Cargo.toml").is_file():
        raise ValueError(f"missing native package {name}")
    manifest = out / "Cargo.toml"
    manifest.write_text(f"""[workspace]
[package]
name = "wire-probe"
version = "0.0.0"
edition = "2024"
[features]
package = []
[profile.release]
panic = "abort"
[[bin]]
name = "wire-probe"
path = {json.dumps(str(HERE / 'probe.rs'))}
[dependencies]
subject = {{ package = "wagent-native-{name}", path = {json.dumps(str(crate))} }}
""")
    subprocess.run(["cargo", "rustc", "--offline", "--manifest-path", str(manifest), "--release",
                    "--target-dir", str(out / "build"), "-j", "6", "--target", target,
                    *(["--features", "package"] if package else []), "--",
                    "-C", "relocation-model=static", "-C", f"link-arg=-T{HERE / 'probe.ld'}"],
                   check=True, cwd=ROOT)
    image = out / "probe.elf"
    subprocess.run(["objcopy", "--strip-all", "-O", "elf32-i386",
                    str(out / "build" / target / "release/wire-probe"), str(image)], check=True)
    return image


def boot(image, data, timeout, *, unowned=False):
    module = image.with_name("request.json")
    module.write_bytes(data)
    # Debugcon is output-only. No harness socket, model, file sharing or ELF tool image.
    command = ["qemu-system-x86_64", "-nodefaults", "-no-user-config", "-no-reboot",
               "-display", "none", "-monitor", "none", "-serial", "none", "-nic", "none",
               "-machine", "pc,accel=tcg", "-cpu", "max", "-smp", "1", "-m", "128M",
               "-device", "isa-debug-exit,iobase=0xf4,iosize=4", "-debugcon", "stdio",
               "-kernel", str(image), "-initrd", str(module)]
    env = {"PATH": os.environ["PATH"], "TMPDIR": os.environ["TMPDIR"]}
    kit = Path(os.environ.get("AGENT_OS_TOOLCHAIN_DIR", ".")) / "vm"
    if os.environ.get("AGENT_OS_TOOLCHAIN_DIR") and (kit / "bin/qemu-system-x86_64").is_file():
        command[0] = str(kit / "bin/qemu-system-x86_64")
        command.extend(["-L", str(kit / "firmware")])
        env.update(LD_LIBRARY_PATH=str(kit / "lib"), QEMU_MODULE_DIR=str(kit / "modules"))
    try:
        p = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, env=env)
    except subprocess.TimeoutExpired as error:
        raise TimeoutError(f"VM exceeded {timeout}s") from error
    if unowned:
        if p.returncode != 37 or p.stdout:
            raise ValueError("package claimed an unowned command or emitted a reply")
        return None
    if p.returncode == 37:
        raise ValueError("package returned None for an assigned command")
    if p.returncode != 33:
        raise ValueError(f"QEMU exit {p.returncode}, expected 33: {p.stderr[:200]!r}")
    return p.stdout


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--out", type=Path)
    p.add_argument("--seed", type=int)
    p.add_argument("--case", action="append", default=[])
    p.add_argument("--package", choices=("core", "language", "data", "build"),
                   help="check invoke ownership instead of final dispatch, with explicit --case selections")
    p.add_argument("--timeout", type=int, default=10)
    mode = p.add_mutually_exclusive_group()
    mode.add_argument("--list", action="store_true")
    mode.add_argument("--build-only", action="store_true")
    args = p.parse_args()
    seed = args.seed if args.seed is not None else secrets.randbits(64)
    tests = dict(cases(seed))
    if set(args.case) - tests.keys() or args.timeout < 1:
        p.error("unknown case for seed or invalid timeout")
    print("seed", seed, flush=True)
    if args.list:
        print("\n".join(tests))
        return 0
    if args.out is None:
        p.error("--out must be a fresh private directory")
    out = private_output(args.out)
    if args.package and not args.build_only and (not args.case or "unknown" in args.case):
        p.error("select owned cases only. A negative ownership challenge runs automatically")
    image = build(out, args.package)
    if args.build_only:
        return 0
    results = {}
    with probe_lease():
        if args.package:
            negative = tests["unknown"][0].req
            boot(image, json.dumps(negative).encode(), args.timeout, unowned=True)
            results["unowned"] = "pass"
        for name in args.case or tests:
            try:
                exercise(tests[name], lambda data: boot(image, data, args.timeout))
                results[name] = "pass"
            except (ValueError, TimeoutError) as error:
                results[name] = str(error)
            print(name, results[name], flush=True)
    (out / "v1.json").write_text(json.dumps(dict(seed=seed, package=args.package, cases=results), indent=2))
    return int(any(status != "pass" for status in results.values()))


if __name__ == "__main__":
    raise SystemExit(main())
