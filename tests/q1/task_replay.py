"""D32 replay at the client-facing HTTP boundary, with one tape cursor per task."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import hashlib
from http.client import HTTPException
from q1.tcp import HTTPConnection
from http.server import BaseHTTPRequestHandler
from q1.tcp import ThreadingHTTPServer
import json
from pathlib import Path
import re
import tempfile
from threading import Lock, Thread
from urllib.parse import urlsplit

from baselines.q1_cli import execute
from q1.metrics import read
from q1.model_delay import delay_proxy, timed_calls
from q1.proxy import Recorder, serving
from q1.terminalbench import COMMIT
from q1.workloads import fixture_service
from q1_trace import write
from terminal_bench import run_guest


ROUTE = {"guest":"chat/completions","codex":"responses","claude":"messages"}
SUBJECT = re.compile(r"任务 (\d+)（([a-z0-9-]+)）")
ORIGINAL = re.compile(r"(?:用户原消息|原消息) message_[a-f0-9]{32}")


def tapes_for(index, side, tasks):
    data = read(index)
    if data.get("upstream_commit") != COMMIT:
        raise ValueError("tape bank must identify the pinned Terminal-Bench revision")
    result = {}
    for task in {t.name for t in tasks}:
        spec = data["tapes"][side][task]
        path = index.parent/(spec["path"] if isinstance(spec,dict) else spec)
        tape = read(path)
        calls = tape["calls"]
        if (not calls or len({c["lane"] for c in calls}) != 1 or
                any(c["ordinal"] != i or c["route"] != ROUTE[side] or c["status"] != "complete"
                    for i,c in enumerate(calls))):
            raise ValueError(f"{path}: expected a complete single-task {side} recording")
        for c in calls:
            offsets = [e["offset_ns"] for e in c["events"]]
            digest = hashlib.sha256("".join(e["wire"] for e in c["events"]).encode()).hexdigest()
            if not offsets or offsets != sorted(offsets) or offsets[0]<0 or digest != c["sha256"]:
                raise ValueError(f"{path}: invalid wire bytes or arrival offsets for call {c['ordinal']}")
        delivery = spec.get("delivery","files") if isinstance(spec,dict) else "files"
        if delivery not in ("message","files"):
            raise ValueError(f"{index}: invalid CLI delivery for {task}")
        result[task] = dict(tape,delivery=delivery)
    if len({(t["model"],t["temperature"]) for t in result.values()})!=1:
        raise ValueError("all tapes on a side must use the same model and sampling configuration")
    return result


def identify(path, body, tasks):
    if path == "/v1/chat/completions":
        for message in reversed(body["messages"]):
            content = message.get("content")
            if message.get("role")=="user" and isinstance(content,str) and ORIGINAL.search(content):
                subject = SUBJECT.search(content)
                if subject:
                    index, name = int(subject[1]),subject[2]
                    if index < len(tasks) and tasks[index].name==name:
                        return index
                    break
    else:
        m = re.fullmatch(r"/task-(\d+)/v1/(?:responses|messages)", path)
        if m and int(m[1]) < len(tasks):
            return int(m[1])
    raise ValueError("model request has no matching submitted task identity")


@contextmanager
def receiver(recorders, tasks, timeout):
    # This peer consumes the replay server's actual response stream and hashes
    # only bytes forwarded to the requesting gateway or CLI. No text is rewritten.
    receipts, errors, lock = [[] for _ in tasks], [], Lock()

    class Receive(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            conn = None
            headers_sent = False
            try:
                n = int(self.headers["Content-Length"])
                if not 0 < n <= 64*1024*1024:
                    raise ValueError("invalid request size")
                raw = self.rfile.read(n)
                path = urlsplit(self.path)
                index = identify(path.path,json.loads(raw),tasks)
                recorder = recorders[index]
                lane = recorder.source["calls"][0]["lane"] if recorder.source else "task-"+str(index)
                route = path.path.partition("/v1/")[2]
                destination = ("" if lane=="guest" else "/"+lane)+"/v1/"+route
                conn = HTTPConnection("127.0.0.1",recorder.port,timeout=timeout)
                conn.request("POST",destination+("?"+path.query if path.query else ""),raw,{"Content-Type":"application/json"})
                resp = conn.getresponse()
                if resp.status!=200:
                    raise ValueError(f"session {index}: recorder HTTP {resp.status}")
                ordinal = int(resp.getheader("X-Q1-Ordinal"))
                self.send_response(200)
                self.send_header("Content-Type",resp.getheader("Content-Type"))
                self.send_header("Transfer-Encoding","chunked")
                self.end_headers()
                headers_sent = True
                h, length = hashlib.sha256(), 0
                while chunk := resp.read1(65536):
                    self.wfile.write(f"{len(chunk):x}\r\n".encode()+chunk+b"\r\n")
                    self.wfile.flush()
                    h.update(chunk)
                    length += len(chunk)
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
                with lock:
                    receipts[index].append(dict(ordinal=ordinal,bytes=length,sha256=h.hexdigest()))
            except (KeyError, IndexError, TypeError, ValueError, OSError, HTTPException) as exc:
                with lock:
                    errors.append(str(exc))
                if not headers_sent:
                    self.send_error(409)
                self.close_connection = True
            finally:
                if conn:
                    conn.close()

    class Server(ThreadingHTTPServer):
        request_queue_size = 256

    with Server(("127.0.0.1",0),Receive) as http:
        thread = Thread(target=http.serve_forever,kwargs={"poll_interval":0.05},daemon=True)
        thread.start()
        try:
            yield http.server_port,receipts,errors
        finally:
            http.shutdown()
            thread.join()


def comparison(records, receipts):
    expected = [c["sha256"] for c in records.source["calls"]]
    actual = sorted(receipts,key=lambda r:r["ordinal"])
    matched = sum(r["ordinal"]==i and r["sha256"]==h for i,(r,h) in enumerate(zip(actual,expected)))
    ok = (len(expected)==len(records.calls)==len(actual)==matched and len(records.used)==len(expected)
          and all(c["status"]=="complete" for c in records.calls))
    return dict(recorded=len(expected),replayed=len(records.calls),client_identical=matched,passed=ok)


def batch(side, tasks, directory, timeout, *, bank=None, kernel=None, switches=None, trace_steps=False,
          model_delay="none", timing=None, seed=17):
    tapes = tapes_for(bank,side,tasks) if bank else {}
    with ExitStack() as stack:
        recorders = []
        for i,task in enumerate(tasks):
            folder = directory/"sessions"/str(i)
            if bank:
                rec = Recorder(folder,replay=tapes[task.name],sequential=True)
            else:
                from q1.terminal_cli import FixedTools
                rec = Recorder(folder,FixedTools(task))
            recorders.append(stack.enter_context(serving(rec)))
        port, receipts, errors = stack.enter_context(receiver(recorders,tasks,timeout))
        if not bank:
            port = stack.enter_context(delay_proxy(directory,model_delay,seed,timing,upstream=port,timeout=timeout))
        if side=="guest":
            with tempfile.TemporaryDirectory() as tmp:
                cfg = Path(tmp)/"boot.conf"
                cfg.write_text(f"MODEL_BASE_URL=http://10.0.2.2:{port}/v1\nMODEL_NAME={recorders[0].model}\n"+
                               "".join(f"{k}={v}\n" for k,v in (switches or {}).items()))
                rows = run_guest(tasks,directory,cfg,timeout,kernel=kernel, public_outputs=directory/"gateway-outputs.json")
        else:
            proxy = type("Endpoint",(),{"port":port,"model":recorders[0].model})
            fixture = stack.enter_context(fixture_service({}))
            def run(i):
                try:
                    return execute(side,tasks[i],i,fixture,proxy,directory/str(i),timeout,
                                   delivery=tapes[tasks[i].name]["delivery"] if bank else "files",
                                   trace_steps=trace_steps,fixed=not bank)
                except (OSError,RuntimeError,ValueError,TimeoutError) as err:
                    return dict(id=i,task=tasks[i].name,completed=False,passed=False,reason=str(err))
            with ThreadPoolExecutor(len(tasks)) as pool:
                rows = list(pool.map(run,range(len(tasks))))
    per_session = []
    for i,rec in enumerate(recorders):
        write(rec.directory/"received.json",receipts[i])
        if bank:
            per_session.append(dict(session=i,task=tasks[i].name,**comparison(rec,receipts[i])))
    score = None
    if bank:
        ok = not errors and all(r["passed"] for r in per_session)
        score = dict(status="PASS" if ok else "FAIL",reason="all session replies matched" if ok else "incomplete or unequal session replies",
                     sessions=per_session,errors=errors,**{k:sum(r[k] for r in per_session)
                     for k in ("recorded","replayed","client_identical")})
        score["identical"] = score["client_identical"]
        write(directory/"replay-check.json",score)
    calls = [dict(c,connection_id=f"{i}-{c.get('connection_id')}") for i,rec in enumerate(recorders) for c in rec.calls]
    if not bank:
        # FixedTools emits one native tool call followed by one final reply per task.
        calls = timed_calls(directory, 2 * len(tasks), recorded=len(calls))
    return rows,calls,score
