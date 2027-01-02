"""Seal a measured cell once and publish independent, restartable grading attempts."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from uuid import uuid4

from benchmarks.artifacts import digest_file, read_json, save_json


def inventory(root):
    """Include modes, empty directories and symlink text, without following links."""
    files = {}
    for path in sorted(root.rglob("*")):
        mode = path.lstat().st_mode
        if stat.S_ISLNK(mode):
            value = os.readlink(path)
        elif stat.S_ISREG(mode):
            value = digest_file(path)
        elif stat.S_ISDIR(mode):
            value = None
        else:
            raise ValueError(f"unsupported capture artifact: {path}")
        files[str(path.relative_to(root))] = [mode, value]
    return files


def select(cell, target):
    link = cell / (".select-" + uuid4().hex)
    link.symlink_to(target, target_is_directory=True)
    link.replace(cell / "current")


def capture_record(cell):
    return cell.parent / ".capture-state" / cell.name


@contextmanager
def collection(cell, slot):
    from campaigns.rebuttal.slots import capture_lease, timing_cpus, timing_owners
    record = capture_record(cell)
    record.mkdir(parents=True, exist_ok=True)
    with (record / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if cell.exists():
            raise FileExistsError(cell)
        status = dict(capture="queued", grading="not-run", requested_ns=time.monotonic_ns(),
                      pid=os.getpid(), slot=slot)
        save_json(record / "status.json", status)
        try:
            with capture_lease(slot) as env:
                status.update(capture="running", started_ns=time.monotonic_ns(), cpus=list(timing_cpus(slot)),
                              locks=[dict(fd=fd, path=name) for pid, fd, name in timing_owners() if pid == os.getpid()])
                save_json(record / "status.json", status)
                yield env
            status.update(released_ns=time.monotonic_ns(), capture=read_json(cell / "phase.json")["capture"])
            save_json(cell / "capture-resource.json", status)
            save_json(record / "status.json", status)
        except Exception as exc:
            save_json(record / "status.json", dict(status, capture="failed", reason=str(exc)))
            raise


def seal(cell, work, plan, captured):
    """Called under the timing reservation, after all registered arm clocks stop."""
    cell.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=cell.parent, prefix=".sealing-") as tmp:
        staged = Path(tmp) / "cell"
        staged.mkdir()
        raw = staged / "raw"
        shutil.copytree(work, raw, symlinks=True)
        record = dict(plan=plan, files=inventory(raw), captured=captured, sealed_ns=time.monotonic_ns())
        select(staged, "raw")
        for name in [*plan["sides"], "result.json"]:
            if name in ("", ".", "..") or Path(name).name != name:
                raise ValueError(f"invalid published cell entry {name!r}")
            (staged / name).symlink_to(Path("current") / name)
        save_json(staged / "capture-seal.json", record)
        save_json(staged / "phase.json", dict(capture="sealed" if captured else "failed",
                                             grading="disabled" if plan.get("replay_only") else
                                             ("pending" if captured else "not-run"),
                                             seal_sha256=digest_file(staged / "capture-seal.json")))
        staged.rename(cell)


def score(cell, grade):
    from campaigns.rebuttal.slots import grade_cpus, grade_lease, pinned, require_independent
    from worker_scratch import workspace
    boundary = os.environ.get("REBUTTAL_COORDINATOR_PID")
    require_independent(int(boundary) if boundary else None)
    capture_lock = capture_record(cell) / "lock"
    if capture_lock.exists():
        # The seal may already be visible while its publisher is releasing the slot.
        with capture_lock.open("r") as published:
            fcntl.flock(published, fcntl.LOCK_SH)
    with (cell / "score.lock").open("a") as lock:
        waited = False
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            waited = True
            fcntl.flock(lock, fcntl.LOCK_EX)
        seal_path = cell / "capture-seal.json"
        record = read_json(seal_path)
        status_path = cell / "phase.json"
        status = read_json(status_path)
        if status["seal_sha256"] != digest_file(seal_path):
            raise ValueError(f"{cell}: capture seal changed")
        if record["plan"].get("replay_only"):
            raise ValueError("replay-only capture cannot be graded")
        if not record["captured"]:
            return False
        if waited and status["grading"] == "failed":
            return False
        if status["grading"] == "complete":
            with pinned(grade_cpus()):
                if inventory(cell / "raw") != record["files"]:
                    raise ValueError(f"{cell}: completed capture differs from its seal")
            return True
        attempts = cell / "score-attempts"
        attempts.mkdir(exist_ok=True)
        if status["grading"] in ("running", "queued"):
            save_json(attempts / str(status["attempt"]) / "state.json",
                      dict(status, grading="interrupted", reason="previous grading worker lost its lease"))
        number = max((int(p.name) for p in attempts.iterdir() if p.name.isdecimal()), default=0) + 1
        receipt = attempts / str(number)
        receipt.mkdir()
        status.update(grading="queued", attempt=number, requested_ns=time.monotonic_ns(), pid=os.getpid())
        status.pop("started_ns", None)
        status.pop("reason", None)
        status.pop("ended_ns", None)
        save_json(receipt / "state.json", status)
        save_json(status_path, status)
        ok = False
        try:
            with grade_lease() as (lease, resource), workspace("agent-os-score-") as tmp:
                status.update(grading="running", started_ns=resource["acquired_ns"])
                save_json(receipt / "state.json", status)
                save_json(status_path, status)
                work = tmp / "cell"
                shutil.copytree(cell / "raw", work, symlinks=True)
                if inventory(work) != record["files"]:
                    raise ValueError("sealed capture contents or permissions changed")
                try:
                    os.environ["REBUTTAL_GRADE_FD"] = str(lease.fileno())
                    ok = grade(work, record["plan"])
                finally:
                    os.environ.pop("REBUTTAL_GRADE_FD", None)
                    shutil.copytree(work, receipt / "cell", symlinks=True)
            if not ok:
                status["reason"] = "original grading or paired acceptance failed"
            select(cell, (receipt / "cell").relative_to(cell))
        except Exception as exc:
            ok = False
            status["reason"] = f"{type(exc).__name__}: {exc}"
        if not ok:
            print(f"{cell}: {status['reason']}", file=sys.stderr, flush=True)
        status.update(grading="complete" if ok else "failed", ended_ns=time.monotonic_ns())
        save_json(receipt / "state.json", status)
        save_json(status_path, status)
        return ok


def state(cell):
    """A lost worker leaves its lock free. Its receipt is still available on retry."""
    path = cell / "phase.json"
    if not path.is_file():
        capture = capture_record(cell)
        if (capture / "status.json").is_file():
            with (capture / "lock").open("r") as lock:
                before = read_json(capture / "status.json")
                try:
                    fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
                except BlockingIOError:
                    return before
                if path.is_file():
                    return state(cell)
                if before["capture"] in ("running", "queued"):
                    before["capture"] = "interrupted"
                return before
        return {}
    status = read_json(path)
    if status["grading"] in ("running", "queued"):
        with (cell / "score.lock").open("r") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return status
            status = read_json(path)
            if status["grading"] in ("running", "queued"):
                status["grading"] = "interrupted"
    return status


def score_process(cell):
    env = dict(os.environ, REBUTTAL_COORDINATOR_PID=str(os.getpid()))
    for name in ("AGENT_OS_VM_RESERVED", "REBUTTAL_CAPTURE_OWNER"):
        env.pop(name, None)
    return subprocess.call([sys.executable, "-B", str(Path(__file__).with_name("score.py")), str(cell)],
                           env=env, close_fds=True, stdin=subprocess.DEVNULL) == 0


@contextmanager
def grading_queue(capture_only):
    """Only one scorer is queued for execution per campaign, irrespective of its length."""
    from campaigns.rebuttal.slots import require_independent
    require_independent()
    with ThreadPoolExecutor(max_workers=1) as pool:
        results = []
        def submit(cell):
            if not capture_only:
                results.append(pool.submit(score_process, cell))
        yield submit, results
