"""Private, single-invocation scratch on the large volume of the build worker."""
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile


RESULTS = Path("/data/agent-os-results")


def on_worker():
    return os.uname().nodename.split(".")[0] == "gpusrv62"


def private(path):
    info = path.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o700 or path.resolve() != path):
        raise PermissionError(f"unsafe worker scratch: {path}")
    return path


def parent(default=None):
    if not on_worker():
        return default
    # Never let tempfile silently fall back to the system volume.
    base = RESULTS / f".scratch-{os.getuid()}"
    base.mkdir(mode=0o700, exist_ok=True)
    return private(base)


@contextmanager
def workspace(prefix, *, default="/tmp"):
    """Keep unpublished evidence if an exception prevents archive publication."""
    path = Path(tempfile.mkdtemp(prefix=prefix, dir=parent(default)))
    keep = False
    try:
        yield path
    except BaseException:
        keep = on_worker()
        if keep:
            print(f"unpublished work retained at {path}", file=sys.stderr)
        raise
    finally:
        if not keep:
            shutil.rmtree(path)


def build_env(root):
    for name in ("tmp", "cache", "target"):
        (root / name).mkdir(mode=0o700)
    tmp = str(root / "tmp")
    return dict(os.environ, AGENT_OS_TASK_DIR=str(root), TMPDIR=tmp, TMP=tmp, TEMP=tmp, XDG_CACHE_HOME=str(root / "cache"),
                CARGO_TARGET_DIR=str(root / "target"))


def source_manifest(src):
    # Also cover ignored and untracked files. A command can leave real outputs
    # in the checkout instead of writing them through tests/results.
    files = {}
    for path in src.rglob("*"):
        key = path.relative_to(src)
        if path.is_symlink():
            files[key] = os.readlink(path)
        elif path.is_file():
            with path.open("rb") as stream:
                files[key] = (path.stat().st_mode, hashlib.file_digest(stream, "sha256").digest())
        elif not path.is_dir():
            files[key] = path.lstat().st_mode
    return files


def clean_build(target):
    # qemu_exit.py writes failure records under target/qemu-exit. Preserve
    # those and any other unrecognised output alongside the job results.
    for item in target.iterdir():
        if item.is_symlink():
            continue
        if item.is_dir() and (item.name in {"debug", "release", "x86_64-unknown-none"}
                              or item.name.startswith("guest-probes-")):
            shutil.rmtree(item)
        elif item.is_file() and item.name in {".rustc_info.json", ".future-incompat-report.json", "CACHEDIR.TAG"}:
            item.unlink()
    if not any(target.iterdir()):
        target.rmdir()


def run(root, command, *, mirror=False):
    """The caller owns root exclusively. Results and incomplete work survive."""
    private(root)
    env = build_env(root)
    if mirror:
        src = root / "src"
        env["GIT_OPTIONAL_LOCKS"] = "0"  # read-only git status should not rewrite the mirror index
        (root / "results").mkdir(mode=0o700)
        (src / "target").symlink_to(root / "target")
        if (src / "tests").is_dir():
            (src / "tests/results").symlink_to(root / "results")
            # The checkout ignores the directory but git still reports the
            # worker-created symlink. Only exclude it in this disposable clone.
            if (src / ".git/info").is_dir():
                with (src / ".git/info/exclude").open("a") as rules:
                    rules.write("\n/tests/results\n")
        before = source_manifest(src)
    print(f"worker scratch: {root}", file=sys.stderr, flush=True)
    status = subprocess.call(command, env=env)
    # Only the freshly provisioned cache and Cargo output are disposable on
    # failure. Do not follow replacement links or sweep a shared parent.
    private(root)
    if (root / "cache").exists():
        shutil.rmtree(private(root / "cache"))
    if (root / "target").exists():
        clean_build(private(root / "target"))
    if status == 0:
        shutil.rmtree(private(root / "tmp"))
        if mirror and source_manifest(private(src)) == before:
            shutil.rmtree(src)
    else:
        (root / "exit-status").write_text(f"{status}\n")
    return status if status >= 0 else 128 - status


if __name__ == "__main__":
    if sys.argv[1:] == ["base"]:
        print(parent(f"/tmp/agent-os-build-{os.getuid()}"))
    elif len(sys.argv) > 2 and sys.argv[1] == "exec":
        if not on_worker():
            os.execvp(sys.argv[2], sys.argv[2:])
        job = Path(tempfile.mkdtemp(prefix="job-", dir=parent()))
        rc = run(job, sys.argv[2:])
        if not any(job.iterdir()):
            job.rmdir()
        sys.exit(rc)
    elif len(sys.argv) > 2 and sys.argv[1] == "mirror":
        launcher = Path(__file__).resolve()
        job = launcher.parent
        if job.parent != parent() or Path.cwd() != job / "src":
            raise ValueError("not a private worker checkout")
        rc = run(job, sys.argv[2:], mirror=True)
        if not rc:
            launcher.unlink()
            if not any((job / "results").iterdir()):
                (job / "results").rmdir()
            if not any(job.iterdir()):
                job.rmdir()
        sys.exit(rc)
    else:
        sys.exit("usage: worker_scratch.py exec command [args...]")
