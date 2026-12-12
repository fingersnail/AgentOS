"""Host fixtures for release M8 guests. SLIRP exposes loopback as 10.0.2.2."""
import asyncio
from collections import Counter
from contextlib import asynccontextmanager, contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import subprocess
import sys

from benchmarks.core import ROOT, require
from m8.release import digest, save
from q1.terminal_fixed import provider, provider_conflicts


@contextmanager
def count_accept_errors(server, folder):
    loop = asyncio.get_running_loop()
    previous = loop.get_exception_handler()
    listener_fd = server.sockets[0].fileno()
    counts = Counter()

    def report(loop, context):
        sock = context.get("socket")
        error = context.get("exception")
        if (context.get("message") == "socket.accept() out of system resource"
                and sock is not None and sock.fileno() == listener_fd and isinstance(error, OSError)):
            counts[error.errno] += 1
            if counts[error.errno] > 1:
                return
        if previous is None:
            loop.default_exception_handler(context)
        else:
            previous(loop, context)

    loop.set_exception_handler(report)
    try:
        yield
    finally:
        loop.set_exception_handler(previous)
        if counts:
            save(folder / "accept-errors.json", counts)
    if counts:
        raise RuntimeError(f"host listener failed to accept connections: {dict(counts)}")


@asynccontextmanager
async def fixture(case, folder, samples, accepted=None):
    if case.peer in ("tool", "chunks", "organizer", "append"):
        path = folder / "script.json"
        if case.peer == "tool":
            script = [dict(tool_calls=[dict(id="m8-clock", name="clock.now", arguments="{}")]), dict(text="done")]
        elif case.peer == "chunks":
            script = [dict(text=["x"] * samples)]
        elif case.peer == "organizer":
            script = [dict(text="organized")]
        else:
            path = ROOT / "tests/m8/append.mjs"
        if case.peer != "append":
            save(path, script)
        with (folder / "provider.log").open("wb") as log:
            proc = await asyncio.create_subprocess_exec("node", ROOT/"tests/mock-model.mjs", path,
                       "--port", "0", "--record", folder/"requests.jsonl", stdout=asyncio.subprocess.PIPE, stderr=log)
            try:
                line = await asyncio.wait_for(proc.stdout.readline(), 10)
                match = re.fullmatch(rb"mock model listening at http://127.0.0.1:(\d+)/v1/chat/completions\s*", line)
                require(match is not None, "本地模型服务启动失败")
                port = int(match[1])
                yield f"MODEL_BASE_URL=http://10.0.2.2:{port}/v1\nMODEL_NAME=mock\n", {}
            finally:
                if proc.returncode is None:
                    proc.terminate()
                await proc.wait()
        return
    if case.peer == "fixed-model":
        with provider(folder, folder):
            yield (folder/"boot.conf").read_text() + "MODEL_IN_FLIGHT=128\nOBJECT_GC=1\n", {}
        return
    if case.peer not in ("upload", "echo"):
        yield "", {}
        return
    seen = dict(opened=0, active=0, peak=0, exchanges=0, alone=0, with_idle=0, talking_connections=0)
    writers = set()

    async def handle(reader, writer):
        writers.add(writer)
        seen["opened"] += 1
        seen["active"] += 1
        seen["peak"] = max(seen["peak"], seen["active"])
        if accepted is not None and seen["active"] == 1025:
            accepted.set()
        talked = False
        try:
            while True:
                if case.peer == "upload":
                    await reader.readexactly(512 * 1024)
                    writer.write(b"\x01")
                else:
                    data = await reader.readexactly(1)
                    writer.write(data)
                    if not talked:
                        talked = True
                        seen["talking_connections"] += 1
                    if seen["active"] == 1:
                        seen["alone"] += 1
                    elif seen["active"] >= 1025:
                        seen["with_idle"] += 1
                await writer.drain()
                seen["exchanges"] += 1
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            seen["active"] -= 1
            writers.discard(writer)
            writer.close()

    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft != hard:
        resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    if case.peer == "echo" and hard != resource.RLIM_INFINITY:
        # /proc enumeration opens one fd, which also accounts for the new listener.
        require(hard >= 1025 + len(os.listdir("/proc/self/fd")),
                f"host open-file limit {hard} cannot hold 1025 echo connections")
    server = await asyncio.start_server(handle, "127.0.0.1", 0, backlog=128)
    async with server:
        port = server.sockets[0].getsockname()[1]
        with count_accept_errors(server, folder):
            try:
                barrier = "M8_ECHO_ACCEPT=serial\n" if accepted is not None else ""
                yield f"M8_PEER_HOST=10.0.2.2\nM8_PEER_PORT={port}\n{barrier}", seen
            finally:
                for writer in tuple(writers):
                    writer.close()


def check_peer(case, folder, seen, bins):
    if case.peer in ("chunks", "tool", "organizer", "append"):
        requests = [json.loads(line) for line in (folder/"requests.jsonl").read_text().splitlines()]
        if case.peer == "chunks":
            require(len(requests) == 1 and requests[0].get("stream") is True, "没有通过 SSE 接收模型块")
            require(sum(bins["chunk_cpu_ns"].values()) == len(json.loads((folder/"script.json").read_text())[0]["text"]),
                    "客户机报告的块数与提供方发送的块数不符")
        elif case.peer == "append":
            measured = sum(bins["append_ns"].values())
            require(requests and all(row.get("stream") is True for row in requests)
                    and len(requests) <= measured <= len(requests) * 32,
                    "逐次可见性记录与提供方的流式调用数量不符")
        elif case.peer == "organizer":
            require(len(requests) == 1, f"初始化后内容未变，提供方共收到 {len(requests)} 次请求")
        else:
            require(len(requests) == 2, f"一次工具回合应有两次请求，实际 {len(requests)}")
            messages = requests[1]["messages"]
            calls = [call for m in messages if m["role"] == "assistant" for call in m.get("tool_calls", [])
                     if call["id"] == "m8-clock" and call["function"]["name"] == "clock.now"]
            results = [m for m in messages if m["role"] == "tool" and m.get("tool_call_id") == "m8-clock" and m.get("content")]
            require(len(calls) == len(results) == 1, "提供方未见配对的 clock.now 调用和返回")
            def one(field):
                require(sum(bins[field].values()) == 1, f"{field} 每场应有一个读数")
                return next(iter(bins[field]))
            require(one("net_turn_ns") == one("gross_turn_ns") - one("model_wait_ns"), "模型等待扣除不符")
            require(one("step_publications") == one("dirty_steps") > 0, "每个脏步应各发布一次")
    if case.peer == "replay":
        proof = json.loads((folder/"peer.json").read_text())
        total = 0
        for window in proof["windows"]:
            require(window["first"] == total and window["history"] == 1000
                    and window["baseline"] == window["overlap"] > 0, "重连窗口的数量或顺序不符")
            if proof.get("schema", 1) == 2:
                progress = window["historyAtLive"]
                require(len(progress) == window["deferred"] == window["overlap"]
                        and all(isinstance(n, int) and 0 <= n <= 1000 for n in progress)
                        and sorted(progress) == progress
                        and (progress[0], progress[-1]) == (window["firstOverlap"], window["lastOverlap"]),
                        "两条连接收到的投影数或浏览器记录的历史进度不符")
            else:
                require(0 < window["firstOverlap"] <= window["lastOverlap"] < 1000,
                        "旧版浏览器回放见证不完整")
            total += window["overlap"]
        require(proof["initialHistory"] == 1000 and total == proof["baseline"] == proof["overlap"]
                and total == sum(bins["alone_ns"].values()) == sum(bins["during_replay_ns"].values()),
                "浏览器观测数与客户机投影样本不符")
        # Both guest versions check every write by sequence number and by the
        # reconnect's actual completed history writes (strictly 1..999).
        require(bins["projection_order_errors"] == {0: total}
                and bins["replayed_outputs"] == {1000: total},
                "客户机在实际套接字写出时的投影顺序、重叠或回放数不符")
    elif case.peer == "upload":
        require(seen["exchanges"] == sum(bins["upload_ns"].values()), f"宿主只收到 {seen['exchanges']} 次完整上传")
    elif case.peer == "echo":
        require(seen["talking_connections"] == 1 and seen["peak"] >= 1025 and seen["alone"] == sum(bins["alone_ns"].values())
                and seen["with_idle"] == sum(bins["with_idle_ns"].values()),
                f"宿主观测连接峰值 {seen['peak']}、读写 {seen['exchanges']} 次")


async def websocket_peer(case, folder, port, nonce, timeout, samples):
    """Run the external browser through the same gateway as an interactive client."""
    if case.peer == "replay":
        script = ROOT / "tests/m8/replay.mjs"
        arguments = [str(port), nonce, str(folder/"peer.json"), str(timeout), str(samples)]
    else:
        from q1.terminalbench import CACHE, catalog, scale_batch
        from q1.workloads import request
        assigned = scale_batch(catalog(CACHE), None, 17, 128)
        save(folder/"tasks.json", [request(task, i, 0, True) for i, task in enumerate(assigned)])
        script = ROOT / "tests/m8/gateway.mjs"
        arguments = [str(port), str(folder/"tasks.json"), str(folder/"replies.json"), str(timeout)]
    with (folder/"browser.log").open("wb") as log:
        child = await asyncio.create_subprocess_exec("node", script, *arguments, stdout=log, stderr=log)
        try:
            code = await asyncio.wait_for(child.wait(), timeout)
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()
        require(code == 0, "网关对端失败，见 browser.log")
    if case.peer == "fixed-model":
        return assigned


def worker_finals(trace, task_names, replies):
    from q1.delay_audit import FIXED_TASK_PLANS, fixed_gateway_counts
    from q1.provider_trace import arrival_order
    expected = Counter(task_names)
    plans = {name: FIXED_TASK_PLANS[name] | {"max_final_replies": 1} for name in expected}
    # Shards may finish writing out of order. Preserve every original arrival
    # and pair each final with the message identity returned by the gateway.
    with trace.open() as stream:
        arrivals = sorted((json.loads(line) for line in stream if line.strip()), key=arrival_order)
    return fixed_gateway_counts(arrivals, expected, plans, replies)["final_reply_distribution"]


def gateway_quality(results):
    counts = dict(first_passed=0, reference_equal=0, valid_outputs=0)
    for result in results:
        first = result["passed"] is True
        equal = result["reference_equal"] is True
        counts["first_passed"] += int(first)
        counts["reference_equal"] += int(equal)
        # The fixed oracle rechecks the saved submission after a first failure.
        counts["valid_outputs"] += int(equal and (first or result.get("after_recheck") is True))
    return counts


def grade_gateway(folder, assigned, *, deferred=False):
    from q1.grading import assess
    from q1.workloads import reply_content
    rows = json.loads((folder/"replies.json").read_text())
    require(len(rows) == 128 and [row["id"] for row in rows] == list(range(128)), "网关未返回 128 个独立任务")
    trace = folder/"provider.jsonl"
    require(trace.is_file() and trace.stat().st_size, "固定提供方没有请求记录")
    conflicts = len(provider_conflicts(trace))
    if not conflicts:
        save(folder/"worker-finals.json", worker_finals(trace, (task.name for task in assigned), rows))
    def grade(entry):
        i, (task, row) = entry
        return assess(task, reply_content(row["reply"]), folder/"grades"/str(i), fixed=True, resume=deferred)

    entries = enumerate(zip(assigned, rows, strict=True))
    if deferred:
        from q1.grade_pool import checked_map
        results = checked_map(grade, entries, task_name=lambda entry: entry[1][0].name)
    else:
        results = map(grade, entries)
    return gateway_quality(results) | {"http409": conflicts}



def gateway_toolbox(directory):
    pack = os.environ.get("AGENT_OS_LINUX_TOOLS")
    tools = Path(pack) if pack else directory/"toolbox"
    if not pack:
        subprocess.run([sys.executable, "-B", ROOT/"tests/host/linux/toolbox.py", tools], check=True)
    files = {name: (tools/name).resolve(strict=True) for name in ("linux-tools.json", "linux-tools.pack")}
    save(directory/"toolbox.json", {name: dict(path=str(path), sha256=digest(path)) for name, path in files.items()})
    return [arg for name, path in files.items() for arg in ("--file", f"{name}={path}")]


def linux_inputs(case, nonce, folder):
    if case.name == "file-read":
        payload = hashlib.shake_256(nonce).digest(4096)
        path = folder / "m8-ro.bin"
        path.write_bytes(payload)
        tag = int.from_bytes(hashlib.sha256(payload).digest()[:8], "little")
        return ["--file", "m8-ro.bin=" + str(path)], {"read_tag": tag}
    if case.name == "fork":
        return [], {"exit_status": 1 + nonce[0] % 125, "stdout_tag": int.from_bytes(nonce[:8], "little")}
    return [], {}


def check_witnesses(bins, expected):
    for field, value in expected.items():
        require(set(bins[field]) == {value}, f"{field} 期望 {value}，实际 {sorted(bins[field])[:8]}")
