"""Fixed loopback chat transport for the Agent OS guest: to a Responses service or a chat completions API."""
import argparse
import contextlib
import datetime
import email.utils
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from chat import ChatCompletions, chunks, counts, passthrough, produced
from convert import BadResponse, Completion, InvalidChat, UpstreamQuota, events, request


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


class LoopbackResponses:
    """The listener fixes the upstream for its entire lifetime."""
    def __init__(self, port):
        self.port = port

    @contextlib.contextmanager
    def post(self, body):
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=90)) as conn:
            conn.connect()
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            conn.request("POST", "/v1/responses", encode(body),
                         {"Content-Type": "application/json", "Accept": "text/event-stream"})
            with conn.getresponse() as response:
                yield response


class Server(ThreadingHTTPServer):
    def __init__(self, port, model, upstream, output, limit, *, max_calls=None):
        # Older in-process test fixtures own both loopback peers and their config.
        # The command-line listener always starts a new bounded, authenticated run.
        if limit < 1 or (max_calls is None and not isinstance(upstream, LoopbackResponses)):
            raise ValueError("a bounded run is required for this upstream")
        if max_calls is not None and max_calls < 1:
            raise ValueError("max_calls must be positive")
        self.model = model
        self.upstream = upstream
        self.slots = threading.BoundedSemaphore(limit)
        self.guest_key = secrets.token_urlsafe(32) if max_calls is not None else None
        self.remaining = max_calls
        self.budget_lock = threading.Lock()
        self.log_lock = threading.Lock()
        output.mkdir(mode=0o700, parents=True, exist_ok=True)
        flags = os.O_APPEND | os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW
        self.logfd = os.open(output / "calls.jsonl", flags, 0o600)
        try:
            super().__init__(("127.0.0.1", port), Handler)
        except BaseException:
            if self.logfd is not None:
                os.close(self.logfd)
            raise

    # Join workers before releasing their metrics file descriptor.
    daemon_threads = False

    def server_close(self):
        super().server_close()
        if self.logfd is not None:
            os.close(self.logfd)
            self.logfd = None

    def accepts_key(self, headers):
        values = headers.get_all("Authorization", [])
        if len(values) != 1:
            return False
        scheme, _, token = values[0].partition(" ")
        if scheme.lower() != "bearer" or not token.isascii() or not token:
            return False
        return self.guest_key is None or secrets.compare_digest(token, self.guest_key)

    def reserve_call(self):
        with self.budget_lock:
            if self.remaining == 0:
                return False
            if self.remaining is not None:
                self.remaining -= 1
            return True

    def record(self, timestamp, start, ttft, status, counts):
        counts = counts or {}
        row = dict(timestamp=timestamp, model=self.model, status=status,
                   input_tokens=counts.get("prompt_tokens"), output_tokens=counts.get("completion_tokens"),
                   cached_tokens=counts.get("prompt_tokens_details", {}).get("cached_tokens"),
                   first_token_ms=ttft, total_ms=(time.monotonic_ns() - start) / 1e6)
        with self.log_lock:
            os.write(self.logfd, encode(row) + b"\n")

    def handle_error(self, req, address):
        # Socketserver's default traceback can include upstream response data.
        pass


def retry_after(value):
    if value is None:
        return None
    if re.fullmatch(r"[0-9]{1,12}", value):
        return value
    try:
        date = email.utils.parsedate_to_datetime(value)
        return email.utils.format_datetime(date.astimezone(datetime.timezone.utc), usegmt=True)
    except (ValueError, OverflowError, TypeError):
        return None


class Handler(BaseHTTPRequestHandler):
    disable_nagle_algorithm = True
    protocol_version = "HTTP/1.1"
    timeout = 90

    def log_message(self, *args):
        pass

    def error_reply(self, status, code, after=None):
        # Never reflect a request, an upstream error body or its credential headers.
        payload = encode({"error": {"code": code, "message": code}})
        self.send_response_only(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.close_connection = True
        if after:
            self.send_header("Retry-After", after)
        self.end_headers()
        self.wfile.write(payload)

    def stream_headers(self):
        self.send_response_only(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()

    def event(self, data):
        packet = b"data: " + data + b"\n\n"
        self.wfile.write(b"%x\r\n" % len(packet) + packet + b"\r\n")
        self.wfile.flush()

    def do_POST(self):
        timestamp = datetime.datetime.now(datetime.timezone.utc).isoformat()
        start = time.monotonic_ns()
        first = None
        status = 502
        acquired = False
        attempted = False
        streaming_started = False
        state = Completion(self.server.model)
        relay = getattr(self.server.upstream, "chat", False)
        usage = None
        try:
            if not self.server.accepts_key(self.headers):
                return self.error_reply(401, "guest_authentication")
            if self.path != "/v1/chat/completions":
                status = 404
                return self.error_reply(status, "unknown_route")
            acquired = self.server.slots.acquire(blocking=False)
            if not acquired:
                status = 429
                return self.error_reply(status, "inflight_limit", "1")
            lengths = self.headers.get_all("Content-Length", [])
            if (self.headers.get("Transfer-Encoding") or len(lengths) != 1
                    or not re.fullmatch(r"[0-9]{1,9}", lengths[0])):
                raise InvalidChat()
            size = int(lengths[0])
            if size > 8 * 1024 * 1024:
                status = 413
                return self.error_reply(status, "request_too_large")
            try:
                chat = json.loads(self.rfile.read(size))
            except (ValueError, RecursionError) as exc:
                raise InvalidChat() from exc
            if relay:
                body, stream = passthrough(chat, self.server.model, self.server.upstream.reasoning_effort)
            else:
                body, stream, include_usage = request(chat, self.server.model)
            attempted = self.server.reserve_call()
            if not attempted:
                return self.error_reply(429, "call_limit")
            # Only the translated JSON crosses this boundary. No inbound header
            # or URL, even Cookie and Authorization, is passed to the transport.
            with self.server.upstream.post(body) as response:
                if response.status != 200:
                    status = response.status if 400 <= response.status <= 599 else 502
                    code = "upstream_authentication" if status in (401, 403) else "upstream_error"
                    return self.error_reply(status, code, retry_after(response.getheader("Retry-After"))
                                            if status == 429 else None)
                kind = response.getheader("Content-Type", "").split(";", 1)[0].strip()
                if relay:
                    # A chat completions upstream already speaks the guest's protocol:
                    # forward its events as they arrive and keep only the token counts.
                    if kind != ("text/event-stream" if stream else "application/json"):
                        raise BadResponse()
                    if not stream:
                        payload = response.read(8 * 1024 * 1024 + 1)
                        if len(payload) > 8 * 1024 * 1024:
                            raise BadResponse()
                        reply = json.loads(payload)
                        if not isinstance(reply, dict) or "error" in reply:
                            raise BadResponse()
                        usage = counts(reply.get("usage"))
                        first = (time.monotonic_ns() - start) / 1e6
                        self.send_response_only(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(payload)))
                        self.end_headers()
                        self.wfile.write(payload)
                        status = 200
                        return
                    for raw, chunk in chunks(response):
                        if not streaming_started:
                            self.stream_headers()
                            streaming_started = True
                        self.event(raw)
                        usage = counts(chunk.get("usage")) or usage
                        if first is None and produced(chunk):
                            first = (time.monotonic_ns() - start) / 1e6
                    if not streaming_started:
                        self.stream_headers()
                        streaming_started = True
                    self.event(b"[DONE]")
                    self.wfile.write(b"0\r\n\r\n")
                    status = 200
                    return
                if kind != "text/event-stream":
                    raise BadResponse()
                for item in events(response):
                    delta = state.consume(item)
                    if delta and first is None and (delta.get("content") or delta.get("tool_calls")):
                        first = (time.monotonic_ns() - start) / 1e6
                    if stream and not streaming_started:
                        self.stream_headers()
                        streaming_started = True
                        self.event(encode(state.chunk({"role": "assistant"})))
                    if stream and delta:
                        self.event(encode(state.chunk(delta)))
                    if state.finish:
                        break
                if not state.finish:
                    raise BadResponse()
            if stream:
                self.event(encode(state.chunk({}, state.finish)))
                if include_usage:
                    self.event(encode(state.usage_chunk()))
                self.event(b"[DONE]")
                self.wfile.write(b"0\r\n\r\n")
            else:
                payload = encode(state.result())
                self.send_response_only(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            status = 200
        except InvalidChat:
            status = 400
            self.error_reply(status, "invalid_chat_request")
        except (ValueError, KeyError, TypeError, RecursionError, OSError, http.client.HTTPException) as exc:
            if isinstance(exc, UpstreamQuota):
                status, code = 429, "upstream_quota"
            else:
                status = 504 if isinstance(exc, socket.timeout) else 502
                code = "upstream_stream_interrupted" if streaming_started else "upstream_unavailable"
            try:
                if streaming_started:
                    self.close_connection = True
                    self.event(encode({"error": {"code": code}}))
                    self.wfile.write(b"0\r\n\r\n")
                else:
                    self.error_reply(status, code)
            except OSError:
                # A disconnected client cannot receive the error response.
                self.close_connection = True
        finally:
            try:
                if attempted:
                    self.server.record(timestamp, start, first, status, usage if relay else state.usage)
            finally:
                if acquired:
                    self.server.slots.release()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--listen-port", type=int, required=True)
    upstream = parser.add_mutually_exclusive_group(required=True)
    upstream.add_argument("--responses-port", type=int, help="fixed loopback Responses service")
    upstream.add_argument("--chat-base-url", help="OpenAI-compatible API base, e.g. https://host/v1")
    parser.add_argument("--api-key-file", type=Path, help="file holding the chat API key; read on every call")
    parser.add_argument("--reasoning-effort", help="reasoning_effort added to chat requests that carry none")
    parser.add_argument("--model", required=True)
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--max-inflight", type=int, default=2)
    parser.add_argument("--max-calls", type=int, required=True, help="total upstream attempts in this run")
    parser.add_argument("--config-out", type=Path, required=True, help="new guest config outside the repository")
    args = parser.parse_args()
    if not (0 <= args.listen_port < 65536 and (args.chat_base_url or 0 < args.responses_port < 65536)
            and args.max_inflight > 0 and args.max_calls > 0):
        parser.error("invalid port or call limit")
    if bool(args.chat_base_url) != bool(args.api_key_file) or (args.reasoning_effort and not args.chat_base_url):
        parser.error("--api-key-file and --reasoning-effort only go with --chat-base-url, which needs a key file")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}", args.model):
        parser.error("invalid model name")
    from guest_config import guest_endpoint

    def stop(signum, frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    try:
        if args.chat_base_url:
            upstream = ChatCompletions(args.chat_base_url, args.api_key_file, args.reasoning_effort)
        else:
            upstream = LoopbackResponses(args.responses_port)
        with Server(args.listen_port, args.model, upstream, args.results,
                    args.max_inflight, max_calls=args.max_calls) as server:
            with guest_endpoint(server, args.config_out) as tls_port:
                print(f"HTTP 127.0.0.1:{server.server_port}  HTTPS 127.0.0.1:{tls_port}", flush=True)
                server.serve_forever()
    except KeyboardInterrupt:
        pass
    except (OSError, ValueError) as exc:
        parser.exit(1, f"{parser.prog}: {exc}\n")


if __name__ == "__main__":
    main()
