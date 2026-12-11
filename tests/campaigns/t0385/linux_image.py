"""Build the Linux E3 guest from the host distribution's kernel, Python and bubblewrap."""
import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
TESTS = HERE.parents[1]
sys.path.insert(0, str(TESTS.parent / "tools/linux-ext"))
from guest import RELEASE, copy_file, libraries


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def registered_worker(destination):
    spec = json.loads((TESTS / "fixtures/t0385/registration.json").read_bytes())["asyncio_worker"]
    source = subprocess.check_output(["git", "show", f"{spec['revision']}:{spec['path']}"], cwd=TESTS.parent)
    if hashlib.sha256(source).hexdigest() != spec["sha256"]:
        raise ValueError("registered asyncio worker source digest differs")
    destination.write_bytes(source)
    return destination


def script(path, content):
    path.write_text(content)
    path.chmod(0o755)


def bootstrap(root, out):
    for name in ("proc", "sys", "dev", "newroot", "modules"):
        (root / name).mkdir(parents=True)
    copy_file("/usr/bin/busybox", root / "busybox")
    modules = []
    for name in ("virtio_pci", "virtio_blk", "ext4", "virtio_net"):
        deps = subprocess.check_output(["modprobe", "--show-depends", name], text=True)
        for line in deps.splitlines():
            if not line.startswith("insmod "):
                continue
            source = Path(line.split()[1])
            target = source.name.removesuffix(".zst")
            if target in modules:
                continue
            modules.append(target)
            if source.suffix == ".zst":
                with (root / "modules" / target).open("wb") as stream:
                    subprocess.run(["zstd", "-dc", source], stdout=stream, check=True)
            else:
                copy_file(source, root / "modules" / target)
    script(root / "init", "#!/busybox sh\nset -e\n"
           "/busybox mount -t devtmpfs devtmpfs /dev\n"
           "/busybox mount -t proc proc /proc\n/busybox mount -t sysfs sysfs /sys\n"
           + "".join(f"/busybox insmod /modules/{m}\n" for m in modules)
           + "i=0; while [ ! -b /dev/vda ]; do /busybox sleep 0.05; i=$((i+1)); [ $i -lt 200 ]; done\n"
           "/busybox mount -t ext4 -o rw /dev/vda /newroot\n"
           "for fs in dev proc sys; do /busybox mount -o move /$fs /newroot/$fs; done\n"
           "exec /busybox switch_root /newroot /init\n")
    entries = sorted(p.relative_to(root) for p in root.rglob("*"))
    with out.open("wb") as stream:
        subprocess.run(["cpio", "-o", "--quiet", "--format=newc", "--null"], cwd=root,
                       input=b"".join(str(p).encode() + b"\0" for p in entries), stdout=stream, check=True)


def filesystem(root, out, worker):
    for name in ("usr/bin", "usr/lib64", "dev", "proc", "sys", "driver", "etc", "tmp",
                 "work", "measure", "opt/q1", "run", "home/bench"):
        (root / name).mkdir(parents=True, exist_ok=True)
    for name, target in (("bin", "usr/bin"), ("lib", "usr/lib"), ("lib64", "usr/lib64")):
        (root / name).symlink_to(target)
    for binary in ("python3", "bwrap", "busybox"):
        source = Path("/usr/bin") / binary
        copy_file(source, root / "usr/bin" / binary)
        libraries(source, root / "usr")
    (root / "usr/bin/sh").symlink_to("busybox")
    stdlib = Path(subprocess.check_output(
        ["/usr/bin/python3", "-c", "import sysconfig;print(sysconfig.get_path('stdlib'))"], text=True).strip())
    shutil.copytree(stdlib, root / stdlib.relative_to("/"), copy_function=copy_file, symlinks=True,
                    dirs_exist_ok=True, ignore=shutil.ignore_patterns("__pycache__", "test", "tests", "site-packages"))
    for module in (stdlib / "lib-dynload").glob("*.so"):
        libraries(module, root / "usr")
    copy_file(worker, root / "driver/worker.py")
    copy_file(TESTS / "baselines/trace_cli_effect.py", root / "opt/q1/q1_effect.py")
    copy_file(HERE / "inside.py", root / "driver/inside.py")
    copy_file(HERE / "matched.py", root / "driver/matched.py")
    (root / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\nbench:x:1000:1000:bench:/home/bench:/bin/sh\n")
    (root / "etc/group").write_text("root:x:0:\nbench:x:1000:\n")
    script(root / "init", """#!/bin/sh
set -eu
b=/usr/bin/busybox
$b mount -t tmpfs -o mode=1777 tmpfs /tmp
$b ip link set lo up
$b ip link set eth0 up
$b ip addr add 10.0.2.15/24 dev eth0
$b chown 1000:1000 /measure /work /home/bench
export PATH=/usr/bin:/bin HOME=/home/bench TMPDIR=/tmp LC_ALL=C PYTHONDONTWRITEBYTECODE=1
rc=0
/usr/bin/python3 -B /driver/inside.py || rc=$?
echo "$rc" > /measure/guest-exit
$b cat /proc/vmstat | $b grep '^oom_kill ' > /measure/vmstat
echo "T0385 exit $rc"
$b sync
$b poweroff -f
""")
    with out.open("wb") as stream:
        stream.truncate(512 * 1024**2)
    subprocess.run(["mkfs.ext4", "-q", "-F", "-i", "4096", "-m", "0", "-d", root, out], check=True)


def build(destination, worker=None):
    destination.mkdir(parents=True, exist_ok=True)
    if worker is None:
        worker = registered_worker(destination / "worker.py")
    kernel = Path.home() / ".cache/agent-os-linux-ext/boot" / ("vmlinuz-" + RELEASE)
    initrd, disk = destination / "initramfs.cpio", destination / "system.ext4"
    with tempfile.TemporaryDirectory(dir=destination) as tmp:
        bootstrap(Path(tmp) / "initrd", initrd)
        filesystem(Path(tmp) / "system", disk, worker)
    paths = dict(linux_kernel=kernel, initrd=initrd, rootfs=disk, worker=worker,
                 adapter=HERE / "matched.py", entry=HERE / "inside.py",
                 tool=TESTS / "baselines/trace_cli_effect.py", bwrap=Path("/usr/bin/bwrap"))
    receipt = {name: {"path": str(p.resolve()), "sha256": digest(p)} for name, p in paths.items()}
    (destination / "image.json").write_text(json.dumps(receipt, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--worker", type=Path)
    args = parser.parse_args()
    build(args.destination.resolve(), args.worker.resolve() if args.worker else None)
