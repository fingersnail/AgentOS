"""Schedule trace arrivals inside the measured Linux process tree."""
import asyncio
from contextlib import contextmanager
import json
import os
import select
import shutil
import signal
from pathlib import Path
import time


@contextmanager
def client_stdin(payload):
    if payload is None:
        yield asyncio.subprocess.DEVNULL
    elif len(payload) > select.PIPE_BUF:
        # An unusually long identifier needs a concurrent reader to drain the pipe.
        yield asyncio.subprocess.PIPE
    else:
        # Subprocess setup can resume long after exec during a burst. Give
        # Codex both its input and EOF before starting the client. One atomic
        # write fits in an empty pipe even with the smallest Linux pipe size.
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as reader:
            with os.fdopen(write_fd, "wb") as writer:
                writer.write(payload)
            yield reader


async def launch_client(stopping, *args, **kwargs):
    # The subprocess can run well before asyncio hands back its handle. A
    # sibling failure in that interval must not skip the spawn/reap journal.
    owner = asyncio.current_task()

    async def start():
        if owner.cancelling() or stopping.is_set():
            raise asyncio.CancelledError
        requested = time.monotonic_ns()
        return requested, await asyncio.create_subprocess_exec(*args, **kwargs)

    launch = asyncio.create_task(start())
    cancelled = None
    while not launch.done():
        try:
            await asyncio.shield(launch)
        except asyncio.CancelledError as exc:
            cancelled = exc
    requested, proc = launch.result()
    return requested, proc, cancelled


def cancel_client(proc):
    # Popen.kill() polls first. If the child just exited, that poll can
    # consume its status before asyncio's watcher and turn it into 255.
    # Pin the process for signalling and leave waitpid to asyncio.
    try:
        fd = os.pidfd_open(proc.pid)
        try:
            # A watcher may already have reaped the child before its callback.
            # Check ownership without reaping or signalling a recycled PID.
            if os.waitid(os.P_PIDFD, fd, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
                signal.pidfd_send_signal(fd, signal.SIGKILL)
        finally:
            os.close(fd)
    except (ChildProcessError, ProcessLookupError):
        return
    except (AttributeError, OSError):
        # Keep cancellation working without pidfd support or spare descriptors.
        proc.kill()


async def replay(plan, out, work=Path("/work"), entry=Path("/driver/trace-entry")):
    arrivals = plan["arrivals"]
    entered = {(r[1], r[2]): asyncio.Event() for r in arrivals}
    owners = {(r[1], r[3]) for r in arrivals}
    locks = {key: asyncio.Lock() for key in owners}
    directories = {}
    for i, key in enumerate(sorted(owners)):
        root = work/str(i)
        (root/"home").mkdir(parents=True)
        (root/"cwd").mkdir()
        directories[key] = root
    previous = {}
    sessions = {}
    stopping = asyncio.Event()
    start = time.monotonic_ns()
    with ((out/"wakes.jsonl").open("x", buffering=1) as wakes,
          (out/"finished.jsonl").open("x", buffering=1) as finishes,
          (out/"client-lifecycle.jsonl").open("x", buffering=1) as clients):
        async def deliver(index, release):
            due_ms, scope, turn, agent, message, step, source = release
            await asyncio.sleep(max(0, (start + due_ms * 1_000_000 - time.monotonic_ns()) / 1e9))
            if (scope, source) in entered:
                await entered[scope, source].wait()
            published = time.monotonic_ns()
            owner = scope, agent
            async with locks[owner]:
                if stopping.is_set():
                    raise asyncio.CancelledError
                prior = previous.get(owner)
                root = directories[owner]
                cwd = root/"cwd"
                dest = out/f"turn-{index}"
                dest.mkdir()
                effects = plan["effects"][index]
                ticket = dict(turn=[scope, turn], effects=effects, boundaries=plan["boundaries"][index])
                (cwd/".q1-ticket.json").write_text(json.dumps(ticket))
                argv = list(plan["argv"])
                if prior is not None:
                    if plan["cli"] == "codex":
                        argv[-1:] = ["resume", "--last", "-"]
                    elif plan["cli"] == "dsh":
                        argv.extend(["--session-id", sessions[owner]])
                    else:
                        argv.append("--continue")
                prompt = f"Q1_TURN {scope} {turn}"
                if plan["cli"] in ("claude", "dsh"):
                    # Claude --print times out if a busy dispatcher fills stdin after startup.
                    argv.append(prompt)
                    payload = None
                else:
                    payload = (prompt + "\n").encode()
                env = dict(os.environ, HOME=str(root/"home"), CODEX_HOME=str(root/"home"/".codex"))
                if plan["cli"] == "dsh":
                    env["DSH_HOME"] = str(root/"home"/".dsh")
                (root/"home"/".codex").mkdir(exist_ok=True)
                with (dest/"stderr").open("w") as err, client_stdin(payload) as stdin:
                    requested, proc, cancelled = await launch_client(
                        stopping,
                        entry, dest/"stdout", *argv, env=env, cwd=cwd,
                        stdin=stdin, stdout=asyncio.subprocess.PIPE, stderr=err)
                client = dict(instance=scope, turn_id=turn, pid=proc.pid)
                try:
                    # at_ns records when the handle became available to the
                    # dispatcher. The entry timestamp comes from the child.
                    clients.write(json.dumps(dict(client, event="spawn", requested_ns=requested,
                                                  at_ns=time.monotonic_ns()))+"\n")
                    if cancelled is not None:
                        # Reap in finally without publishing a wake or releasing dependents.
                        raise cancelled
                    if proc.stdin is not None:
                        proc.stdin.write(payload)
                        proc.stdin.close()
                    first = int(await proc.stdout.readline())
                    entered[scope, turn].set()
                    row = dict(kind="wake", instance=scope, turn_id=turn, agent_id=agent,
                               trigger_message_id=message, trigger_step_id=step,
                               published_ns=published, previous_end_ns=prior if prior and prior > published else None,
                               step_ns=first, elapsed_ns=first-published)
                    wakes.write(json.dumps(row)+"\n")
                    code = await proc.wait()
                finally:
                    if proc.returncode is None:
                        try:
                            cancel_client(proc)
                        except ProcessLookupError:
                            pass
                        await proc.wait()
                    clients.write(json.dumps(dict(client, event="reap", at_ns=time.monotonic_ns(),
                                                  returncode=proc.returncode))+"\n")
                end = time.monotonic_ns()
                if code:
                    raise RuntimeError(f"{plan['cli']} exited {code} in {dest}; see stdout and stderr")
                if plan["cli"] == "dsh":
                    with (dest/"stdout").open() as stream:
                        session = next((e["sessionId"] for e in map(json.loads, stream) if e["type"] == "session"), None)
                    if not session or sessions.setdefault(owner, session) != session:
                        raise ValueError(f"{turn}: dsh failed to retain the owner session")
                outstanding = []
                for n, bucket in enumerate(effects):
                    if bucket or n + 1 < len(effects):
                        receipt = cwd/f".q1-effect-{n}"
                        failed = any(e["kind"] == "work" and e.get("status") == "failed" for e in bucket)
                        expected = "failed" if failed else "ok"
                        actual_state = receipt.read_text() if receipt.is_file() else None
                        if actual_state != expected:
                            raise ValueError(f"{scope}/{turn} ({dest.name}): native effect {n} "
                                             f"expected {expected!r}, got {actual_state!r}")
                        shutil.move(receipt, dest/receipt.name)
                        spans = cwd/f".q1-spans-{n}.json"
                        detail = json.loads(spans.read_bytes())
                        planned = [(e["segment_id"], e["duration_ms"], e["status"]) for e in bucket if e["kind"] == "work"]
                        actual = [(e["segment_id"], e["duration_ms"], e["status"]) for e in detail["tools"]]
                        if detail["turn"] != [scope, turn] or detail["ordinal"] != n or actual != planned:
                            raise ValueError(f"{turn}: incorrect native tool intervals in bucket {n}")
                        outstanding = detail["pending"]
                        shutil.move(spans, dest/spans.name)
                deadline = max((timer[2] for timer in outstanding), default=end)
                if deadline > end:
                    await asyncio.sleep(max(0, deadline - time.monotonic_ns()) / 1e9)
                    end = time.monotonic_ns()
                previous[owner] = end
                finishes.write(json.dumps(dict(instance=scope, turn_id=turn, delivered=published, finished=end))+"\n")

        async def run_turn(index, row):
            try:
                await deliver(index, row)
            except Exception:
                # TaskGroup cancels siblings in a later callback. Hundreds of
                # queued launches can reach exec before that callback runs.
                stopping.set()
                raise

        async with asyncio.TaskGroup() as group:
            for index, row in enumerate(arrivals):
                group.create_task(run_turn(index, row))
    return dict(start_ns=start, end_ns=max(previous.values(), default=start), completed_turns=len(arrivals),
                tool_replay_behavior="recorded-tool-overlap-v1")


if __name__ == "__main__":
    folder = Path("/measure")
    data = asyncio.run(replay(json.loads(Path("/driver/plan.json").read_bytes()), folder))
    (folder/"linux-summary.json").write_text(json.dumps(data)+"\n")
