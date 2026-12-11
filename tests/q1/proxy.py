"""Record and replay native model protocols at a loopback-only endpoint."""
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field, replace
import hashlib
from q1.tcp import HTTPConnection, HTTPSConnection
from http.client import HTTPException
from http.server import BaseHTTPRequestHandler
from q1.tcp import ThreadingHTTPServer
import json
import os
import re
from pathlib import Path
import ssl
from threading import Condition, Lock, Thread
import time
from urllib.parse import urlsplit

from .model_wire import chat_stop_text, evidence, frames, payload, schedule, session_number


ROUTES = {"chat/completions": "MODEL_BASE_URL", "responses": "M7_RESPONSES_BASE_URL",
          "messages": "M7_MESSAGES_BASE_URL"}


def normalized_request(raw, route, model, temperature):
    body = json.loads(raw)
    body.update(model=model, temperature=temperature)
    body.pop("top_p", None)
    body.pop("top_k", None)
    if route == "chat/completions" and body.get("stream"):
        body.setdefault("stream_options", {})["include_usage"] = True
    return body


def request_digest(body):
    return hashlib.sha256(json.dumps(body, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


class BudgetExhausted(ValueError):
    pass


def billing_error(document):
    if not isinstance(document, dict):
        return False
    source = document.get("response") or document
    error = source.get("error") if isinstance(source, dict) else None
    if not isinstance(error, dict):
        return False
    details = " ".join(str(error.get(k) or "").lower() for k in ("code", "type", "message"))
    return any(marker in details for marker in (
        "insufficient_quota", "rate_limit", "upstream_quota", "insufficient balance",
        "insufficient_balance", "billing", "usage_limit", "payment required", "余额不足",
    ))


@dataclass(repr=False)
class Provider:
    model: str
    bases: dict
    key: str = field(default="", repr=False)
    temperature: float = 0.0
    ca: str | None = field(default=None, repr=False)
    key_file: Path | None = field(default=None, repr=False)

    @classmethod
    def load(cls, path):
        values = {}
        lines = iter(Path(path).read_text().splitlines())
        for line in lines:
            if not line or line.startswith("#"):
                continue
            if "<<" in line.split("=", 1)[0]:
                name, tag = line.split("<<", 1)
                parts = []
                for part in lines:
                    if part == tag:
                        break
                    parts.append(part)
                else:
                    raise ValueError("unterminated provider configuration block")
                value = "\n".join(parts)
            else:
                name, sep, value = line.partition("=")
                if not sep:
                    raise ValueError("invalid provider configuration")
            if name in values:
                raise ValueError("duplicate provider configuration field")
            values[name] = value
        base = values["MODEL_BASE_URL"]
        bases = {route: values.get(name, base).rstrip("/") for route, name in ROUTES.items()}
        if any(urlsplit(v).hostname != urlsplit(base).hostname for v in bases.values()):
            raise ValueError("compatible endpoints must use the same provider host")
        key_file = Path(values["MODEL_API_KEY_FILE"]) if "MODEL_API_KEY_FILE" in values else None
        if key_file and (not key_file.is_absolute() or values.get("MODEL_API_KEY")):
            raise ValueError("use one absolute provider key file or one inline credential")
        return cls(values["MODEL_NAME"], bases, values.get("MODEL_API_KEY", ""),
                   float(values.get("M7_TEMPERATURE", "0")), values.get("TLS_CA_PEM"), key_file)

    def for_request(self):
        if self.key_file is None:
            return self
        with self.key_file.open("rb") as source:
            raw = source.read(4097)
        if len(raw) > 4096 or not re.fullmatch(rb"[!-~]+", raw.strip()):
            raise ValueError("invalid provider credential file")
        return replace(self, key=raw.strip().decode("ascii"), key_file=None)

    @contextmanager
    def response(self, route, body, query):
        url = urlsplit(self.bases[route])
        if url.scheme == "https":
            ctx = ssl.create_default_context()
            if self.ca:
                ctx.load_verify_locations(cadata=self.ca)
            conn = HTTPSConnection(url.hostname, url.port, timeout=90, context=ctx)
        elif url.scheme == "http" and url.hostname in ("127.0.0.1", "::1", "localhost"):
            conn = HTTPConnection(url.hostname, url.port, timeout=90)
        else:
            raise ValueError("upstream requires HTTPS or loopback HTTP")
        headers = {"Content-Type": "application/json", "Accept-Encoding": "identity"}
        if route == "messages":
            headers["anthropic-version"] = "2023-06-01"
            if self.key:
                headers["x-api-key"] = self.key
        elif self.key:
            headers["Authorization"] = "Bearer " + self.key
        try:
            conn.request("POST", url.path.rstrip("/") + "/" + route + ("?"+query if query else ""),
                         json.dumps(body).encode(), headers)
            yield conn.getresponse()
        finally:
            conn.close()


def worker_message(body):
    # RoleHarness writes the heading before any user-provided instructions.
    for message in reversed(body.get("messages", [])):
        if message.get("role") == "user" and isinstance(message.get("content"), str):
            match = re.match(r"(?:委托输入 web-input_[0-9a-f]{32}，原消息 |"
                             r"继续处理已有委托 web-input_[0-9a-f]{32} 的后续事件，对应原消息 )"
                             r"(message_[0-9a-f]{32})。", message["content"])
            if match:
                return match[1]
    return None


class Recorder:
    def __init__(self, directory, provider=None, replay=None, uniform=False, on_request=None, sequential=False,
                 recording_budget=None, model_stops=None, progress=None, on_wire_request=None, count_http=False):
        if (provider is None) == (replay is None):
            raise ValueError("choose one recording provider or replay tape")
        self.directory = Path(directory)
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.provider, self.uniform = provider, uniform
        self.recording_budget = recording_budget
        self.model_stops = model_stops
        self.progress = progress
        self.terminal_reply = None
        self.worker_messages = {}
        if model_stops is not None:
            model_stops.mkdir(mode=0o700)
        if recording_budget is not None and provider is None:
            raise ValueError("request capture needs a recording provider")
        self.on_request = on_request
        self.on_wire_request = on_wire_request
        self.count_http = count_http
        self.source = replay if isinstance(replay,dict) else json.loads(Path(replay).read_text()) if replay else None
        self.sequential = sequential
        self.model = provider.model if provider else self.source["model"]
        self.temperature = provider.temperature if provider else self.source["temperature"]
        self.lock, self.calls, self.used = Lock(), [], set()
        self.finished = Condition(self.lock)
        self.connections = 0
        self.incomplete_bodies = dict(count=0, declared_bytes=0, received_bytes=0)

    def reserve(self, lane, route, digest):
        with self.lock:
            ordinal = len(self.calls)
            original = None
            if self.source:
                pending = [(i,c) for i,c in enumerate(self.source["calls"]) if i not in self.used
                           and (c["lane"], c["route"]) == (lane, route)]
                exact = (pending[0] if pending else None) if self.sequential else next(
                    ((i,c) for i,c in pending if c["request_sha256"] == digest), None)
                if exact is None and lane.startswith("task-") and pending:
                    # Each CLI has its own sequential lane. Temporary working directories can change its prompt.
                    exact = pending[0]
                if exact is None:
                    raise ValueError("no recorded request matches this protocol and request digest")
                index, original = exact
                self.used.add(index)
            row = dict(ordinal=ordinal, lane=lane, route=route, request_sha256=digest, start_ns=time.monotonic_ns(),
                       status="running", events=[])
            if original:
                row.update(recorded_ordinal=original["ordinal"], identical_request=digest == original["request_sha256"])
            self.calls.append(dict(ordinal=ordinal, lane=lane, status="running"))
            return row, original

    def finish(self, row):
        with self.finished:
            self.calls[row["ordinal"]] = row
            self.finished.notify_all()
        if self.progress is not None:
            self.progress.finish(row)

    def assigned_message(self, lane, body):
        message = worker_message(body)
        messages = body.get("messages", [])
        # A legacy worker view can retain only the output-limit recovery turn.
        # Its runtime-authored system prompt includes the worker environment.
        prompts = [m["content"] for m in messages if m.get("role") == "system"
                   and isinstance(m.get("content"), str)
                   and re.search(r"。当前环境 environment_[0-9a-f]{32}。\s*\Z", m["content"])]
        if len(prompts) != 1:
            return message
        key = (lane, hashlib.sha256(prompts[0].encode()).digest())
        with self.lock:
            if message is not None:
                self.worker_messages.setdefault(key, set()).add(message)
                return message
            if not any(m.get("role") == "user" and isinstance(m.get("content"), str)
                       and m["content"].startswith("上一轮输出达到长度上限，未完成的工具调用未执行。")
                       for m in messages):
                return None
            known = self.worker_messages.get(key, ())
            return next(iter(known)) if len(known) == 1 else None

    @staticmethod
    def pending_compute(body):
        messages = (body or {}).get("messages", [])
        first = messages[0] if messages else {}
        content = first.get("content")
        if first.get("role") == "system" and isinstance(content, str) and content.startswith("计算交付尚缺少文件 "):
            return content.splitlines()[0]
        return None

    def record_model_stop(self, row, message, body=None):
        text = chat_stop_text(row["events"])
        if text is None or message is None:
            return
        digest = hashlib.sha256(text.encode()).hexdigest()
        row["stop_text_sha256"] = digest
        with self.lock:
            if self.terminal_reply is None:
                self.terminal_reply = dict(message=message, text=text)
                self.terminal_pending = Recorder.pending_compute(body)
                (self.model_stops / f"{row['session']}-{digest}").touch(mode=0o600)
                if getattr(self, "progress", None) is not None:
                    self.progress.model_stop()

    def after_model_stop(self, message, body):
        with self.lock:
            if self.terminal_reply is None:
                return False
            messages = body.get("messages", [])
            last = messages[-1] if messages else {}
            hint = last.get("content") if last.get("role") == "user" else None
            known_rejection = isinstance(hint, str) and hint.startswith((
                "计算交付尚缺少文件 ", "请先在委托环境中交付声明的文件 ",
                "先调用 work.declare_delivery ", "请先调用计算接口。"))
            # A focused retry may omit the original user heading. In that case
            # match the worker's saved publication state to both the current
            # system state and the actual rejection, never just a binding wake.
            same_worker = (message == self.terminal_reply["message"] or
                           (message is None and hint == getattr(self, "terminal_pending", None)
                            and hint == Recorder.pending_compute(body)))
            if known_rejection and same_worker:
                signal = self.model_stops / "retry-after-stop.json"
                if not signal.exists():
                    tmp = signal.with_suffix(".tmp")
                    tmp.write_text(json.dumps(dict(self.terminal_reply, delivery_error=hint)))
                    tmp.replace(signal)
            return True

    def charge_upstream(self):
        if self.progress is not None and self.progress.reason:
            raise BudgetExhausted("quality progress check stopped the trial")
        if self.model_stops is None:
            return self.recording_budget.reserve()
        with self.lock:
            if self.terminal_reply is None:
                return self.recording_budget.reserve()
            return None

    def wait_for_recordings(self):
        with self.finished:
            self.finished.wait_for(lambda: all(r["status"] != "running" for r in self.calls))

    def archive_request(self, row, raw, body, key):
        if key and key in json.dumps(json.loads(raw), ensure_ascii=False):
            raise ValueError("request contains provider credential")
        upstream = json.dumps(body).encode()
        for kind, data in (("client", raw), ("upstream", upstream)):
            row[kind + "_request_file"] = self.archive_bytes(row["ordinal"], kind + ".json", data, key)
            row[kind + "_body_sha256"] = hashlib.sha256(data).hexdigest()

    def archive_bytes(self, ordinal, name, data, key):
        if key and key.encode() in data:
            raise ValueError("recorded body contains provider credential")
        path = self.directory / f"{ordinal:04d}-{name}"
        with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as out:
            out.write(data)
        return path.name

    def save(self):
        with self.lock:
            data = dict(schema=1, model=self.model, temperature=self.temperature, calls=self.calls,
                        mode=("uniform" if self.uniform else "recorded") if self.source else "record",
                        remaining=sorted(set(range(len(self.source["calls"]))) - self.used) if self.source else [],
                        uniform_unavailable=[r["ordinal"] for r in self.calls if r.get("input_tokens") is None
                                             or r.get("output_tokens") is None or r.get("usage_source")=="placeholder"],
                        granularity={k:sum(r.get("timing_granularity") == k for r in self.calls)
                                     for k in ("token", "delta", "response")})
            if self.incomplete_bodies["count"]:
                data["incomplete_request_bodies"] = self.incomplete_bodies.copy()
            if self.recording_budget is not None:
                data["recording_task"] = self.recording_budget.task
                data["campaign_limit"] = self.recording_budget.limit
                data["phase"] = self.recording_budget.phase
                data["provider_source"] = "configured-provider" if isinstance(self.provider, Provider) else "local-fixture"
                data["quality_side"] = self.recording_budget.quality_side
                data["cohort_sha256"] = self.recording_budget.cohort_sha256
            out = self.directory / "calls.json"
            tmp = out.with_suffix(".tmp")
            with os.fdopen(os.open(tmp, os.O_CREAT | os.O_TRUNC | os.O_WRONLY, 0o600), "w", encoding="utf-8") as stream:
                json.dump(data, stream, ensure_ascii=False)
            tmp.replace(out)

    def guest_config(self, directory, switches=None, lane=None, port=None):
        target = Path(directory) / "guest.conf"
        switches = guest_switches(switches)
        with target.open("w", encoding="utf-8") as f:
            prefix = "/" + lane if lane else ""
            print(f"MODEL_BASE_URL=http://10.0.2.2:{port or self.port}{prefix}/v1\nMODEL_NAME={self.model}", file=f)
            for key, value in switches.items():
                print(f"{key}={value}", file=f)
        return target


def guest_switches(switches):
    settings = dict(switches or {})
    if os.environ.get("AGENT_OS_TRACE_OBJECT_GROUPS") == "1":
        settings["agentos.trace.object_groups"] = 1
    return settings


class RecorderServer(ThreadingHTTPServer):
    # The gateway can submit one request per session at the 128-session point.
    request_queue_size = 256


@contextmanager
def serving(rec, port=0, *, width=1):
    from q1.model_limit import provider_backlog
    class HeaderReader:
        def __init__(self, reader, start_line):
            self.reader = reader
            self.head = bytearray(start_line)

        def readline(self, limit=-1):
            line = self.reader.readline(limit)
            self.head.extend(line)
            return line

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def setup(self):
            super().setup()
            with rec.lock:
                rec.connections += 1
                self.connection_id = rec.connections

        def parse_request(self):
            if not rec.count_http:
                return super().parse_request()
            reader = self.rfile
            capture = HeaderReader(reader, self.raw_requestline)
            self.rfile = capture
            try:
                return super().parse_request()
            finally:
                self.rfile = reader
                self.request_head = capture.head

        def log_message(self, *args):
            pass

        def error(self, code, reason):
            self.close_connection = True
            try:
                self.send_error(code, reason)
            except (BrokenPipeError, ConnectionResetError):
                pass

        def do_POST(self):
            path = re.fullmatch(r"/(?:(task-[\w-]+)/)?v1/(chat/completions|responses|messages)", urlsplit(self.path).path)
            if path is None:
                return self.error(404, "unknown model route")
            lane, route = path[1] or "guest", path[2]
            row = None
            started = False
            try:
                size = int(self.headers.get("Content-Length", "0"))
                if not 0 < size <= 64*1024*1024:
                    return self.error(400, "invalid request length")
                raw = self.rfile.read(size)
                if len(raw) != size:
                    with rec.lock:
                        rec.incomplete_bodies["count"] += 1
                        rec.incomplete_bodies["declared_bytes"] += size
                        rec.incomplete_bodies["received_bytes"] += len(raw)
                    return self.error(400, "incomplete request body")
                body = normalized_request(raw, route, rec.model, rec.temperature)
                message = rec.assigned_message(lane, body) if rec.model_stops is not None else None
                if rec.model_stops is not None and rec.after_model_stop(message, body):
                    return self.error(409, "quality trial has its terminal answer")
                digest = request_digest(body)
                row, original = rec.reserve(lane, route, digest)
                row["wire_request_sha256"] = hashlib.sha256(raw).hexdigest()
                if rec.count_http:
                    row["wire_request_head_bytes"] = len(self.request_head)
                    row["wire_request_head_sha256"] = hashlib.sha256(self.request_head).hexdigest()
                if rec.on_wire_request:
                    rec.on_wire_request(row["ordinal"], raw)
                row["wire_request_body_bytes"] = len(raw)
                row["wire_response_body_bytes"] = 0
                row["session"] = session_number(lane.removeprefix("task-"), body)
                row["connection_id"] = self.connection_id
                if rec.on_request:
                    rec.on_request(row["ordinal"],body)
                if rec.progress is not None:
                    rec.progress.request(body)

                def disconnected(exc):
                    if rec.recording_budget is None:
                        raise exc
                    self.close_connection = True
                    row["downstream_error"] = dict(kind=type(exc).__name__, delivered_frames=len(row["events"]),
                                                   offset_ns=time.monotonic_ns()-row["start_ns"])

                def begin(ctype):
                    nonlocal started
                    self.send_response(200)
                    self.send_header("Content-Type", ctype)
                    self.send_header("X-Q1-Ordinal", f"{row['ordinal']:010d}" if rec.count_http else str(row["ordinal"]))
                    self.send_header("Transfer-Encoding", "chunked")
                    row["content_type"] = ctype
                    started = True
                    try:
                        if rec.count_http:
                            row["wire_response_head_bytes"] = sum(map(len, self._headers_buffer)) + 2
                        self.end_headers()
                    except OSError as exc:
                        disconnected(exc)

                def write_client(packet):
                    if "downstream_error" in row:
                        return
                    try:
                        self.wfile.write(packet)
                        self.wfile.flush()
                        row["wire_response_body_bytes"] += len(packet)
                    except OSError as exc:
                        # Drain the already-reserved upstream response even if the guest has left.
                        disconnected(exc)

                def send(wire):
                    packet = wire.encode("utf-8")
                    write_client(f"{len(packet):X}\r\n".encode() + packet + b"\r\n")
                    row["events"].append(dict(offset_ns=time.monotonic_ns()-row["start_ns"], wire=wire))

                with ExitStack() as exchange:
                    if original is not None:
                        if original["status"] != "complete":
                            raise ValueError("recorded call was incomplete")
                        offsets = schedule(original, rec.uniform)
                        begin(original["content_type"])
                        for event, offset in zip(original["events"], offsets, strict=True):
                            time.sleep(max(0, (row["start_ns"]+offset-time.monotonic_ns()) / 1e9))
                            send(event["wire"])
                    else:
                        provider = rec.provider.for_request() if isinstance(rec.provider, Provider) else rec.provider
                        if rec.recording_budget is not None:
                            row["upstream_attempted"] = False
                            rec.archive_request(row, raw, body, provider.key)
                            reservation = rec.charge_upstream()
                            if reservation is None:
                                rec.after_model_stop(message, body)
                                row["status"] = "quality_finished"
                                return self.error(409, "quality trial has its terminal answer")
                            row["budget_reservation"] = reservation
                            row["upstream_attempted"] = True
                        upstream = exchange.enter_context(provider.response(route, body, urlsplit(self.path).query))
                        row["http_status"] = upstream.status
                        if hasattr(upstream,"trace_identity"):
                            row.update(upstream.trace_identity)
                        if upstream.status != 200:
                            row.update(status="upstream_error", http_status=upstream.status)
                            if rec.recording_budget is not None:
                                if upstream.status in (402, 429):
                                    rec.recording_budget.stop(row["budget_reservation"], upstream.status)
                                error_body = upstream.read()
                                try:
                                    failure = json.loads(error_body)
                                except (UnicodeError, ValueError):
                                    failure = None
                                if billing_error(failure):
                                    row["provider_billing_error"] = True
                                    rec.recording_budget.stop(row["budget_reservation"], upstream.status)
                                row["error_body_file"] = rec.archive_bytes(row["ordinal"], "error.bin", error_body, provider.key)
                                row["error_body_sha256"] = hashlib.sha256(error_body).hexdigest()
                            return self.error(upstream.status, "provider rejected native protocol request")
                        ctype = upstream.getheader("Content-Type", "application/json")
                        begin(ctype)
                        try:
                            for frame in frames(upstream, "text/event-stream" in ctype):
                                if provider.key and provider.key in frame:
                                    raise ValueError("response contains provider credential")
                                if rec.recording_budget is not None and billing_error(payload(frame, "text/event-stream" in ctype)):
                                    rec.recording_budget.stop(row["budget_reservation"], upstream.status)
                                    row["provider_billing_error"] = True
                                send(frame)
                        except (OSError, HTTPException) as exc:
                            if rec.recording_budget is not None:
                                row["provider_transport_error"] = type(exc).__name__
                            raise
                    stats = evidence(row["events"], "text/event-stream" in row["content_type"])
                    if original is not None and stats["sha256"] != original["sha256"]:
                        raise ValueError("replay bytes differ")
                    row.update(stats, status="complete", end_ns=time.monotonic_ns())
                    if row.get("provider_billing_error"):
                        row["status"] = "upstream_error"
                    if rec.model_stops is not None and row["status"] == "complete" and route == "chat/completions":
                        if "downstream_error" not in row and "text/event-stream" in row["content_type"]:
                            rec.record_model_stop(row, message, body)
                    if rec.recording_budget is None:
                        rec.finish(row)
                    write_client(b"0\r\n\r\n")
                    if original is None and hasattr(upstream, "trace_identity") and "downstream_error" in row:
                        upstream.delivery_failed = True
            except BudgetExhausted:
                row.update(status="budget_exhausted")
                self.error(429, "upstream recording budget exhausted")
            except Exception as err:
                # A failed provider or HTTP stream must leave a terminal receipt for its reservation.
                if row is not None:
                    row.update(status="error", error=type(err).__name__)
                if not started:
                    self.error(409 if rec.source else 502, "model request could not be completed")
                self.close_connection = True
            finally:
                if row is not None:
                    row.setdefault("end_ns", time.monotonic_ns())
                    rec.finish(row)
                    if rec.recording_budget is not None:
                        rec.save()

    with RecorderServer(("127.0.0.1", port), Handler, bind_and_activate=False) as server:
        server.request_queue_size = provider_backlog(width)
        server.server_bind()
        server.server_activate()
        (rec.directory / "transport.json").write_text(json.dumps({"provider_tcp_nodelay": True}) + "\n")
        rec.port = server.server_port
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.04}, daemon=True)
        thread.start()
        try:
            yield rec
        finally:
            server.shutdown()
            thread.join()
            if rec.recording_budget is not None:
                rec.wait_for_recordings()
            rec.save()
