import contextlib
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
from pathlib import Path
import re
import select
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from chat import ChatCompletions, KeyFileError
from forward import Handler, LoopbackResponses, Server, encode


MODEL = "fixture-model"
PROMPT = "synthetic private input"
REPLY = "synthetic private reply"
CHAT = dict(model=MODEL, messages=[dict(role="user", content=PROMPT)])
USAGE = dict(input_tokens=5, output_tokens=3, input_tokens_details=dict(cached_tokens=2))
COMPLETE = dict(type="response.completed", response=dict(usage=USAGE))


@contextlib.contextmanager
def serving(server):
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
    with server:
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        srv = self.server
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        srv.seen.append((self.path, dict(self.headers), body))
        if getattr(srv, "disconnect", False):
            self.close_connection = True
            return
        status = getattr(srv, "status", 200)
        self.send_response(status)
        if status != 200:
            self.send_header("Retry-After", "7")
            self.end_headers()
            self.wfile.write(b"upstream-private-error")
            return
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in srv.events:
            self.wfile.write(b"data: " + encode(event) + b"\n\n")
            self.wfile.flush()
            if getattr(srv, "gate", None):
                srv.first.set()
                srv.gate.wait(5)


def fixture():
    srv = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    srv.seen = []
    srv.events = [dict(type="response.output_text.delta", delta=REPLY), COMPLETE]
    return srv


@contextlib.contextmanager
def launched(directory, upstream_port, max_calls, upstream=None):
    config = directory / "guest.conf"
    command = [sys.executable, "-B", str(Path(__file__).with_name("forward.py")), "--listen-port", "0",
               *(upstream or ["--responses-port", str(upstream_port)]), "--model", MODEL,
               "--results", str(directory / "metrics"), "--max-calls", str(max_calls), "--config-out", str(config)]
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
        try:
            if not select.select([process.stdout], [], [], 10)[0]:
                raise RuntimeError("forwarder did not start")
            match = re.fullmatch(r"HTTP 127\.0\.0\.1:(\d+)  HTTPS 127\.0\.0\.1:(\d+)\n", process.stdout.readline())
            if not match:
                raise RuntimeError("expected loopback HTTP and HTTPS listeners")
            yield config, int(match[1])
        finally:
            process.terminate()
            try:
                extra, errors = process.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()
                raise RuntimeError("forwarder did not stop") from None
        if process.returncode or extra or errors:
            raise RuntimeError("forwarder returned an error or unexpected log output")


class ForwardTest(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.directory = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        self.listeners = self.stack.enter_context(contextlib.ExitStack())
        self.up = self.listeners.enter_context(serving(fixture()))
        self.fwd = self.listeners.enter_context(serving(Server(
            0, MODEL, LoopbackResponses(self.up.server_port), self.directory, 2, max_calls=4)))

    def post(self, chat, *, auth=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.fwd.server_port, timeout=5)
        self.addCleanup(conn.close)
        headers = {"Cookie": "guest-cookie", "ChatGPT-Account-Id": "guest-account",
                   "Content-Type": "application/json", "Connection": "close"}
        headers.update({"Authorization": f"Bearer {self.fwd.guest_key}"} if auth is None else auth)
        conn.request("POST", "/v1/chat/completions", encode(chat), headers)
        return conn.getresponse()

    def test_new_connection_disables_nagle_on_both_legs(self):
        options = {}
        handle = Handler.do_POST
        send = http.client.HTTPConnection.send

        def handle_checked(handler):
            options["accepted"] = handler.connection.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY)
            return handle(handler)

        def send_checked(connection, data):
            result = send(connection, data)
            if connection.port == self.up.server_port:
                options["upstream"] = connection.sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY)
            return result

        with patch.object(Handler, "do_POST", handle_checked), patch.object(http.client.HTTPConnection, "send", send_checked):
            with self.post(CHAT) as response:
                self.assertEqual(response.status, 200)
                response.read()
        self.assertEqual(options, {"accepted": 1, "upstream": 1})

    def test_messages_and_tools(self):
        fn = {"name": "read_text", "description": "read a file",
              "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}
        call = {"id": "call_7", "type": "function", "function": {"name": "read_text", "arguments": "{}"}}
        chat = dict(model=MODEL, messages=[dict(role="system", content="rules"), *CHAT["messages"],
                                          dict(role="assistant", content=None, tool_calls=[call]),
                                          dict(role="tool", tool_call_id="call_7", content="file content"),
                                          dict(role="system", content="later")],
                    tools=[{"type": "function", "function": fn}], prompt_cache_key="prefix")
        r = self.post(chat)
        self.assertEqual(r.status, 200)
        answer = json.load(r)
        self.assertEqual(answer["choices"][0]["message"]["content"], REPLY)
        self.assertEqual(answer["usage"]["prompt_tokens_details"]["cached_tokens"], 2)
        path, headers, body = self.up.seen[0]
        self.assertEqual(path, "/v1/responses")
        self.assertFalse({"authorization", "cookie", "chatgpt-account-id"} & {h.lower() for h in headers})
        self.assertEqual(body["instructions"], "rules")
        self.assertEqual(body["input"], [*CHAT["messages"], dict(type="function_call", call_id="call_7",
                         name="read_text", arguments="{}"), dict(type="function_call_output", call_id="call_7",
                         output="file content"), dict(role="developer", content="later")])
        self.assertEqual(body["tools"], [dict(type="function", **fn)])
        self.assertEqual(body["prompt_cache_key"], "prefix")
        self.assertTrue(body["stream"])
        self.assertFalse(body["store"])

    def test_fragmented_parallel_calls(self):
        self.up.events = []
        for index in (4, 8):
            self.up.events.append(dict(type="response.output_item.added", output_index=index,
                            item=dict(type="function_call", call_id=f"call{index}", name="foo", arguments="")))
        for index, part in [(8, "{"), (4, '{"x":'), (8, "}"), (4, "1}")]:
            self.up.events.append(dict(type="response.function_call_arguments.delta", output_index=index, delta=part))
        self.up.events.append(COMPLETE)
        ans = json.load(self.post(CHAT))["choices"][0]
        self.assertEqual(ans["finish_reason"], "tool_calls")
        calls = ans["message"]["tool_calls"]
        self.assertEqual([(c["id"], json.loads(c["function"]["arguments"])) for c in calls],
                         [("call4", {"x": 1}), ("call8", {})])
        lines = self.post(dict(CHAT, stream=True, stream_options={"include_usage": True})).read().splitlines()
        self.assertEqual(lines[-2], b"data: [DONE]")
        chunks = [json.loads(line[6:]) for line in lines if line.startswith(b"data: {")]
        self.assertEqual(chunks[-2]["choices"][0]["finish_reason"], "tool_calls")
        self.assertEqual(chunks[-1]["usage"]["completion_tokens"], 3)
        indices = [c["choices"][0]["delta"]["tool_calls"][0]["index"] for c in chunks[1:-2]]
        self.assertEqual(indices, [0, 1, 1, 0, 1, 0])

    def test_stream_arrives_before_completion_and_limits_other_requests(self):
        self.up.first = threading.Event()
        self.up.gate = threading.Event()
        self.addCleanup(self.up.gate.set)
        response = self.post(dict(CHAT, stream=True))
        self.assertTrue(self.up.first.wait(1))
        while REPLY.encode() not in response.readline():
            self.assertFalse(response.isclosed())
        second = self.post(dict(CHAT, stream=True))
        limited = self.post(CHAT)
        self.assertEqual((limited.status, limited.getheader("Retry-After")), (429, "1"))
        limited.read()
        self.up.gate.set()
        self.assertIn(b"data: [DONE]", response.read())
        self.assertIn(b"data: [DONE]", second.read())
        self.assertEqual(len(self.up.seen), 2)

    def test_auth_and_invalid_input_do_not_spend_upstream_budget(self):
        dup = {"Authorization": f"Bearer {self.fwd.guest_key}", "authorization": "Bearer other"}
        for auth in ({}, {"Authorization": "Bearer wrong"}, {"Authorization": "Basic wrong"}, dup):
            with self.post(CHAT, auth=auth) as reply:
                self.assertEqual((reply.status, json.load(reply)["error"]["code"]), (401, "guest_authentication"))
        self.assertEqual(self.post(dict(CHAT, model="other")).status, 400)
        self.assertEqual(self.up.seen, [])
        self.up.status = 403
        self.assertEqual(self.post(CHAT).status, 403)
        self.up.status = 200
        for _ in range(3):
            self.assertEqual(json.load(self.post(CHAT))["usage"]["completion_tokens"], 3)
        with self.post(CHAT) as reply:
            self.assertEqual((reply.status, json.load(reply)["error"]["code"]), (429, "call_limit"))
            self.assertIsNone(reply.getheader("Retry-After"))
        self.assertEqual(len(self.up.seen), 4)
        self.listeners.close()
        self.assertEqual(len((self.directory / "calls.jsonl").read_text().splitlines()), 4)

    def test_concurrent_requests_cannot_exceed_last_call(self):
        server = Server(0, MODEL, LoopbackResponses(self.up.server_port), self.directory, 4, max_calls=1)
        barrier = threading.Barrier(4)

        def call(_):
            with contextlib.closing(http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)) as conn:
                barrier.wait(timeout=5)
                conn.request("POST", "/v1/chat/completions", encode(CHAT),
                             {"Authorization": f"Bearer {server.guest_key}", "Connection": "close"})
                with conn.getresponse() as reply:
                    reply.read()
                    return reply.status

        with serving(server), ThreadPoolExecutor(4) as workers:
            self.assertEqual(sorted(workers.map(call, range(4))), [200, 429, 429, 429])
        self.assertEqual(len(self.up.seen), 1)

    def test_errors_counts_and_log_privacy(self):
        for code in (401, 403, 429):
            self.up.status = code
            reply = self.post(CHAT)
            self.assertEqual(reply.status, code)
            if code == 429:
                self.assertEqual(reply.getheader("Retry-After"), "7")
            else:
                self.assertIn(b"upstream_authentication", reply.read())
            self.assertNotIn(b"private", reply.read())
        self.up.status = 200
        self.post(CHAT).read()
        self.assertEqual(len(self.up.seen), 4)
        # All clients finish their single request before the log is inspected.
        self.listeners.close()
        data = (self.directory / "calls.jsonl").read_text()
        for secret in (PROMPT, REPLY, self.fwd.guest_key, "guest-cookie", "guest-account", "upstream-private-error"):
            self.assertFalse(secret in data)
        rows = [json.loads(line) for line in data.splitlines()]
        self.assertEqual([r["status"] for r in rows], [401, 403, 429, 200])
        self.assertEqual(set(rows[-1]), {"timestamp", "model", "status", "input_tokens", "cached_tokens",
                         "output_tokens", "first_token_ms", "total_ms"})
        self.assertEqual([rows[-1][k] for k in ("input_tokens", "output_tokens", "cached_tokens")], [5, 3, 2])
        self.assertLessEqual(rows[-1]["first_token_ms"], rows[-1]["total_ms"])

    def test_incomplete_upstream_and_bad_input(self):
        self.up.events.pop()
        self.assertEqual(self.post(CHAT).status, 502)
        self.assertEqual(self.post(dict(CHAT, model="other")).status, 400)
        self.assertEqual(len(self.up.seen), 1)

    def test_upstream_disconnect_before_headers(self):
        self.up.disconnect = True
        response = self.post(CHAT)
        self.assertEqual(response.status, 502)
        self.assertEqual(json.load(response)["error"]["code"], "upstream_unavailable")
        self.assertEqual(len(self.up.seen), 1)

    def test_quota_events_before_and_after_stream_headers(self):
        self.up.events = [dict(type="response.failed", response=dict(error=dict(
            code="insufficient_quota", message="upstream-private-error")))]
        with self.post(dict(CHAT, stream=True)) as reply:
            self.assertEqual((reply.status, json.load(reply)["error"]["code"]), (429, "upstream_quota"))
        self.up.events = [dict(type="response.output_text.delta", delta=REPLY),
                          dict(type="error", code="rate_limit_exceeded", message="upstream-private-error")]
        with self.post(dict(CHAT, stream=True)) as reply:
            data = reply.read()
            self.assertIn(b'"code":"upstream_quota"', data)
            self.assertNotIn(b"upstream-private-error", data)
            self.assertNotIn(b"[DONE]", data)
        self.listeners.close()
        rows = (self.directory / "calls.jsonl").read_text().splitlines()
        self.assertEqual([json.loads(row)["status"] for row in rows], [429, 429])
        self.assertEqual(len(self.up.seen), 2)


KEY = "sk-fixture-private-" + "k" * 24
REASONING = dict(choices=[dict(index=0, delta=dict(role="assistant", content=None, reasoning_content="private thought"))])
TEXT = dict(choices=[dict(index=0, delta=dict(content=REPLY))])
STOP = dict(choices=[dict(index=0, delta={}, finish_reason="stop")])
CHAT_USAGE = dict(choices=[], usage=dict(prompt_tokens=5, completion_tokens=3, total_tokens=8,
                                         prompt_tokens_details=dict(cached_tokens=2)))


class ChatFixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        srv = self.server
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        srv.seen.append((self.path, dict(self.headers), body))
        status = getattr(srv, "status", 200)
        self.send_response(status)
        if status != 200:
            self.send_header("Retry-After", "7")
            self.end_headers()
            self.wfile.write(b"upstream-private-error")
            return
        if not body.get("stream"):
            payload = encode(dict(object="chat.completion", choices=[dict(
                index=0, message=dict(role="assistant", content=REPLY), finish_reason="stop")], usage=CHAT_USAGE["usage"]))
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.end_headers()
        self.wfile.write(b": keep-alive\n\n")
        for event in srv.chunks:
            self.wfile.write(b"data: " + (event if isinstance(event, bytes) else encode(event)) + b"\n\n")
            self.wfile.flush()
        self.close_connection = True


def chat_fixture():
    srv = ThreadingHTTPServer(("127.0.0.1", 0), ChatFixture)
    srv.seen = []
    srv.chunks = [REASONING, TEXT, STOP, CHAT_USAGE, b"[DONE]"]
    return srv


def data_lines(raw):
    return [line.removeprefix(b"data: ") for line in raw.split(b"\n") if line.startswith(b"data: ")]


class ChatForwardTest(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.directory = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        self.key = self.directory / "api.key"
        self.key.write_text(KEY + "\n")
        self.key.chmod(0o600)
        self.listeners = self.stack.enter_context(contextlib.ExitStack())
        self.up = self.listeners.enter_context(serving(chat_fixture()))
        upstream = ChatCompletions(f"http://127.0.0.1:{self.up.server_port}/v1", self.key, reasoning_effort="low")
        self.fwd = self.listeners.enter_context(serving(Server(
            0, MODEL, upstream, self.directory / "metrics", 2, max_calls=8)))

    def post(self, chat, *, auth=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.fwd.server_port, timeout=5)
        self.addCleanup(conn.close)
        headers = {"Cookie": "guest-cookie", "Content-Type": "application/json", "Connection": "close"}
        headers.update({"Authorization": f"Bearer {self.fwd.guest_key}"} if auth is None else auth)
        conn.request("POST", "/v1/chat/completions", encode(chat), headers)
        return conn.getresponse()

    def rows(self):
        self.listeners.close()
        data = (self.directory / "metrics" / "calls.jsonl").read_text()
        for secret in (KEY, PROMPT, REPLY, "private thought", self.fwd.guest_key, "guest-cookie", "upstream-private-error"):
            self.assertNotIn(secret, data)
        return [json.loads(line) for line in data.splitlines()]

    def test_stream_is_relayed_with_the_file_key_only(self):
        chat = dict(CHAT, stream=True, stream_options=dict(include_usage=True), prompt_cache_key="k1",
                    tools=[dict(type="function", function=dict(name="f", parameters=dict(type="object")))])
        with self.post(chat) as reply:
            self.assertEqual(reply.status, 200)
            self.assertEqual(reply.getheader("Content-Type"), "text/event-stream")
            raw = reply.read()
        self.assertEqual(data_lines(raw), [encode(c) for c in (REASONING, TEXT, STOP, CHAT_USAGE)] + [b"[DONE]"])
        self.assertNotIn(KEY.encode(), raw)
        path, headers, body = self.up.seen[0]
        self.assertEqual((path, body), ("/v1/chat/completions", dict(chat, reasoning_effort="low")))
        self.assertEqual(headers["Authorization"], "Bearer " + KEY)
        self.assertNotIn("Cookie", headers)
        row = self.rows()[0]
        self.assertEqual([row[k] for k in ("status", "input_tokens", "output_tokens", "cached_tokens")], [200, 5, 3, 2])
        self.assertLessEqual(row["first_token_ms"], row["total_ms"])

    def test_key_is_read_on_every_call_and_never_reflected(self):
        self.post(dict(CHAT, stream=True)).read()
        self.key.write_text("sk-rotated-private-key\n")
        self.post(dict(CHAT, stream=True)).read()
        self.assertEqual([h["Authorization"] for _, h, _ in self.up.seen],
                         ["Bearer " + KEY, "Bearer sk-rotated-private-key"])
        self.key.write_text("sk-broken private key\n")
        with self.post(dict(CHAT, stream=True)) as reply:
            data = reply.read()
            self.assertEqual((reply.status, json.loads(data)["error"]["code"]), (502, "upstream_unavailable"))
            self.assertNotIn(b"private", data)
        self.key.unlink()
        self.assertEqual(self.post(dict(CHAT, stream=True)).status, 502)
        self.assertEqual(len(self.up.seen), 2)
        self.assertEqual([r["status"] for r in self.rows()], [200, 200, 502, 502])

    def test_non_stream_errors_and_truncation(self):
        with self.post(CHAT) as reply:
            self.assertEqual(reply.status, 200)
            self.assertEqual(json.load(reply)["choices"][0]["message"]["content"], REPLY)
        for code in (401, 429):
            self.up.status = code
            with self.post(dict(CHAT, stream=True)) as reply:
                data = reply.read()
                self.assertEqual(reply.status, code)
                self.assertNotIn(b"private", data)
                if code == 429:
                    self.assertEqual(reply.getheader("Retry-After"), "7")
                else:
                    self.assertIn(b"upstream_authentication", data)
        self.up.status = 200
        self.up.chunks = [REASONING, TEXT]
        with self.post(dict(CHAT, stream=True)) as reply:
            data = reply.read()
            self.assertIn(b'"code":"upstream_stream_interrupted"', data)
            self.assertNotIn(b"[DONE]", data)
        self.up.chunks = [TEXT, dict(error=dict(code="insufficient_quota", message="upstream-private-error"))]
        with self.post(dict(CHAT, stream=True)) as reply:
            data = reply.read()
            self.assertIn(b'"code":"upstream_quota"', data)
            self.assertNotIn(b"upstream-private-error", data)
        self.assertEqual(self.post(dict(CHAT, model="other")).status, 400)
        self.assertEqual(self.post(dict(CHAT, stream="yes")).status, 400)
        self.assertEqual(self.post(CHAT, auth={"Authorization": "Bearer wrong"}).status, 401)
        self.assertEqual(len(self.up.seen), 5)
        self.assertEqual([r["status"] for r in self.rows()], [200, 401, 429, 502, 429])

    def test_guest_reasoning_effort_is_kept(self):
        self.post(dict(CHAT, reasoning_effort="high")).read()
        self.assertEqual(self.up.seen[0][2]["reasoning_effort"], "high")

    def test_upstream_settings_are_checked_at_startup(self):
        with self.assertRaises(ValueError):
            ChatCompletions("http://192.0.2.1/v1", self.key)
        with self.assertRaises(ValueError):
            ChatCompletions("https://user:pw@example.com/v1", self.key)
        with self.assertRaises(ValueError):
            ChatCompletions("https://example.com/v1", Path("api.key"))
        with self.assertRaises(KeyFileError):
            ChatCompletions("https://example.com/v1", self.directory / "missing.key")
        with self.assertRaises(ValueError):
            ChatCompletions("https://example.com/v1", self.key, reasoning_effort="low; x")
        self.assertEqual(ChatCompletions("https://example.com/api/v1/", self.key).path, "/api/v1/chat/completions")


class StartupTest(unittest.TestCase):
    def test_chat_upstream_command_line_keeps_the_key_out_of_config_and_output(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp, serving(chat_fixture()) as up:
            directory = Path(tmp)
            key = directory / "api.key"
            key.write_text(KEY)
            key.chmod(0o600)
            upstream = ["--chat-base-url", f"http://127.0.0.1:{up.server_port}/v1", "--api-key-file", str(key)]
            with launched(directory, 0, 1, upstream) as (path, port):
                settings = path.read_text()
                self.assertNotIn(KEY, settings)
                guest = next(line.removeprefix("MODEL_API_KEY=") for line in settings.splitlines()
                             if line.startswith("MODEL_API_KEY="))
                with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
                    conn.request("POST", "/v1/chat/completions", encode(dict(CHAT, stream=True)),
                                 {"Authorization": f"Bearer {guest}", "Connection": "close"})
                    with conn.getresponse() as reply:
                        self.assertEqual(data_lines(reply.read())[-1], b"[DONE]")
            self.assertEqual(up.seen[0][1]["Authorization"], "Bearer " + KEY)
            self.assertNotIn(KEY, (directory / "metrics" / "calls.jsonl").read_text())


    def test_config_permissions_rotation_and_shutdown(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp, serving(fixture()) as up:
            directory = Path(tmp)
            old_key = None
            for _ in range(2):
                with launched(directory, up.server_port, 1) as (path, port):
                    self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                    settings = path.read_text().splitlines()
                    key = next(line.removeprefix("MODEL_API_KEY=") for line in settings
                               if line.startswith("MODEL_API_KEY="))
                    self.assertTrue(len(key) >= 32 and key != old_key)
                    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
                        conn.request("POST", "/v1/chat/completions", encode(CHAT),
                                     {"Authorization": f"Bearer {old_key}"} if old_key else {})
                        with conn.getresponse() as reply:
                            self.assertEqual(reply.status, 401)
                            reply.read()
                        conn.request("POST", "/v1/chat/completions", encode(CHAT),
                                     {"Authorization": f"Bearer {key}", "Connection": "close"})
                        with conn.getresponse() as reply:
                            self.assertEqual(reply.status, 200)
                            self.assertEqual(json.load(reply)["usage"]["completion_tokens"], 3)
                    old_key = key
                self.assertFalse(path.exists())
                self.assertFalse(key in (directory / "metrics" / "calls.jsonl").read_text())
            self.assertEqual(len(up.seen), 2)

    def test_config_never_overwrites_and_stays_outside_worktrees(self):
        from guest_config import guest_endpoint
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            directory = Path(tmp)
            with Server(0, MODEL, LoopbackResponses(1), directory, 1, max_calls=1) as server:
                path = directory / "existing.conf"
                path.write_text("existing")
                with self.assertRaises(FileExistsError), guest_endpoint(server, path):
                    self.fail("existing configuration replaced")
                self.assertEqual(path.read_text(), "existing")
                path = directory / "new.conf"
                with guest_endpoint(server, path):
                    path.unlink()
                    path.write_text("replacement")
                self.assertEqual(path.read_text(), "replacement")
                (directory / ".git").touch()
                with self.assertRaises(ValueError), guest_endpoint(server, directory / "repo.conf"):
                    self.fail("configuration created in a repository")


def check_guest(kernel):
    root = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir="/tmp") as temp, serving(fixture()) as up:
        directory = Path(temp)
        with launched(directory, up.server_port, 1) as (conf, _):
            subprocess.run(["node", "tests/run-scenarios.mjs", "--kernel", kernel, "--config", str(conf),
                            "model-real"], cwd=root, check=True)
        calls = [json.loads(line) for line in (directory / "metrics" / "calls.jsonl").read_text().splitlines()]
        if len(up.seen) != 1 or len(calls) != 1 or calls[0]["status"] != 200 or calls[0]["output_tokens"] <= 0:
            raise RuntimeError("unexpected fixture request count or usage")


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--fixture-guest":
        check_guest(sys.argv[2])
    else:
        unittest.main()
