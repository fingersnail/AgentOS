#!/usr/bin/env python3
"""Boot an unprivileged KVM guest with a disposable initramfs and three narrow 9p exports."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

from guest_account import run

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
RELEASE = os.environ.get("AGENT_OS_LINUX_RELEASE", platform.release())


def copy_file(source, target):
    source = Path(source).resolve()
    target = Path(target)
    target.parent.mkdir(parents=True, exist_ok=True)
    if not target.exists():
        try:
            os.link(source, target)
        except OSError:
            shutil.copy2(source, target)
    return str(target)


def libraries(path, usr):
    info = subprocess.run(["ldd", path], text=True, capture_output=True)
    for raw in re.findall(r"(?:=> |\s)(/[^ ()\n]+)", info.stdout):
        relative = raw.removeprefix("/usr/") if raw.startswith("/usr/") else raw.lstrip("/")
        copy_file(raw, usr / relative)


def system_runtime(usr, timed=False, clients=("claude", "codex")):
    # The read-only system export contains the distribution tools and their shared libraries.
    usr.mkdir(parents=True, exist_ok=True)
    bins = ["bash", "sh", "python3", "env", "bwrap", "busybox", "taskset", "flock"]
    sources = {b: Path("/usr/bin") / b for b in bins}
    if timed:
        sources["nft"] = Path("/usr/sbin/nft")
    sources.update(bpftool=os.environ.get("AGENT_OS_BPFTOOL") or Path("/usr/lib/linux-tools") / RELEASE / "bpftool")
    for cli in clients:
        location = shutil.which(cli)
        if location is None:
            raise FileNotFoundError(f"missing client executable: {cli}")
        binary = Path(location).resolve()
        if cli == "codex" and binary.suffix == ".js":
            binary = next(binary.parents[1].glob("node_modules/@openai/codex-linux-*/vendor/*/bin/codex"))
        sources[cli] = binary
    for name, binary in sources.items():
        copy_file(binary, usr / "bin" / name)
        libraries(binary, usr)
    lib = Path("/usr/lib/x86_64-linux-gnu/libbpf.so.1")
    copy_file(lib, usr / "lib/x86_64-linux-gnu" / lib.name)
    libraries(lib, usr)
    std = Path(
        subprocess.check_output(
            ["/usr/bin/python3", "-c", "import sysconfig; print(sysconfig.get_path('stdlib'))"], text=True
        ).strip()
    )
    dest = usr / std.relative_to("/usr")
    shutil.copytree(
        std,
        dest,
        copy_function=copy_file,
        dirs_exist_ok=True,
        symlinks=True,
        ignore=shutil.ignore_patterns("__pycache__", "test", "tests", "site-packages"),
    )
    for module in (std / "lib-dynload").glob("*.so"):
        libraries(module, usr)
    shutil.copytree("/usr/lib/locale/C.utf8", usr / "lib/locale/C.utf8", copy_function=copy_file)
    for applet in [
        "awk",
        "cat",
        "chmod",
        "cp",
        "cut",
        "date",
        "diff",
        "dirname",
        "dpkg",
        "find",
        "grep",
        "gzip",
        "head",
        "id",
        "kill",
        "ln",
        "ls",
        "mkdir",
        "mountpoint",
        "mv",
        "nl",
        "od",
        "ps",
        "readlink",
        "realpath",
        "rm",
        "rmdir",
        "sed",
        "sha256sum",
        "sleep",
        "sort",
        "stat",
        "sync",
        "tail",
        "timeout",
        "touch",
        "tr",
        "uname",
        "wc",
        "which",
        "whoami",
        "xxd",
    ]:
        dest = usr / "bin" / applet
        if not dest.exists():
            dest.symlink_to("busybox")


def prepare_job(job, cache):
    dest = job / "tools/linux-ext"
    shutil.copytree(HERE, dest, ignore=shutil.ignore_patterns("__pycache__"))
    tests = job / "tests"
    for name in [
        "baselines/q1_cli.py",
        "baselines/q1_relay.py",
        "q1/account.py",
        "q1/boot_snapshot.py",
        "q1/coordination.py",
        "q1/dependencies.py",
        "q1/fixture_provider.py",
        "q1/grading.py",
        "q1/metrics.py",
        "q1/model_wire.py",
        "q1/proxy.py",
        "q1/row_archive.py",
        "q1/tasks.py",
        "q1/workspace_archive.py",
        "q1/tcp.py",
        "q1/trace.py",
        "q1/trace_window.py",
        "q1/workloads.py",
        "q1_trace.py",
    ]:
        copy_file(REPO / "tests" / name, tests / name)
    for name in ["wait.bpf.o", "step-clock"]:
        copy_file(cache / name, job / name)
    if (cache / "cohort-trace.o").exists():
        copy_file(cache / "cohort-trace.o", job / "cohort-trace.o")


def prepare_dsh(job, usr, out):
    campaign = Path("tests/campaigns/t0387")
    modules = Path(os.environ.get("AGENT_OS_DSH_MODULES", REPO / campaign / "toolchain/node_modules")).resolve()
    node = Path("node-linux-x64/bin/node")
    entry = Path("@deepseek-ai/dsh/lib/bin.js")
    lock = modules.parent / "package-lock.json"
    from terminal_bundles import fingerprint
    pins = {
        "lock_sha256": (lock, fingerprint(REPO / campaign / "toolchain/package-lock.json")),
        "node_sha256": (modules / node, "53fb205ae78805130177e24bcb459a69a1518c8d98f8965f31d85aae7ea840fc"),
        "entry_sha256": (modules / entry, "36f86742e0c3cc1c3b2dbaa6582ee00b0c37bc4f5a190f7531b5303bf3efb6d9"),
    }
    receipt = {}
    for field, (path, expected) in pins.items():
        digest = fingerprint(path)
        if digest != expected:
            raise ValueError(f"dsh toolchain digest differs for {path.name}")
        receipt[field] = digest
    packages = json.loads(lock.read_bytes())["packages"]
    for field, package in (("dsh", "@deepseek-ai/dsh"), ("node", "node-linux-x64")):
        version = json.loads((modules / package / "package.json").read_bytes())["version"]
        if version != packages["node_modules/" + package]["version"]:
            raise ValueError(f"dsh toolchain version differs for {package}")
        receipt[field] = version
    receipt["model_config_sha256"] = fingerprint(REPO / campaign / "model.yml")
    for name in ("adapter.py", "model.yml"):
        copy_file(REPO / campaign / name, job / campaign / name)
    dest = job / campaign / "toolchain/node_modules"
    dest.mkdir(parents=True)
    # Guest users can read the export even when npm was installed with a private umask.
    link = ["--link-dest=" + str(modules)] if modules.stat().st_dev == dest.stat().st_dev else []
    subprocess.run(["rsync", "-rlpt", "--safe-links", "--chmod=a+rX", *link,
                    str(modules) + "/", str(dest)], check=True)
    libraries(modules / node, usr)
    (out / "dsh-toolchain.json").write_text(json.dumps(receipt) + "\n")


def ramdisk(tmp, command, model_net=False, host_port=None):
    root = tmp / "root"
    root.mkdir()
    for d in [
        "proc",
        "sys",
        "dev",
        "tmp",
        "usr",
        "out",
        "m7",
        "etc",
        "early",
        "modules",
        "run",
        "home/bench",
    ]:
        (root / d).mkdir(parents=True, exist_ok=True)
    for link, target in [("bin", "usr/bin"), ("sbin", "usr/bin"), ("lib", "usr/lib"), ("lib64", "usr/lib64")]:
        (root / link).symlink_to(target)
    copy_file("/usr/bin/busybox", root / "busybox")
    (root / "etc/passwd").write_text(
        "root:x:0:0:root:/root:/bin/bash\nbench:x:1000:1000:bench:/home/bench:/bin/bash\n"
    )
    (root / "etc/group").write_text("root:x:0:\nbench:x:1000:\n")
    modules = []
    modules_for_task = ["overlay"] if "--task-vm" in command else []
    for mod in ["9pnet_virtio", "9p", "unix_diag", *(["virtio_net"] if model_net else []), *(["nf_tables"] if host_port else []), *modules_for_task]:
        for line in subprocess.check_output(["modprobe", "-d", os.environ.get("AGENT_OS_MODULE_ROOT", "/"), "-S", RELEASE, "--show-depends", mod], text=True).splitlines():
            if line.startswith("insmod "):
                path = Path(line.split()[1])
                name = path.name.removesuffix(".zst")
                if name not in modules:
                    modules.append(name)
                    if path.suffix == ".zst":
                        with (root / "modules" / name).open("wb") as out:
                            subprocess.run(["zstd", "-qdc", path], stdout=out, check=True)
                    else:
                        copy_file(path, root / "modules" / name)
    init = """#!/busybox sh
set -eu
/busybox --install -s /early
export PATH=/usr/bin:/early HOME=/root LANG=C.UTF-8
mount -t proc -o nosuid,nodev,noexec proc /proc
mount -t sysfs -o nosuid,nodev,noexec sysfs /sys
mount -t devtmpfs dev /dev
mkdir -p /dev/pts /dev/shm /sys/fs/bpf /root
mount -t devpts devpts /dev/pts
mount -t tmpfs -o mode=1777 tmpfs /dev/shm
mount -t bpf bpf /sys/fs/bpf
mount -t tmpfs tmpfs /tmp
chmod 1777 /tmp
ip link set lo up
"""
    init += "".join("insmod /modules/" + name + "\n" for name in modules)
    if model_net and not host_port:
        init += "ip link set eth0 up\nip addr add 10.0.2.15/24 dev eth0\n"
    for tag, target, opts in [("system", "/usr", "ro"), ("job", "/m7", "ro"), ("results", "/out", "rw")]:
        cache = "loose" if opts == "ro" else "none"
        init += (
            f"mount -t 9p -o trans=virtio,version=9p2000.L,msize=512000,cache={cache},{opts} {tag} {target}\n"
        )
    if host_port:
        # Only the fixture TCP port is reachable from the unprivileged CLI.
        # Install the guest firewall before bringing the model link up.
        (root / "fixture.nft").write_text(f"""
table inet fixture {{
  chain out {{
    type filter hook output priority 0; policy drop;
    oifname "lo" accept
    ip daddr 10.0.2.2 tcp dport {host_port} accept
  }}
}}
""")
        init += """nft -f /fixture.nft
ip addr add 10.0.2.15/32 dev eth0
ip link set eth0 up
ip route add 10.0.2.2/32 dev eth0
"""
        if "--task-vm" in command:
            init += f"echo {host_port} >/run/m7-fixed-model-port\n"
    init += (
        f"export M7_FIXTURE_UID={os.getuid() or 1000} M7_FIXTURE_GID={os.getgid() or 1000}\n"
        "cd /m7\nrc=0\n" + shlex.join(command) + " > /out/command.log 2>&1 || rc=$?\n"
        "echo $rc > /out/guest-exit\nsync\n/early/poweroff -f\n"
    )
    (root / "init").write_text(init)
    (root / "init").chmod(0o755)
    archive = tmp / "initrd"
    with archive.open("wb") as out:
        subprocess.run(
            ["sh", "-ec", "find . -print0 | cpio -o --null --quiet -H newc"], cwd=root, stdout=out, check=True
        )
    return archive


def timed_options(command):
    spec = argparse.ArgumentParser(add_help=False)
    for key in ("sessions", "task", "interpreter"):
        spec.add_argument("--" + key, nargs="+", required=True, type=int if key == "sessions" else str)
    spec.add_argument("--cli", nargs="+", default=["codex", "claude"])
    spec.add_argument("--mixed", action="store_true")
    spec.add_argument("--seed", type=int, default=17)
    spec.add_argument("--trial-timeout", type=int, required=True)
    spec.add_argument("--delay", required=True)
    spec.add_argument("--timing")
    options, _ = spec.parse_known_args(command)
    return options


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--test-support", action="store_true", help="include the development test modules in the read-only job export")
    p.add_argument("--bundle-index", type=Path)
    p.add_argument("--cache", type=Path, default=Path(os.environ.get("AGENT_OS_LINUX_CACHE", Path.home() / ".cache/agent-os-linux-ext")))
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--smp", type=int, choices=(2, 8), default=8)
    p.add_argument("--memory-mib", type=int, default=3072)
    p.add_argument("--min-host-available-gib", type=int, default=0)
    p.add_argument("--timeout", type=int, default=400)
    p.add_argument("--arm-timeout", type=int, help="maximum total guest runtime in seconds")
    p.add_argument("command", nargs=argparse.REMAINDER)
    args = p.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        p.error("required guest command")
    if args.memory_mib < 512:
        p.error("guest memory must be at least 512 MiB")
    if args.timeout < 1 or (args.arm_timeout is not None and args.arm_timeout < 1):
        p.error("guest time limits must be positive")
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory(prefix="m7-guest-") as td, ExitStack() as handles:
        tmp = Path(td)
        usr = tmp / "system"
        timed = "--timed-cell" in command
        options = timed_options(command) if timed else None
        if timed and options.cli == ["dsh"]:
            system_runtime(usr, timed, clients=())
        else:
            system_runtime(usr, timed)
        job = tmp / "job"
        prepare_job(job, args.cache)
        if args.test_support:
            packages = Path("/usr/lib/python3/dist-packages")
            for name in ("yaml", "PIL"):
                package = packages / name
                shutil.copytree(package, usr / package.relative_to("/usr"), copy_function=copy_file,
                                ignore=shutil.ignore_patterns("__pycache__"))
                for module in package.glob("*.so"):
                    libraries(module, usr)
            for directory in ("q1", "joint", "benchmarks", "m8", "support", "fixtures"):
                source = REPO / "tests" / directory
                if source.is_dir():
                    shutil.copytree(source, job / "tests" / directory, copy_function=copy_file, dirs_exist_ok=True,
                                    ignore=shutil.ignore_patterns("__pycache__"))
        from terminal_tasks import NAMES, prepare
        if args.bundle_index:
            sys.path.insert(1, str(REPO / "tests"))
            from terminal_bundles import read_index
            from terminal_tasks import MANIFEST
            (job / MANIFEST).write_text(json.dumps(dict(tasks=read_index(args.bundle_index, mirror_dir=job/"mirror", volumes_dir=job/"volumes"))))
        elif set(command).intersection(NAMES):
            sys.path.insert(1, str(REPO / "tests"))
            from q1.terminalbench import CACHE
            prepare(job, REPO, CACHE, file_interface_v2="--file-interface-v2" in command)
        network, release_ports = ["-net", "none"], None
        host_port = None
        last_reply = time.monotonic()
        def progress():
            nonlocal last_reply
            last_reply = time.monotonic()

        if timed:
            from host_fixture import serving
            if options.cli == ["dsh"]:
                prepare_dsh(job, usr, args.out)
            host_port = handles.enter_context(serving(job, args.out, options, progress))
            command = [*command, "--host-port", str(host_port)]
            network = ["-netdev", "user,id=model,ipv6=off", "-device", "virtio-net-pci,netdev=model"]
        elif "--model-proxy" in command:
            from model_route import host_routes
            spec = argparse.ArgumentParser(add_help=False)
            spec.add_argument("--sessions", type=int, nargs="+", required=True)
            spec.add_argument("--model-proxy", required=True)
            options, _ = spec.parse_known_args(command)
            network, release_ports = handles.enter_context(host_routes(job, options.model_proxy, max(options.sessions)))
        argv = [
            "qemu-system-x86_64",
            "-machine",
            "pc,accel=kvm",
            "-cpu",
            "host",
            "-smp",
            str(args.smp),
            "-m",
            str(args.memory_mib),
            "-nodefaults",
            "-no-reboot",
            "-display",
            "none",
            "-serial",
            "stdio",
            *network,
            "-kernel",
            str(args.cache / "boot" / ("vmlinuz-" + RELEASE)),
            "-initrd",
            str(ramdisk(tmp, command, bool(release_ports or host_port), host_port)),
            "-append",
            "console=ttyS0 rdinit=/init panic=-1",
        ]
        for tag, path, ro in [("system", usr, True), ("job", job, True), ("results", args.out, False)]:
            argv.extend(
                [
                    "-virtfs",
                    f"local,path={str(path).replace(',', ',,')},mount_tag={tag},security_model=none"
                    + (",readonly=on" if ro else ""),
                ]
            )
        if release_ports:
            release_ports()
        if args.min_host_available_gib:
            available = next(int(line.split()[1])*1024 for line in
                             Path("/proc/meminfo").read_text().splitlines() if line.startswith("MemAvailable:"))
            required = args.min_host_available_gib * (1 << 30)
            launch = dict(available_bytes=available, required_bytes=required,
                          requested_guest_mib=args.memory_mib, launch=available >= required)
            (args.out / "memory-preflight.json").write_text(json.dumps(launch, indent=2) + "\n")
            if available < required:
                raise SystemExit(f"guest not started: host MemAvailable {available} bytes, minimum {required}")
        run(argv, args.out, args.timeout, vcpus=args.smp, progress_clock=lambda: last_reply,
            arm_timeout=args.arm_timeout)
    result = args.out / "guest-exit"
    if not result.exists():
        raise SystemExit(f"guest did not finish, see {args.out / 'console.log'}")
    raise SystemExit(int(result.read_text()))


if __name__ == "__main__":
    main()
