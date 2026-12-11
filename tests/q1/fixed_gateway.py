"""Run the fixed model on its timestamped TCP sockets and record each delivered SSE."""
from contextlib import contextmanager, ExitStack
from itertools import count
import errno
import hashlib
from http.server import BaseHTTPRequestHandler
import io
import json
import multiprocessing
import os
from pathlib import Path
from select import select
import signal
import socket
from socketserver import StreamRequestHandler, ThreadingUnixStreamServer
import struct
import subprocess
from tempfile import TemporaryDirectory
from threading import Lock
import time

from q1.describe_polls import previous_result
from q1.fixed_socket import listen, receiver_module
from q1.model_limit import provider_backlog
from q1.model_wire import logical_targets
from q1.model_delay import delivery, offsets, samples
from q1.model_wire import evidence, frames, session_number
from q1.provider_trace import sort_provider_trace
from q1.proxy import Provider, Recorder, normalized_request, request_digest

MODEL = "terminal-fixed"
ROUTE = "chat/completions"


def append(stream, obj):
    stream.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())


def http_error(code, message):
    title, explanation = BaseHTTPRequestHandler.responses[code]
    body = BaseHTTPRequestHandler.error_message_format % dict(code=code, message=message, explain=explanation)
    return (f"HTTP/1.1 {code} {title}\r\nContent-Type: text/html;charset=utf-8\r\n"
            f"Content-Length: {len(body.encode())}\r\nConnection: close\r\n\r\n" + body)


class Encoder(ThreadingUnixStreamServer):
    daemon_threads = False

    def sequence(self, session):
        # Each open file description retains the offset of its own atomic append.
        with (self.scratch/f"session-{session}").open("ab", buffering=0) as seq:
            seq.write(b".")
            return seq.tell() - 1


class Handler(StreamRequestHandler):
    def send(self, obj):
        append(self.wfile, obj)

    def message(self):
        data = self.rfile.readline()
        if not data:
            raise EOFError("fixed listener closed")
        return json.loads(data)

    def handle(self):
        s = self.server
        while line := self.rfile.readline():
            header = json.loads(line)
            if header["op"] == "reject":
                self.send(dict(head=http_error(header["code"], header["reason"])))
                return
            if header["op"] != "request":
                raise ValueError("unknown fixed listener operation")
            raw = self.rfile.read(header["size"])
            try:
                record(s, header, raw, receive=self.message, respond=self.send)
            except (EOFError, OSError):
                return


def record(s, header, raw, *, receive=None, respond=None, captured=None):
    row = dict(mode=s.mode, seed=s.seed, connection_id=header["port"],
               request_sha256=hashlib.sha256(raw).hexdigest())
    if len(raw) != header["size"]:
        append(s.receipts, dict(row, status="incomplete_request", expected_bytes=header["size"], received_bytes=len(raw)))
        return
    call = None
    try:
        # Start work on the original body as soon as it arrives. The listener
        # independently validates the model decision on the actual TCP socket.
        try:
            body = normalized_request(raw, ROUTE, MODEL, 0.0)
            session = session_number(header["lane"].removeprefix("task-"), body)
            normalized = json.dumps(body)
            response_id = hashlib.sha256(normalized.encode()).hexdigest()[:24]
            ordinal = s.sequence(session) if s.mode != "none" else 0
            row.update(session=session, ordinal=ordinal)
            call = dict(ordinal=next(s.tickets), lane=header["lane"], route=ROUTE, session=session,
                        connection_id=header["connection"],
                        wire_request_sha256=row["request_sha256"], status="running", events=[])
        except (ValueError, TypeError, AttributeError, KeyError) as err:
            parse_error = str(err)
        meta = captured["meta"] if captured is not None else receive()
        if meta.get("op") == "normalized":
            respond(dict(wire=normalized) if call else dict(error=parse_error))
            meta = receive()
        row.update(start_ns=meta["start_ns"], read_complete_ns=meta["read_complete_ns"],
                   socket_received_realtime_ns=int(meta["socket_received_realtime_ns"]))
        if call is None:
            if captured is None:
                respond(dict(head=http_error(409, "Conflict")))
            raise ValueError(parse_error)
        call["start_ns"] = meta["begin_ns"]
        append(s.trace, meta["observation"])
        if "reason" in meta:
            if divergence := meta["observation"].get("fixed_divergence"):
                row["fixed_divergence"] = divergence
            call.update(status="upstream_error", http_status=409, end_ns=meta["decision_end_ns"])
            respond(dict(head=http_error(409, "provider rejected native protocol request")))
            raise ValueError(meta["reason"])
        release = meta["release_start_ns"]
        row["release_realtime_ns"] = int(meta["release_realtime_ns"])
        wire = response_id.join(meta["parts"]).encode()
        produced = captured["receipt"]["produced_ns"] if captured is not None else time.monotonic_ns()
        events = [dict(wire=w, offset_ns=produced-call["start_ns"]) for w in frames(io.BytesIO(wire), True)]
        call.update(evidence(events, True), events=events, end_ns=produced, content_type="text/event-stream", status="complete")
        observation = meta["observation"]
        outgoing = [e["wire"] for e in events]
        if observation.get("shell_terminals"):
            row["shell_terminals"] = observation["shell_terminals"]
        if "shell_control" in observation:
            row.update(message=observation["message"], task=observation["task"],
                       script_sha256=observation["script_sha256"], shell_control=observation["shell_control"],
                       request_bytes=len(raw), response_bytes=len(wire), encoder_cpu_us=observation["encoder_cpu_us"])
            targets, draw = [0] * len(outgoing), None
        elif observation.get("worker_plan") == "file-interface-v2":
            count = observation["logical_bytes"]
            row.update(logical_bytes=count, logical_tokens=max(1,(count+3)//4),
                       script_sha256=observation["script_sha256"], logical_sha256=observation["logical_sha256"],
                       logical_round=observation["sequence"], task=observation["task"], message=observation["message"])
            if s.mode == "uniform":
                targets, draw = logical_targets(call,count), None
            elif s.mode == "recorded":
                from .recorded_timing import schedule
                draw = None
                pair = observation["recorded_ns"]
                outgoing, targets, index = schedule(outgoing, call["delta_frames"], pair)
                row.update(recorded_ns=pair, recorded_first_frame=index)
            else:
                targets, draw = offsets(call,s.mode,s.distribution,s.seed,session,ordinal)
        else:
            targets, draw = offsets(call,s.mode,s.distribution,s.seed,session,ordinal)
        if captured is None:
            respond(dict(frames=outgoing, targets=targets))
        receipt = captured["receipt"] if captured is not None else receive()
        actual = receipt["actual"]
        if "reason" in receipt:
            row["forwarded_frames"] = len(actual)
            raise OSError(receipt["reason"])
        row["last_write_realtime_ns"] = int(receipt["last_write_realtime_ns"])
        if len(actual) != len(outgoing):
            raise ValueError("delivered frame count differs from the normalized recording")
        if receipt["forwarded"] != call["sha256"]:
            raise ValueError("delivered SSE differs from the normalized recording")
        observation = meta["observation"]
        if "describe_poll" in observation or ("describe_retry" in observation and "activity" in observation):
            # Keep the guest's actual tool result independently of the model's
            # interpretation. Only the exceptional poll needs this witness.
            call["describe_result"] = previous_result(body, observation)
        row.update(delivery(call, receipt["forwarded"], row["start_ns"], release, targets, actual, draw,
                            end_ns=receipt["end_ns"]))
    except (EOFError, OSError, ValueError, KeyError) as err:
        row.update(status="error", stage="fixed gateway", reason=str(err), transport_error=False,
                   error_ns=time.monotonic_ns())
        row.setdefault("forwarded_frames", 0)
        if captured is not None and "reason" not in captured["receipt"]:
            raise ValueError("invalid recorded delivery") from err
        if captured is None and isinstance(err, (EOFError, OSError)):
            raise
    finally:
        if call is not None:
            if call["status"] == "running":
                call.update(status="error", end_ns=time.monotonic_ns())
            with s.journal_lock:
                append(s.tape, call)
                s.requests.write(struct.pack("!QI", call["ordinal"], len(raw)))
                s.requests.write(raw)
        append(s.receipts, row)


def encode(sock, workers, scratch, directory, mode, seed, dist, ready, stop, index):
    with ExitStack() as files:
        server = files.enter_context(Encoder(sock.getsockname(), Handler, bind_and_activate=False))
        server.socket.close()
        server.socket = sock
        server.timeout = .05
        server.scratch = scratch
        server.mode, server.seed, server.distribution = mode, seed, dist
        server.tickets = count(index, workers)
        server.journal_lock = Lock()
        server.tape = files.enter_context((scratch/f"{index}.tape").open("ab", buffering=0))
        server.requests = files.enter_context((scratch/f"{index}.requests").open("wb"))
        server.receipts = files.enter_context((directory/"delay.jsonl").open("ab", buffering=0))
        server.trace = files.enter_context((directory/"provider.jsonl").open("ab", buffering=0))
        ready.send(True)
        ready.close()
        try:
            while not stop.is_set():
                server.handle_request()
        finally:
            server.server_close()
        with (scratch/f"{index}.direct").open("rb") as journal:
            while line := journal.readline():
                captured = json.loads(line)
                header = captured["request"]
                raw = journal.read(header["size"])
                if len(raw) != header["size"]:
                    raise ValueError("truncated fixed-provider delivery journal")
                record(server, header, raw, captured=captured)


def collect(rec, scratch, on_request, mode):
    sort_provider_trace(rec.directory.parent/"provider.jsonl")
    calls = []
    for path in scratch.glob("*.tape"):
        with path.open() as stream:
            calls.extend(json.loads(line) for line in stream)
    rec.calls = sorted(calls, key=lambda c: (c.get("start_ns", 0), c["ordinal"]))
    ordinals = {}
    for i, call in enumerate(rec.calls):
        ordinals[call["ordinal"]] = i
        call["ordinal"] = i
    # The replay lookup key is needed when the tape is opened. Compute it from
    # the captured body after delivery, including when no observer was requested.
    observer_error = None
    for path in scratch.glob("*.requests"):
        with path.open("rb") as stream:
            while header := stream.read(12):
                ticket, size = struct.unpack("!QI", header)
                ordinal = ordinals[ticket]
                body = normalized_request(stream.read(size), ROUTE, MODEL, rec.temperature)
                rec.calls[ordinal]["request_sha256"] = request_digest(body)
                if on_request is not None and observer_error is None:
                    try:
                        on_request(ordinal, body)
                    except Exception as err:
                        observer_error = err
    if mode == "none":
        # A shard can finish recording after another shard. Number each session
        # by its actual TCP arrivals, including requests using the fallback encoder.
        receipts = rec.directory.parent/"delay.jsonl"
        rows = [json.loads(line) for line in receipts.read_bytes().splitlines()]
        counts = {}
        with receipts.with_suffix(".tmp").open("wb") as output:
            for row in sorted(rows, key=lambda r: r.get("start_ns", r.get("error_ns", 0))):
                if "session" in row:
                    session = row["session"]
                    row["ordinal"] = counts.get(session, 0)
                    counts[session] = row["ordinal"] + 1
                append(output, row)
        receipts.with_suffix(".tmp").replace(receipts)
    rec.save()
    if observer_error is not None:
        raise observer_error


@contextmanager
def fixed_endpoint(directory, tmp, mode, seed, timing, timeout, on_request=None, file_plans=None, divergence_dir=None,
                   stop_on_tool_divergence=True, *, width=1):
    rec = Recorder(directory/"model", Provider(MODEL, {}))
    backlog = provider_backlog(width)
    (rec.directory/"transport.json").write_text(json.dumps(dict(provider_tcp_nodelay=True, request_queue_size=backlog))+"\n")
    (directory/"delay.jsonl").touch(exist_ok=False)
    (directory/"provider.jsonl").touch()
    dist = samples(timing) if mode == "empirical" else []
    _, module = receiver_module()
    ctx = multiprocessing.get_context("spawn")
    cpus = sorted(os.sched_getaffinity(0))
    n = min(32, len(cpus))
    stop = ctx.Event()
    encoders, readers, addresses = [], [], []
    model = None
    with TemporaryDirectory(dir=tmp) as scratch_dir, (directory/"provider.log").open("wb") as errors:
        scratch = Path(scratch_dir)
        try:
            for i in range(n):
                with socket.socket(socket.AF_UNIX) as codec:
                    codec.bind("")
                    codec.listen(backlog)
                    reader, writer = ctx.Pipe(duplex=False)
                    proc = ctx.Process(target=encode, args=(codec, n, scratch, directory.resolve(),
                                       mode, seed, dist, writer, stop, i))
                    proc.start()
                    encoders.append(proc)
                    writer.close()
                    readers.append(reader)
                    addresses.append(codec.getsockname()[1:].decode())
            with listen(0, backlog) as tcp:
                port, fd = tcp.getsockname()[1], tcp.fileno()
                args = ["node", "--v8-pool-size=1", "--no-lazy", str(Path(__file__).with_name("fixed-cluster.mjs")),
                        str(module), str(fd), MODEL, mode, str(scratch), str(timeout), *addresses]
                env = {**os.environ, "UV_THREADPOOL_SIZE":"1"}
                env.pop("Q1_FIXED_FILE_PLANS", None)
                env.pop("Q1_FIXED_DIVERGENCES", None)
                env.pop("Q1_FIXED_DIVERGENCE_SCOPE", None)
                if not stop_on_tool_divergence:
                    env["Q1_FIXED_DIVERGENCE_SCOPE"] = "delivery"
                if divergence_dir is not None:
                    env["Q1_FIXED_DIVERGENCES"] = str(divergence_dir.resolve(strict=True))
                if file_plans is not None:
                    env["Q1_FIXED_FILE_PLANS"] = str(file_plans.resolve())
                model = subprocess.Popen(args, pass_fds=(fd,), stdout=subprocess.PIPE, stderr=errors, start_new_session=True,
                                         env=env)
            for reader in readers:
                if not reader.poll(timeout) or not reader.recv():
                    raise RuntimeError("fixed encoder failed to start")
            if not select([model.stdout], [], [], timeout)[0] or not (line := model.stdout.readline()):
                raise RuntimeError("fixed gateway failed to start; see provider.log")
            pids = json.loads(line)
            if len(pids) != n:
                raise RuntimeError("fixed gateway worker count mismatch")
            # Keep each model's socket loop and its hot schema on one available CPU.
            # The replay clients and the rest of the host retain the normal scheduler.
            for pid, cpu in zip(pids, cpus[:n], strict=True):
                try:
                    os.sched_setaffinity(pid, {cpu})
                except OSError as err:
                    if err.errno not in (errno.EPERM, errno.EINVAL):
                        raise
                    errors.write(f"CPU {cpu} unavailable for fixed model {pid}: {err.strerror}\n".encode())
            rec.port = port
            yield port, rec
        finally:
            for reader in readers:
                reader.close()
            if model:
                model.terminate()
                try:
                    model.wait(timeout=timeout)
                except subprocess.TimeoutExpired:
                    os.killpg(model.pid, signal.SIGKILL)
                    model.wait()
                model.stdout.close()
            stop.set()
            for proc in encoders:
                proc.join(timeout)
                if proc.is_alive():
                    proc.kill()
                    proc.join()
            rec.connections = sum(int(p.read_text()) for p in scratch.glob("*.connections"))
            collect(rec, scratch, on_request, mode)
            if any(proc.exitcode for proc in encoders) or (model and model.returncode):
                raise RuntimeError("fixed gateway worker failed; see provider.log")
