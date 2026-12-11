"""Drive the normal Terminal-Bench runner through the real D34 server and a local Responses peer."""
from contextlib import contextmanager, ExitStack
import csv
from datetime import datetime
import json
from pathlib import Path
from select import select
import subprocess
import sys
import tempfile
from threading import Thread

from benchmarks.core import ROOT
from q1.grading import digest

KEY = "fixture-private-credential-0153"
LOG_FIELDS = {"timestamp","model","status","input_tokens","output_tokens","cached_tokens","first_token_ms","total_ms"}


@contextmanager
def forward_fixture(output):
    sys.path.insert(0, str(ROOT/"tools/model-forward"))
    sys.path.insert(0, str(ROOT/"tools"))
    from forward import Server, LoopbackResponses
    from tls_fixture import fixture, write_config
    from tls_relay import proxy
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        directory = Path(tmp)
        upstream = subprocess.Popen(["node", str(Path(__file__).with_name("quality-responses.mjs"))],
                                    stdout=subprocess.PIPE, text=True)
        try:
            if not select([upstream.stdout], [], [], 10)[0]:
                raise RuntimeError("local Responses peer did not start")
            server = stack.enter_context(Server(0, "terminal-fixed", LoopbackResponses(int(upstream.stdout.readline())), output, 2))
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            stack.callback(thread.join)
            stack.callback(server.shutdown)
            tls = stack.enter_context(fixture(directory))
            port = stack.enter_context(proxy(tls.server_context, server.server_port))
            config = directory/"guest.conf"
            write_config(config, dict(MODEL_NAME="terminal-fixed", MODEL_API_KEY=KEY,
                                      MODEL_BASE_URL=f"https://10.0.2.2:{port}/v1", TLS_CA_PEM=tls.root_pem))
            yield config, output/"calls.jsonl"
        finally:
            upstream.terminate()
            upstream.wait()
            upstream.stdout.close()


def audit(directory):
    with (directory/"quality.csv").open() as table:
        rows = list(csv.DictReader(table))
    log = (directory/"forward/calls.jsonl").read_bytes()
    calls = [json.loads(line) for line in log.splitlines()]
    if not calls or any(set(c) != LOG_FIELDS or c["model"] != "terminal-fixed" for c in calls):
        raise ValueError("unexpected fixture log schema")
    result = json.loads((directory/"quality.json").read_bytes())
    trial, = result["trials"]
    if result.get("schema",1)>=2:
        receipt = Path(trial["check_record"])
        receipt.resolve().relative_to(directory.resolve())
        grade = json.loads(receipt.read_bytes())
        data = (receipt.parent/grade["output"]).read_bytes()
        if (grade["sha256"]!=digest(data) or trial["answer_sha256"]!=grade["sha256"] or
                grade["reference_equal"] is not True or not grade["first"]["passed"] or
                any(not (receipt.parent/"first"/name).is_file() for name in ("stdout.log","stderr.log"))):
            raise ValueError("missing or inconsistent archived answer and original checker output")
    if trial["log_start"] != 0 or trial["log_end"] != len(log):
        raise ValueError("reported trial offsets differ from the dedicated log")
    def in_window(c):
        utc = datetime.fromisoformat(c["timestamp"].replace("Z","+00:00")).timestamp()
        start = round(utc * 1e9) - trial["utc_offset_ns"]
        return trial["start_ns"] <= start < trial["end_ns"]
    measured = [c for c in calls if in_window(c)]
    if (not measured or any(c["status"] != 200 for c in measured)
            or sum(int(r["log_calls"]) for r in rows) != len(calls)
            or sum(int(r["outside_calls"]) for r in rows) != len(calls)-len(measured)
            or sum(int(r["calls"]) for r in rows) != len(measured)):
        raise ValueError("report request count differs from calls.jsonl")
    for key in ("input_tokens", "output_tokens"):
        if sum(int(r[key]) for r in rows) != sum(c[key] for c in measured):
            raise ValueError("report usage differs from calls.jsonl")
    for file in directory.rglob("*"):
        if file.is_file():
            data = file.read_bytes()
            for marker in (KEY, "-----BEGIN", "Bearer ", '"tool_calls"', '"messages"', "委托输入 ", "用户原消息 "):
                if marker.encode() in data:
                    raise ValueError("private data present in smoke output")
    return dict(status="PASS", log_calls=len(calls), outside_calls=len(calls)-len(measured), calls=len(measured),
                input_tokens=sum(c["input_tokens"] for c in measured), output_tokens=sum(c["output_tokens"] for c in measured),
                forward_schema="verified", private_markers=0)
