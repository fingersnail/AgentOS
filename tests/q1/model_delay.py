"""Loopback proxy for D42 fixed model responses. Only wire timing changes."""
import argparse
from collections import Counter, deque
from contextlib import contextmanager
import hashlib
from http.client import HTTPException, IncompleteRead
from q1.tcp import HTTPConnection
from http.server import BaseHTTPRequestHandler
from q1.tcp import ThreadingHTTPServer
import json
import math
from pathlib import Path
import re
from threading import Condition, Event, Lock, Thread
import time
from urllib.parse import urlsplit

from q1.delay_audit import timed_calls
from q1.model_wire import evidence, frames, logical_targets, schedule, session_number


def samples(path):
    text = path.read_text()
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        data = [json.loads(line) for line in text.splitlines() if line.strip()]
    if isinstance(data,dict):
        data = data.get("calls",[data])
    pairs = []
    for r in data:
        if not isinstance(r,dict) or r.get("status") in ("error","failed","incomplete"):
            continue
        first = r.get("first_output_ns")
        if first is None:
            first = r.get("first_token_ns")
            # Native CLI sessions timestamp the first output on the same clock as
            # request start/end. The forwarder exports relative millisecond values.
            if all(type(r.get(k)) is int for k in ("start_ns","first_token_ns","end_ns")):
                if r["start_ns"] <= first <= r["end_ns"]:
                    first -= r["start_ns"]
        total = r.get("total_ns")
        if first is None and r.get("first_token_ms") is not None:
            first = r["first_token_ms"]*10**6
        if total is None and r.get("total_ms") is not None:
            total = r["total_ms"]*10**6
        if total is None and all(type(r.get(k)) is int for k in ("start_ns","end_ns")):
            total = r["end_ns"]-r["start_ns"]
        if all(type(v) in (int,float) and math.isfinite(v) for v in (first,total)) and 0<=first<=total:
            pairs.append((round(first),round(total)))
    if not pairs:
        raise ValueError("timing input has no observed first-output and total-duration pairs")
    return pairs


def sample_index(distribution, seed, session, ordinal):
    key = f"{seed}/{session}/{ordinal}".encode()
    return int.from_bytes(hashlib.sha256(key).digest()[:8], "big") % len(distribution)


def offsets(call, mode, distribution, seed, session, ordinal):
    if mode=="none":
        return [0]*len(call["events"]),None
    if mode=="uniform":
        return schedule(call,True),None
    choice = sample_index(distribution, seed, session, ordinal)
    first,total = distribution[choice]
    indices = call["delta_frames"]
    if not indices:
        return [total]*len(call["events"]),choice
    sizes = call["delta_bytes"]
    times = {indices[0]:first}
    rest = sum(sizes[1:])
    before = 0
    for idx,n in zip(indices[1:],sizes[1:],strict=True):
        before += n
        times[idx] = first+(total-first)*before//max(1,rest)
    result,current = [],0
    for i in range(len(call["events"])):
        current = times.get(i,current)
        result.append(total if i>indices[-1] else current)
    result[-1] = total
    return result,choice


def delivery(stats, forwarded_sha256, request_ns, release_ns, targets, observed, draw, *, end_ns=None):
    indices = stats["delta_frames"]
    return dict(**({"logical_output_bytes": stats["logical_output_bytes"], "token_count_rule": "logical-utf8-ceil4-v1",
                    "injected_delay_ns": max(targets)} if "logical_output_bytes" in stats else {}),
                status="complete", draw=draw, origin_sha256=stats["sha256"], forwarded_sha256=forwarded_sha256,
                input_tokens=stats["input_tokens"], output_tokens=stats["output_tokens"], target_ns=targets,
                observed_ns=observed, first_output_frames=indices, release_start_ns=release_ns,
                first_output_ns=release_ns-request_ns+observed[indices[0]] if indices else None,
                end_ns=time.monotonic_ns() if end_ns is None else end_ns)


@contextmanager
def delay_proxy(directory, mode, seed, timing=None, upstream=None, port=0, timeout=180):
    distribution = samples(timing) if mode=="empirical" else []
    directory.mkdir(parents=True,exist_ok=True)
    counts, lock = Counter(),Lock()
    retry_ordinals = {}
    activity = Condition()
    active = 0
    last_change = time.monotonic()
    log = directory/"delay.jsonl"
    with log.open("x") as records:
        def record(row, retry_key=None):
            with lock:
                print(json.dumps(row,separators=(",",":")),file=records,flush=True)
                if retry_key is not None:
                    retry_ordinals.setdefault(retry_key, deque()).append(row["ordinal"])

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self,*args):
                pass

            def do_GET(self):
                if self.path != "/drain":
                    return self.send_error(404)
                # The gateway can acknowledge the tool before issuing its follow-up.
                # Keep QEMU alive through queued calls and the final HTTP chunk.
                deadline = time.monotonic() + timeout
                with activity:
                    since = time.monotonic()
                    while True:
                        now = time.monotonic()
                        quiet = max(since, last_change) + 0.5 - now
                        if not active and quiet <= 0:
                            break
                        remaining = deadline - now
                        if remaining <= 0:
                            return self.send_error(504, "model requests did not drain")
                        activity.wait(remaining if active else min(quiet, remaining))
                self.send_response(204)
                self.end_headers()

            def do_POST(self):
                nonlocal active, last_change
                with activity:
                    active += 1
                    last_change = time.monotonic()
                    activity.notify_all()
                conn = None
                sent = False
                stage = "request"
                frame = None
                key = None
                row = dict(mode=mode,seed=seed,request_sha256=hashlib.sha256(b"").hexdigest())
                try:
                    length = int(self.headers["Content-Length"])
                    if not 0 < length <= 64*1024*1024:
                        raise ValueError("invalid request size")
                    raw = self.rfile.read(length)
                    row["request_sha256"] = hashlib.sha256(raw).hexdigest()
                    if len(raw)!=length:
                        record(dict(row,status="incomplete_request",expected_bytes=length,received_bytes=len(raw)))
                        self.close_connection = True
                        return
                    url = urlsplit(self.path)
                    match = re.fullmatch(r"(?:/upstream/(\d+))?(/(?:task-([\w-]+)/)?v1/(?:responses|messages(?:/count_tokens)?|chat/completions))",url.path)
                    if not match or (upstream is None) != bool(match[1]):
                        raise ValueError("unknown fixed-provider route")
                    peer = upstream or int(match[1])
                    if not 0 < peer < 65536:
                        raise ValueError("invalid loopback port")
                    session = session_number(match[3],json.loads(raw))
                    # Dynamic session prefixes select a fixture. Its native API starts at /v1.
                    path = "/v1/"+match[2].split("/v1/",1)[1] if match[1] else match[2]
                    request_ns = time.monotonic_ns()
                    model_route = not path.endswith("/count_tokens")
                    ordinal = None
                    if model_route:
                        key = session, row["request_sha256"]
                        with lock:
                            if key in retry_ordinals:
                                ordinal = retry_ordinals[key].popleft()
                                if not retry_ordinals[key]:
                                    del retry_ordinals[key]
                            else:
                                ordinal = counts[session]
                                counts[session] += 1
                        row.update(session=session,ordinal=ordinal,start_ns=request_ns)
                    stage = "upstream request"
                    conn = HTTPConnection("127.0.0.1",peer,timeout=timeout)
                    conn.request("POST",path+("?"+url.query if url.query else ""),raw,{"Content-Type":"application/json"})
                    stage = "upstream response"
                    response = conn.getresponse()
                    ctype = response.getheader("Content-Type","application/json")
                    is_model = response.status==200 and model_route
                    if model_route and not is_model:
                        record(dict(row,status="error",reason=f"fixed upstream HTTP {response.status}"))
                    wire = list(frames(response,"text/event-stream" in ctype))
                    started = time.monotonic_ns()
                    events = [dict(wire=w,offset_ns=0) for w in wire]
                    stats = evidence(events,"text/event-stream" in ctype) if is_model else {}
                    targets, choice = offsets(dict(stats,events=events),mode,distribution,seed,session,ordinal) if is_model else ([0]*len(wire),None)
                    meta = response.getheader("X-Q1-File-Round")
                    control = response.getheader("X-Q1-Shell-Control")
                    if is_model and control is not None:
                        if meta is not None:
                            raise ValueError("shell control reported a logical model turn")
                        row.update(shell_control=json.loads(control), request_bytes=len(raw),
                                   response_bytes=sum(len(w.encode()) for w in wire))
                        targets, choice = [0]*len(wire), None
                    if is_model and meta is not None:
                        step = json.loads(meta)
                        size = step["logical_bytes"]
                        if type(size) is not int or not 0 < size or step["logical_tokens"] != (size+3)//4:
                            raise ValueError("invalid logical reply size from fixed provider")
                        for field in ("task","logical_round","logical_bytes","logical_tokens","script_sha256","logical_sha256"):
                            row[field] = step[field]
                        if mode == "uniform":
                            targets = logical_targets(dict(stats,events=events), size)
                    stage = "downstream headers"
                    self.send_response(response.status)
                    self.send_header("Content-Type",ctype)
                    self.send_header("Transfer-Encoding","chunked")
                    self.end_headers()
                    sent = True
                    actual, outgoing = [],hashlib.sha256()
                    stage = "downstream SSE"
                    for frame,(w,target) in enumerate(zip(wire,targets,strict=True)):
                        data = w.encode()
                        if target:
                            time.sleep(max(0,(started+target-time.monotonic_ns())/1e9))
                        if data:
                            self.wfile.write(f"{len(data):x}\r\n".encode()+data+b"\r\n")
                            self.wfile.flush()
                            outgoing.update(data)
                        actual.append(time.monotonic_ns()-started)
                    stage = "downstream HTTP terminator"
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                    if is_model:
                        row.update(connection_id=self.client_address[1],
                                   **delivery(stats, outgoing.hexdigest(), request_ns, started, targets, actual, choice))
                        record(row)
                except (OSError,ValueError,KeyError,TypeError,HTTPException) as err:
                    transport = (key is not None and stage in ("upstream request", "upstream response")
                                 and isinstance(err, (OSError, IncompleteRead)))
                    if transport and mode == "empirical":
                        row["draw"] = sample_index(distribution, seed, session, ordinal)
                    record(dict(row,status="error",reason=str(err),stage=stage,frame=frame,
                                peer_port=self.client_address[1],error_ns=time.monotonic_ns(),
                                forwarded_frames=len(actual) if sent else 0,transport_error=transport),
                           key if transport else None)
                    if not sent:
                        try:
                            self.send_error(409)
                        except OSError:
                            pass
                    self.close_connection = True
                finally:
                    if conn:
                        conn.close()
                    with activity:
                        active -= 1
                        last_change = time.monotonic()
                        activity.notify_all()

        class Server(ThreadingHTTPServer):
            request_queue_size = 256

        with Server(("127.0.0.1",port),Handler) as http:
            thread = Thread(target=http.serve_forever,kwargs={"poll_interval":0.05},daemon=True)
            thread.start()
            try:
                yield http.server_port
            finally:
                http.shutdown()
                thread.join()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--mode",choices=["none","uniform","empirical"],default="uniform")
    p.add_argument("--timing",type=Path)
    p.add_argument("--port",type=int,default=0)
    p.add_argument("--upstream-port",type=int)
    p.add_argument("--seed",type=int,default=17)
    p.add_argument("--out",type=Path,required=True)
    a=p.parse_args()
    if bool(a.timing)!=(a.mode=="empirical"):
        p.error("--timing is required exactly for empirical mode")
    with delay_proxy(a.out,a.mode,a.seed,a.timing,a.upstream_port,a.port) as port:
        print(f"http://127.0.0.1:{port}",flush=True)
        try:
            Event().wait()
        except KeyboardInterrupt:
            pass


if __name__=="__main__":
    main()
