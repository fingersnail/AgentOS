"""Build the D70 reference guests' command-line tools from the pinned offline archives."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import zipfile

from .reference_volume import digest, linux_tree

ROOT = Path(__file__).resolve().parents[2]
PROGRAMS = ("apt-get", "apt-cache", "dpkg", "dpkg-deb", "curl", "gzip", "grep", "date",
            "tee", "tar", "sort", "uniq", "cut", "head", "tail", "wc", "tr", "chmod")
# The minimal Linux CLI guest has Bash but only a subset of its usual external utilities.
APPLETS = ("awk", "basename", "cat", "cp", "dirname", "env", "find", "id", "ln", "mkdir",
           "mktemp", "mv", "rm", "sed", "sh", "touch", "uname", "whoami", "xargs", "xz")


def shell_environment(volume_root, *, uv_home=False):
    # Keep installed wheels and the installer's home across the reference turns.
    home = '"$tb_volume/opt/d70/uv-home"' if uv_home else '/tmp/tb-home'
    return (f'tb_volume="{volume_root}"\n'
            'if [ ! -d "$tb_volume/opt/d70" ]; then tb_volume=; fi\n'
            'export PATH="$tb_volume/opt/d70/bin:$PATH"\n'
            'if [[ -z "$(type -P python)" ]]; then python() { /usr/bin/python3 "$@"; }; fi\n'
            'export PIP_TARGET=/tmp/tb-site PIP_NO_COMPILE=1 PIP_DISABLE_PIP_VERSION_CHECK=1\n'
            'export PYTHONPATH="$PIP_TARGET:$tb_volume/usr/lib/python3.12${PYTHONPATH:+:$PYTHONPATH}"\n'
            'export LD_LIBRARY_PATH="$tb_volume/opt/d70/replay/lib:$tb_volume/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
            f'export HOME={home} HF_HUB_OFFLINE=1 HF_DATASETS_OFFLINE=1\n'
            'export HF_HOME="$tb_volume/opt/d70/hf" RAYON_NUM_THREADS=1 TOKENIZERS_PARALLELISM=false\n'
            'mkdir -p "$HOME" || exit 1\n')

def archive_files(directory, lock):
    for name, record in sorted(json.loads(lock.read_bytes()).items()):
        if Path(name).name != name:
            raise ValueError(f"invalid archive name {name}")
        path = directory / name
        if path.stat().st_size != record["size"] or digest(path) != record["sha256"]:
            raise ValueError(f"archive differs from the lock: {path}")
        yield path

def populate(volume, sources, locks, scratch, *, apt_tables=False):
    distro = scratch / "packages"
    for package in archive_files(sources / "apt", locks / "cli.json"):
        subprocess.run(["dpkg-deb", "-x", package, distro], check=True)
    tools = volume / "opt/d70"
    programs = tools / "bin"
    programs.mkdir(parents=True, exist_ok=True)
    private = tools / "replay"
    libs = private / "lib"
    libs.mkdir(parents=True)
    for library in sorted((distro / "usr/lib/x86_64-linux-gnu").glob("*.so*")):
        if library.is_file() and not library.name.startswith(("ld-linux", "libc.so.")):
            shutil.copyfile(library, libs / library.name)
    def binary(name):
        return next(p for root in ("usr/bin", "bin", "usr/sbin") if (p := distro / root / name).is_file())
    shutil.copyfile(binary("busybox"), programs / "busybox")
    for name in APPLETS:
        target = programs / name
        if not target.exists():
            target.write_text(f'#!/bin/sh\nexec "${{0%/*}}/busybox" {name} "$@"\n')
    for name in PROGRAMS:
        shutil.copyfile(binary(name), programs / (name + ".real"))
        options = ""
        setup = ""
        if name in ("apt-get", "apt-cache"):
            setup = ('state=/tmp/tb-apt\nmkdir -p "$state/lists/partial" "$state/archives/partial" '
                     '"$state/dpkg" "$state/root" || exit 1\ntouch "$state/dpkg/status" || exit 1\n')
            options = ('-o "Dir::Bin::methods=$bin/apt-methods" -o "Dir::Bin::dpkg=$bin/dpkg" '
                       '-o "Dir::State::lists=$state/lists" -o "Dir::State::status=$state/dpkg/status" '
                       '-o "Dir::Cache::archives=$state/archives" -o APT::Sandbox::User=root '
                       '-o "DPkg::Options::=--root=$state/root" -o "DPkg::Options::=--admindir=$state/dpkg" ')
            if apt_tables:
                options += ('-o "Dir::dpkg::cputable=$bin/../replay/dpkg/cputable" '
                            '-o "Dir::dpkg::tupletable=$bin/../replay/dpkg/tupletable" ')
        (programs / name).write_text('#!/bin/sh\nbin=${0%/*}\nexport LD_LIBRARY_PATH="$bin/../replay/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
                                     + setup + f'exec "$bin/{name}.real" {options}"$@"\n')
    if apt_tables:
        tables = private / "dpkg"
        tables.mkdir()
        for name in ("cputable", "tupletable"):
            shutil.copyfile(distro / "usr/share/dpkg" / name, tables / name)
    methods = programs / "apt-methods"
    methods.mkdir()
    for name in ("file", "copy", "store", "gpgv"):
        shutil.copyfile(distro / "usr/lib/apt/methods" / name, methods / name)
    wheel, = archive_files(sources / "wheels", locks / "pip.json")
    with zipfile.ZipFile(wheel) as z:
        for entry in z.namelist():
            if entry.startswith("pip/") and not entry.endswith("/"):
                z.extract(entry, private / "python")
    for name in ("pip", "pip3"):
        (programs / name).write_text(
            '#!/bin/sh\nbin=${0%/*}\nexport PYTHONPATH="$bin/../replay/python${PYTHONPATH:+:$PYTHONPATH}"\n'
            'exec /usr/bin/python3 -m pip "$@"\n')
    for f in programs.rglob("*"):
        if f.is_file():
            f.chmod(0o755)

def build(base, out, sources, locks, *, apt_tables=False):
    out.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=out.parent) as tmp:
        scratch = Path(tmp).resolve()
        volume = scratch / "volume"
        volume.mkdir()
        if base is not None:
            linux_tree(base, volume)
        populate(volume, sources, locks, scratch, apt_tables=apt_tables)
        # Exercise the actual installed files from a fresh, disconnected work directory.
        # Use the system Python and Bash, as the guest bootstrap does.
        sandbox = ["bwrap", "--unshare-all", "--die-with-parent", "--clearenv",
                   "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                   "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                   "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
                   "--ro-bind", str(volume / "opt/d70"), "/opt/d70",
                   "--ro-bind", str(sources.resolve() / "wheels"), "/wheels",
                   "--setenv", "PATH", "/opt/d70/bin:/usr/bin:/bin", "--setenv", "HOME", "/tmp/home",
                   "--setenv", "PIP_NO_INDEX", "1", "--chdir", "/tmp"]
        check = ('set -eu\nmkdir home\nprintf "%s\\n" reference | tee data | gzip > data.gz\n'
                 'test "$(gzip -dc data.gz)" = reference\ntest "$(curl -fsS file:///tmp/data)" = reference\n'
                 'apt-get --version\ndpkg-deb --version\n'
                 'pip --disable-pip-version-check install --no-compile --no-index --target=/tmp/site '
                 '--find-links=/wheels pip==24.0\n'
                 'PYTHONPATH=/tmp/site /usr/bin/python3 -c \'import pip; assert pip.__version__ == "24.0"\'')
        with out.with_suffix(".offline.log").open("wb") as log:
            subprocess.run([*sandbox, "/bin/bash", "-c", check], check=True, stdout=log, stderr=subprocess.STDOUT)
        image = scratch / "tools.img"
        subprocess.run([sys.executable, ROOT / "tools/make-tool-volume.py", volume, image], check=True)
        image.replace(out)
    receipt = dict(base_sha256=digest(base) if base else None, volume_sha256=digest(out),
                   validation_sha256=digest(out.with_suffix(".offline.log")), returncode=0,
                   locks={n: digest(locks / (n+".json")) for n in ("cli","pip")})
    out.with_suffix(".json").write_text(json.dumps(receipt, sort_keys=True, indent=2) + "\n")
    return receipt

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sources", type=Path, required=True)
    parser.add_argument("--locks", type=Path, default=ROOT/"tests/fixtures/t0333/packages")
    parser.add_argument("--apt-tables", action="store_true", help="include the pinned dpkg architecture tables")
    parser.add_argument("--base", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(build(args.base, args.out, args.sources, args.locks, apt_tables=args.apt_tables)))
