#!/usr/bin/env python3
"""Serve two session-local execution tools using newline-delimited MCP stdio."""
import argparse
import asyncio
import json
import os
import sys
import uuid

from clients import SESSION_TIMEOUT_MAX, SESSION_TIMEOUT_MIN
from interpreters import Interpreter

INDEX = {"type": "integer", "minimum": 0}
TRACE = {"type": "object", "properties": {"lane": INDEX, "round": INDEX,
         "sessions": {"type": "array", "items": INDEX}}, "required": ["lane", "round", "sessions"],
         "additionalProperties": False}
SCHEMA = {"type": "object", "properties": {
    "code": {"type": "string", "description": "Foreground source code for this session."},
    "job_lifetime_ms": {"type": "integer", "minimum": 1,
                        "description": "Total execution budget of a replay job across foreground waits."},
    "resume": {"type": "string", "description": "Collect a running job in this session with empty code."},
    "timeout": {"type": "number", "minimum": SESSION_TIMEOUT_MIN, "maximum": SESSION_TIMEOUT_MAX}, "replay": TRACE},
    "required": ["code"], "additionalProperties": False}
TOOLS = [{"name": name, "description": f"Run {name} code in the session's persistent {name} process.",
          "inputSchema": SCHEMA} for name in ("shell", "python")]
VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")


class Activity:
    """One interpreter, one execution and one deadline, even across repeated reads."""

    def __init__(self, worker):
        self.worker = worker
        self.task = None
        self.reading = False

    async def close(self):
        if self.task is not None:
            self.task.cancel()
            await asyncio.gather(self.task, return_exceptions=True)
            self.task = None

    async def call(self, args, timeout, receipt):
        if self.reading:
            raise ValueError("concurrent interpreter read")
        if "resume" in args:
            if self.task is None or args != {"code": "", "resume": self.token}:
                raise ValueError("invalid interpreter continuation")
        elif self.task is not None:
            raise ValueError("previous job has not been collected")
        elif "job_lifetime_ms" in args:
            lifetime = args["job_lifetime_ms"]
            if type(lifetime) is not int or lifetime <= timeout * 1000 or "replay" not in receipt:
                raise ValueError("invalid replay job lifetime")
            # Return a live receipt before the client's own transport deadline.
            self.wait = timeout - min(5, timeout / 10)
            self.token = uuid.uuid4().hex
            receipt.update(activity=self.token, foreground_s=timeout)
            self.task = asyncio.create_task(self.worker.execute(args["code"], lifetime / 1000, receipt=receipt))
        else:
            self.reading = True
            try:
                return await self.worker.execute(args["code"], timeout, receipt=receipt)
            finally:
                self.reading = False
        self.reading = True
        try:
            done, _ = await asyncio.wait([self.task], timeout=self.wait)
            if not done:
                return dict(activity=self.token, reason="running", exit_code=None, output="")
            task, self.task = self.task, None
            return dict(task.result(), activity=self.token)
        except asyncio.CancelledError:
            await self.close()
            raise
        finally:
            self.reading = False


async def serve(cwd, stats, warm_python=False):
    reader = asyncio.StreamReader(limit=2**21)
    await asyncio.get_running_loop().connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin)
    workers = {tool["name"]: Interpreter(tool["name"], cwd, stats, warm_python) for tool in TOOLS}
    activities = {name: Activity(worker) for name, worker in workers.items()}
    pending = {}
    server_session = uuid.uuid4().hex

    def reply(key, **payload):
        print(json.dumps(dict(jsonrpc="2.0", id=key, **payload)), flush=True)

    async def execute(key, params):
        try:
            activity = activities[params["name"]]
            args = params["arguments"]
            code, timeout = args["code"], args.get("timeout", 30)
            if (not isinstance(code, str) or "\x00" in code or type(timeout) not in (int, float)
                    or not SESSION_TIMEOUT_MIN <= timeout <= SESSION_TIMEOUT_MAX):
                raise ValueError("invalid code or timeout")
            receipt = dict(server_session=server_session, request_id=key, timeout_explicit="timeout" in args)
            if "replay" in args:
                replay = args["replay"]
                if (not isinstance(replay, dict) or set(replay) != {"lane", "round", "sessions"}
                        or not isinstance(replay["sessions"], list)
                        or any(type(v) is not int or v < 0 for v in (replay["lane"], replay["round"], *replay["sessions"]))):
                    raise ValueError("invalid replay coordinates")
                receipt["replay"] = replay
            data = await activity.call(args, timeout, receipt)
            reply(key, result={"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False)}],
                               "isError": bool(data["exit_code"])})
        except (KeyError, ValueError, TypeError) as exc:
            reply(key, error={"code": -32602, "message": str(exc)})
        except asyncio.CancelledError:
            reply(key, error={"code": -32800, "message": "interrupted"})
        finally:
            pending.pop(key, None)

    try:
        while line := await reader.readline():
            msg = json.loads(line)
            key, method, params = msg.get("id"), msg.get("method"), msg.get("params", {})
            if method == "notifications/cancelled":
                task = pending.get(params.get("requestId"))
                if task:
                    task.cancel()
            elif key is None:
                continue
            elif method == "initialize":
                version = params.get("protocolVersion")
                reply(key, result=dict(protocolVersion=version if version in VERSIONS else VERSIONS[0],
                                       capabilities={"tools": {}}, serverInfo={"name": "session", "version": "1"}))
            elif method == "tools/list":
                reply(key, result={"tools": TOOLS})
            elif method in ("ping", "resources/list", "resources/templates/list", "prompts/list"):
                field = {"resources/list": "resources", "resources/templates/list": "resourceTemplates",
                         "prompts/list": "prompts"}.get(method)
                reply(key, result={field: []} if field else {})
            elif method == "tools/call":
                pending[key] = asyncio.create_task(execute(key, params))
            else:
                reply(key, error=dict(code=-32601, message="method not found"))
    finally:
        tasks = list(pending.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        await asyncio.gather(*(a.close() for a in activities.values()))
        await asyncio.gather(*(w.close() for w in workers.values()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--cwd", default=os.getcwd())
    parser.add_argument("--stats")
    opts = parser.parse_args()
    asyncio.run(serve(opts.cwd, opts.stats))
