"""Per-batch fixed provider. Both timing modes serve the same HTTP connection in the host."""
from contextlib import contextmanager, suppress
import hashlib
from http.server import BaseHTTPRequestHandler
import json
from pathlib import Path
from urllib.parse import urlsplit
import re
import sys
import threading
import time

from bench import instances, sequence
from q1.model_delay import delivery, offsets, samples
from q1.model_wire import evidence, logical_round
from q1.tcp import ThreadingHTTPServer
from q1.trace_model import title_request
from replay import ReadyClients, Replay, events as replay_events
import terminal_tasks


@contextmanager
def serving(job, out, options, on_progress=None):
    _, order = terminal_tasks.batches(options.task, options.sessions[0], options.mixed, options.seed)[0]
    catalog, _ = instances(17)
    if (job / terminal_tasks.MANIFEST).exists():
        catalog.update(terminal_tasks.guest_tasks(job / terminal_tasks.MANIFEST))
    gate = ReadyClients(len(order), options.trial_timeout)
    persistent = options.interpreter == ["resident"]
    cli = options.cli[0] if getattr(options, "cli", None) else None
    fixtures = []
    for lane, name in enumerate(order):
        task = catalog[name]
        template = (task.output, task.template[0]) if getattr(task, "template", None) else None
        plan = getattr(task, "file_plan", None)
        steps = len(plan["linux"]) if plan else 2
        fixtures.append(Replay(sequence(persistent, task, steps), persistent, None, gate, template, plan, cli=cli, lane=lane))
    distribution = samples(Path(options.timing)) if options.delay == "empirical" else []
    logs = [[] for _ in order]
    client_logs = [[] for _ in order]
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        disable_nagle_algorithm = True
        def log_message(self, *args):
            pass

        def do_POST(self):
            started = time.monotonic_ns()
            target = urlsplit(self.path).path
            path = re.fullmatch(r"/task-(\d+)/v1/(responses|messages|messages/count_tokens)", target)
            if not path or int(path[1]) >= len(fixtures):
                print(f"fixture: unexpected POST path {target!r}", file=sys.stderr, flush=True)
                return self.send_error(404)
            index, route = int(path[1]), path[2]
            fixture = fixtures[index]
            response_started = False
            title = False
            try:
                size = int(self.headers["Content-Length"])
                if not 0 < size <= 64 * 1024 * 1024:
                    return self.send_error(413)
                raw = self.rfile.read(size)
                req = json.loads(raw)
                if route == "messages/count_tokens":
                    payload = b'{"input_tokens":8}'
                    response_started = True
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                title = cli == "dsh" and title_request(route, req)
                ordinal = None if title else fixture.turns
                cpu_start = time.thread_time_ns()
                if title:
                    response, stream = replay_events(route, "title", None, "Terminal session", control=True)
                else:
                    response, stream = fixture.response(route, req)
                cpu_ns = time.thread_time_ns() - cpu_start
                sse = bool(req.get("stream"))
                wire = ([f"event: {frame['type']}\ndata: {json.dumps(frame)}\n\n".encode() for frame in stream]
                        if sse else [json.dumps(response).encode()])
                events = [dict(wire=frame.decode("utf-8"), offset_ns=0) for frame in wire]
                stats = evidence(events, sse)
                timing = {}
                control = getattr(fixture, "response_control", None)
                logical_index = getattr(fixture, "logical_index", ordinal)
                if title:
                    timing = dict(client_control="title", request_bytes=size, response_bytes=sum(map(len, wire)))
                    plan, draw = [0] * len(wire), None
                elif control is not None:
                    timing = dict(shell_control=control, task=fixture.plan["task"], encoder_cpu_ns=cpu_ns,
                                  request_bytes=size, response_bytes=sum(map(len,wire)))
                    plan, draw = [0] * len(wire), None
                elif options.delay == "recorded":
                    from q1.recorded_timing import schedule
                    pair = fixture.plan["recorded_ns"][logical_index]
                    wire, plan, first_frame = schedule(wire, stats["delta_frames"], pair)
                    timing = dict(recorded_ns=pair, recorded_first_frame=first_frame)
                    draw = None
                else:
                    plan, draw = offsets(dict(stats, events=events), options.delay, distribution, options.seed, index, ordinal)
                response_started = True
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream" if sse else "application/json")
                self.send_header("Content-Length", str(sum(map(len, wire))))
                self.end_headers()
                release = time.monotonic_ns()
                observed = []
                for frame, offset in zip(wire, plan, strict=True):
                    remaining = release + offset - time.monotonic_ns()
                    if remaining > 0:
                        time.sleep(remaining / 1e9)
                    self.wfile.write(frame)
                    self.wfile.flush()
                    observed.append(time.monotonic_ns() - release)
                row = dict(mode=options.delay, seed=options.seed, session=index, ordinal=ordinal, **timing,
                           start_ns=started, connection_id=self.client_address[1],
                           request_sha256=hashlib.sha256(raw).hexdigest(),
                           **delivery(stats, hashlib.sha256(b"".join(wire)).hexdigest(), started, release,
                                      plan, observed, draw))
                if not title and fixture.plan and control is None:
                    step = logical_round(fixture.plan, logical_index)
                    if stats.get("logical_output_bytes") != step["logical_bytes"] or stats["output_tokens"] != step["logical_tokens"]:
                        raise ValueError("encoded response usage differs from logical file reply")
                    row.update(step)
                    fixture.replies.append(dict(step, wire_sha256=row["forwarded_sha256"]))
            except (KeyError, OSError, TypeError, ValueError, threading.BrokenBarrierError) as exc:
                fixture.errors.append(str(exc))
                self.close_connection = True
                row = dict(mode=options.delay, session=index, start_ns=started, status="error", reason=str(exc))
                if receipt := getattr(exc, "receipt", None):
                    row[getattr(exc, "receipt_field", "native_shell_error")] = receipt
                if not response_started and isinstance(exc, (KeyError, TypeError, ValueError)):
                    message = str(exc)
                    if fixture.errors[0] != message:
                        message += f" (first replay error: {fixture.errors[0]})"
                    error = {"error": {"type": "invalid_request_error", "message": message}}
                    if route.startswith("messages"):
                        error["type"] = "error"
                    payload = json.dumps(error).encode()
                    with suppress(OSError):
                        self.send_response(400)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Connection", "close")
                        self.send_header("Content-Length", str(len(payload)))
                        self.end_headers()
                        self.wfile.write(payload)
            with lock:
                (client_logs if title else logs)[index].append(row)
                if not title and on_progress and row["status"] == "complete" and not row.get("shell_control"):
                    on_progress()

    class Server(ThreadingHTTPServer):
        request_queue_size = max(16, len(order))

    try:
        with Server(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
            thread.start()
            try:
                yield server.server_port
            finally:
                server.shutdown()
                thread.join()
    finally:
        # Keep provider evidence when the guest times out or stops during a batch.
        with (out / "delay.jsonl").open("x") as stream:
            for row in sorted((r for lane in logs for r in lane), key=lambda r:r["start_ns"]):
                print(json.dumps(row), file=stream)
        if cli == "dsh":
            with (out / "client-controls.jsonl").open("x") as stream:
                for row in sorted((r for lane in client_logs for r in lane), key=lambda r:r["start_ns"]):
                    print(json.dumps(row), file=stream)
        receipts = []
        for index, (fixture, rows) in enumerate(zip(fixtures, logs)):
            arrived, released = fixture.rendezvous or (None, None)
            extra = {}
            if cli == "dsh":
                extra.update(client_control_requests=len(client_logs[index]), bash_results=fixture.bash_results)
            receipts.append(dict(**extra, first_model_request_ns=arrived, cohort_release_ns=released, errors=fixture.errors,
                                 sent=fixture.sent, tools=fixture.tools, polls=fixture.polls, calls=fixture.turns,
                                 shell_controls=getattr(fixture,"shell_controls",[]), shell_terminals=getattr(fixture,"shell_terminals",[]),
                                 file_rounds=fixture.replies if fixture.plan else None,
                                 spans=[[r["start_ns"], r["end_ns"]] for r in rows if r["status"] == "complete"]))
        (out / "provider.json").write_text(json.dumps(receipts) + "\n")
