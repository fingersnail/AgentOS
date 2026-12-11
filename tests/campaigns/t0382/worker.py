"""Single-process asyncio trace runtime. The HTTP peer is the local Q1 recorder."""
import asyncio
import errno
import json
import os
from pathlib import Path
import shutil
import sys
import time


class ModelPool:
    path = "/v1/messages"

    def __init__(self, port, host="127.0.0.1"):
        self.host = host
        self.port = port
        self.idle = []
        self.slots = asyncio.Semaphore(128)
        self.connections = 0
        self.transport_retries = 0

    def request_head(self, length):
        return (f"POST {self.path} HTTP/1.1\r\nHost: localhost\r\n"
                f"Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n").encode()

    async def exchange(self, body, fresh):
        if self.idle and not fresh:
            reader, writer = self.idle.pop()
        else:
            reader, writer = await asyncio.open_connection(self.host, self.port)
            self.connections += 1
        try:
            writer.write(self.request_head(len(body)))
            writer.write(body)
            await writer.drain()
            headers = await reader.readuntil(b"\r\n\r\n")
            if not headers.startswith(b"HTTP/1.1 200 ") or b"transfer-encoding: chunked\r\n" not in headers.lower():
                raise ValueError(f"invalid TraceModel response {headers[:100]!r}")
            data = bytearray()
            while size := int(await reader.readuntil(b"\r\n"), 16):
                data.extend(await reader.readexactly(size))
                if await reader.readexactly(2) != b"\r\n":
                    raise ValueError("invalid model chunk")
            if await reader.readexactly(2) != b"\r\n":
                raise ValueError("invalid final chunk")
            response = self.decode(data)
        except BaseException:
            writer.close()
            raise
        self.idle.append((reader, writer))
        return response

    @staticmethod
    def decode(data):
        return json.loads(data)

    async def request(self, history):
        body = json.dumps(dict(model="q1-trace", max_tokens=1024, messages=history,
                               tools=[dict(name="q1_effect", input_schema=dict(type="object"))]),
                          separators=(",", ":")).encode()
        return await self.send(body)

    async def send(self, body):
        # TraceModel reserves each native request by owner, protocol and body digest.
        # Keep the bytes across reconnects, including when the reply was cut short.
        async with self.slots:
            backoff = (0.025, 0.1, 0.4)
            for attempt in range(len(backoff) + 1):
                try:
                    return await self.exchange(body, fresh=attempt > 0)
                except (asyncio.IncompleteReadError, OSError) as exc:
                    if isinstance(exc, OSError) and exc.errno not in (
                        errno.ECONNRESET, errno.EPIPE, errno.ECONNABORTED, errno.ECONNREFUSED
                    ):
                        raise
                    if attempt == len(backoff):
                        raise
                    self.transport_retries += 1
                    await asyncio.sleep(backoff[attempt])

    async def close(self):
        for _, writer in self.idle:
            writer.close()
        await asyncio.gather(*(w.wait_closed() for _, w in self.idle))


def sandbox_args(root):
    lane_env = ["--setenv", "Q1_LANE_NOFILE", os.environ["Q1_LANE_NOFILE"]] if "Q1_LANE_NOFILE" in os.environ else []
    return ["bwrap", "--die-with-parent", "--unshare-all", "--new-session", "--clearenv",
           "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
           "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
           "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
           "--bind", str(root), "/work", "--chdir", "/work", "--setenv", "HOME", "/work/home", *lane_env,
           "--ro-bind", "/opt/q1/q1_effect.py", "/opt/q1/q1_effect.py"]


async def effect(root, key, ordinal, bucket):
    cmd = sandbox_args(root) + ["/usr/bin/python3", "-B", "/opt/q1/q1_effect.py", *key, str(ordinal)]
    proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE)
    try:
        data, _ = await proc.communicate()
    except asyncio.CancelledError:
        if proc.returncode is None:
            try:
                proc.kill()
            except ProcessLookupError:
                pass
        await proc.communicate()
        raise
    return checked_effect(root, key, ordinal, bucket, proc.returncode, data)


def checked_effect(root, key, ordinal, bucket, code, data):
    failed = any(e["kind"] == "work" and e["status"] == "failed" for e in bucket)
    if code != int(failed) or (root/f".q1-effect-{ordinal}").read_text() != ("failed" if failed else "ok"):
        raise RuntimeError(f"effect {key} {ordinal} exited {code}")
    return data.decode().strip(), failed


async def turn(pool, root, out, key, history, buckets, boundaries, run_effect=effect):
    history.append(dict(role="user", content="Q1_TURN " + " ".join(key)))
    (root/".q1-ticket.json").write_text(json.dumps(dict(turn=key, effects=buckets, boundaries=boundaries)))
    pending = []
    ordinal = 0
    required = sum(bool(b) or i+1 < len(buckets) for i, b in enumerate(buckets))
    while True:
        reply = await pool.request(history)
        blocks = reply["content"]
        block, = blocks
        history.append(dict(role="assistant", content=blocks))
        if block["type"] == "text":
            if block["text"] != "OK" or ordinal != required:
                raise ValueError(f"incomplete turn {key}")
            break
        expected = dict(instance=key[0], turn=key[1], ordinal=ordinal)
        if block["type"] != "tool_use" or block["name"] != "q1_effect" or block["input"] != expected or ordinal >= required:
            raise ValueError(f"unexpected effect {key} {ordinal}")
        value, failed = await run_effect(root, key, ordinal, buckets[ordinal])
        history.append(dict(role="user", content=[dict(type="tool_result", tool_use_id=block["id"],
                                                       content=value, is_error=failed)]))
        ordinal += 1
    for i in range(ordinal):
        span = root/f".q1-spans-{i}.json"
        detail = json.loads(span.read_bytes())
        planned = [(e["segment_id"], e["duration_ms"], e["status"]) for e in buckets[i] if e["kind"] == "work"]
        actual = [(e["segment_id"], e["duration_ms"], e["status"]) for e in detail["tools"]]
        if detail["turn"] != list(key) or detail["ordinal"] != i or planned != actual:
            raise ValueError(f"incorrect interval receipt {key} {i}")
        pending = detail["pending"]
        shutil.move(span, out/span.name)
        receipt = root/f".q1-effect-{i}"
        shutil.move(receipt, out/receipt.name)
    if pending:
        await asyncio.sleep(max(0, (max(t[2] for t in pending)-time.monotonic_ns())/1e9))


async def replay(config, out, port, *, model_host="127.0.0.1", pool_type=ModelPool, sandbox_type=None):
    pool = pool_type(port, model_host)
    arrivals = config["arrivals"]
    entered = {(a[1], a[2]): asyncio.Event() for a in arrivals}
    # Each owner consumes turns in the frozen order, even when a predecessor is deferred.
    agendas = {tuple(owner): [] for owner in config["owners"]}
    delivered = [asyncio.Future() for _ in arrivals]
    for i, row in enumerate(arrivals):
        agendas[row[1], row[3]].append(i)
    remaining = len(arrivals)
    drained = asyncio.Event()
    if not remaining:
        drained.set()
    with (out/"wakes.jsonl").open("x") as wakes, (out/"finished.jsonl").open("x") as finishes:
        async def publish(i, row):
            due = start + row[0]*1_000_000
            await asyncio.sleep(max(0, (due-time.monotonic_ns())/1e9))
            if (row[1], row[6]) in entered:
                await entered[row[1], row[6]].wait()
            delivered[i].set_result(time.monotonic_ns())

        async def run_agenda(number, agenda, run_effect):
            nonlocal remaining
            history = []
            root = Path("/work")/str(number)
            previous = None
            if agenda:
                (root/"home").mkdir(parents=True)
            for i in agenda:
                published = await delivered[i]
                due, scope, tid, owner, msg, step, source = arrivals[i]
                first = time.monotonic_ns()
                key = scope, tid
                entered[key].set()
                wake = dict(kind="wake", instance=scope, turn_id=tid, agent_id=owner,
                            planned_ns=start+due*1_000_000, published_ns=published, step_ns=first,
                            elapsed_ns=first-published, previous_end_ns=previous if previous and previous>published else None,
                            trigger_message_id=msg, trigger_step_id=step, arrival_dependency=config["dependencies"][i])
                wakes.write(json.dumps(wake)+"\n")
                dest = out/f"turn-{i}"
                dest.mkdir()
                await turn(pool, root, dest, key, history, config["effects"][i], config["boundaries"][i], run_effect)
                previous = time.monotonic_ns()
                finishes.write(json.dumps(dict(instance=scope, turn_id=tid, delivered=published, finished=previous))+"\n")
                remaining -= 1
                if remaining == 0:
                    drained.set()
        async def agent(number, agenda):
            if sandbox_type is None:
                await run_agenda(number, agenda, effect)
            else:
                async with sandbox_type() as sandbox:
                    await run_agenda(number, agenda, sandbox.effect)
            await drained.wait()
        start = time.monotonic_ns()
        try:
            async with asyncio.TaskGroup() as group:
                for number, agenda in enumerate(agendas.values()):
                    group.create_task(agent(number, agenda))
                for i, row in enumerate(arrivals):
                    group.create_task(publish(i, row))
            end = time.monotonic_ns()
        finally:
            await pool.close()
    return dict(start_ns=start, end_ns=end, completed_turns=len(arrivals), agents=len(agendas),
                connections=pool.connections, transport_retries=pool.transport_retries,
                tool_replay_behavior="recorded-tool-overlap-v1")


if __name__ == "__main__":
    folder = Path("/measure")
    result = asyncio.run(replay(json.loads(Path("/driver/plan.json").read_bytes()), folder, int(sys.argv[1])))
    (folder/"linux-summary.json").write_text(json.dumps(result)+"\n")
