"""Track observed lane and provider progress and retain the process tree on a stall."""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import time
from uuid import uuid4
import zipfile

import psutil

EVENTS = ("session-clock.log", "delay.jsonl", "gateway-outputs.json", "capture.json", "trial.json")
CHECKER_PREFIX = "checker-workspace/"


def private_verdicts(workspace):
    for pattern in ("answers/*/check.json", "round-*/checks/*/*/check.json"):
        yield from workspace.glob("checker-capture-*/data/" + pattern)


def progress(data, checker_workspace=None):
    # Paired and multi-round drivers nest the same boundaries below each arm.
    # Periodic process/load samples carry no evidence of workload progress.
    events = {*EVENTS, "steps.json", "series.json", "finished.jsonl", "wakes.jsonl",
              "guest-exit", "verification.json", "result.json"}
    files = {str(path.relative_to(data)): path for path in data.rglob("*")
             if path.name in events or path.name == "check.json" or
             (path.parent.name == "fixed-divergences" and path.suffix == ".json")}
    if checker_workspace is not None:
        # checker_vm copies finished grades back after the VM exits. While it
        # runs, individual verdicts are visible in this attempt's private export.
        for path in private_verdicts(checker_workspace):
            files[CHECKER_PREFIX + str(path.relative_to(checker_workspace))] = path
    observed = {}
    for name, path in files.items():
        try:
            stat = path.stat()
        except FileNotFoundError:
            continue
        observed[name] = (stat.st_size, stat.st_mtime_ns)
    try:
        rounds = (data.parent/"waiting-rounds.jsonl").stat()
    except FileNotFoundError:
        pass
    else:
        if rounds.st_size:
            observed["../waiting-rounds.jsonl"] = (rounds.st_size, rounds.st_mtime_ns)
    return observed


def tree(proc):
    result = []
    for p in [proc, *proc.children(recursive=True)]:
        try:
            result.append(dict(pid=p.pid, name=p.name(), status=p.status(), cpu=p.cpu_times()._asdict(),
                               rss=p.memory_info().rss, threads=p.num_threads()))
        except psutil.NoSuchProcess:
            continue
    return result


def preserve_checker_verdicts(workspace, observed, archive):
    """Archive original checks that had finished when the watchdog sampled the private export."""
    root = workspace.resolve()
    verdicts = {}
    for path in private_verdicts(root):
        relative = str(path.relative_to(root))
        boundary = observed.get(CHECKER_PREFIX + relative)
        if boundary is None:
            continue
        try:
            current = path.lstat()
            if not stat.S_ISREG(current.st_mode) or path.resolve(strict=True) != path:
                continue
            if (current.st_size, current.st_mtime_ns) != boundary:
                continue
            with path.open("rb") as stream:
                raw = stream.read(current.st_size + 1)
                after = os.fstat(stream.fileno())
            if len(raw) != current.st_size or (after.st_size, after.st_mtime_ns) != boundary:
                continue
            record = json.loads(raw)
        except (OSError, RuntimeError, UnicodeDecodeError, json.JSONDecodeError):
            continue
        first = record.get("first") if isinstance(record, dict) else None
        if isinstance(first, dict) and isinstance(first.get("passed"), bool):
            verdicts[relative] = raw
    if not verdicts:
        return

    pending = archive.with_name(f".{archive.name}.{uuid4().hex}.tmp")
    try:
        with zipfile.ZipFile(pending, "x") as out:
            checksums = {}
            for relative, raw in sorted(verdicts.items()):
                out.writestr(relative, raw)
                checksums[relative] = hashlib.sha256(raw).hexdigest()
            out.writestr("manifest.json", json.dumps({"checks": checksums}, indent=2) + "\n")
        pending.replace(archive)
    finally:
        pending.unlink(missing_ok=True)


def stop_tree(proc):
    """Stop this launch only, including children which started new sessions."""
    # On Linux orphaned QEMU processes would otherwise be reparented to
    # init. Adopt during teardown only. Never waitpid(-1): a score worker
    # for an independent cell can be a sibling of this command.
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    prior = ctypes.c_int()
    adopted = (prctl(37, ctypes.byref(prior), 0, 0, 0) == 0 and not prior.value
               and prctl(36, 1, 0, 0, 0) == 0)  # PR_GET/SET_CHILD_SUBREAPER
    try:
        children = psutil.Process(proc.pid).children(recursive=True)
        until = time.monotonic() + 5
        for child in reversed(children):
            try:
                child.terminate()
            except psutil.NoSuchProcess:
                pass
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=max(0, until - time.monotonic()))
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        _, alive = psutil.wait_procs(children, timeout=max(0, until - time.monotonic()))
        for child in alive:
            try:
                child.kill()
            except psutil.NoSuchProcess:
                pass
        if alive:
            _, remaining = psutil.wait_procs(alive, timeout=5)
            if remaining:
                raise RuntimeError("workload processes still present after SIGKILL")
    finally:
        if adopted and prctl(36, 0, 0, 0, 0):
            raise OSError(ctypes.get_errno(), "restore child subreaper")


def monitored(argv, folder, stage, env, cwd, idle, limit):
    from campaigns.rebuttal.slots import capture_fds, grade_fds
    began = last = time.monotonic()
    deadline = began + limit
    data = folder / "data"
    grading = stage in ("grade", "checker")
    checker_workspace = Path(env["TMPDIR"]) if grading and env.get("TMPDIR") else None
    if grading:
        # A shared E6 budget may expire earlier than this per-arm cap.
        end_ns = int(deadline * 1_000_000_000)
        end_ns = min(end_ns, int(env.get("REBUTTAL_GRADE_DEADLINE_NS", end_ns)))
        deadline = end_ns / 1_000_000_000
        env = dict(env, REBUTTAL_GRADE_DEADLINE_NS=str(end_ns))

    def stalled(now, observed, processes):
        detail = dict(stage=stage, cause="maximum elapsed" if now >= deadline else "no progress",
                      elapsed_s=now-began, idle_s=now-last, files=observed, processes=processes)
        (folder / (stage + "-stall.json")).write_text(json.dumps(detail, indent=2))

    previous = progress(data, checker_workspace)
    with (folder / (stage + ".log")).open("wb") as log:
        now = time.monotonic()
        if now >= min(deadline, last + idle):
            stalled(now, previous, [])
            return 124
        with subprocess.Popen(argv, env=env, cwd=cwd, stdout=log, stderr=subprocess.STDOUT,
                              start_new_session=True, close_fds=True,
                              pass_fds=capture_fds(env) + grade_fds(env)) as proc:
            try:
                while True:
                    now = time.monotonic()
                    wait = min(5, deadline - now, last + idle - now)
                    if wait > 0:
                        try:
                            return proc.wait(timeout=wait)
                        except subprocess.TimeoutExpired:
                            pass
                    observed = progress(data, checker_workspace)
                    now = time.monotonic()
                    if observed != previous:
                        previous, last = observed, now
                    if now >= min(deadline, last + idle):
                        stalled(now, observed, tree(psutil.Process(proc.pid)))
                        break
            finally:
                # Popen.__exit__ waits unconditionally, including when an
                # observation or stall write raises. Clean up before it runs.
                if proc.returncode is None:
                    stop_tree(proc)
        if checker_workspace is not None:
            try:
                preserve_checker_verdicts(checker_workspace, observed, folder / (stage + "-partial-checks.zip"))
            except OSError as exc:
                log.write(f"Could not archive partial checker receipts: {exc}\n".encode())
        return 124
