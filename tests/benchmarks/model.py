from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import re
import selectors
import shutil
import subprocess
import sys
import tempfile

from .core import Experiment, InvalidObservation, Pending, ROOT, expect_equal, integer, one, require, sweep
from .streams import overlap


@contextmanager
def service(command, pattern):
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        with selectors.DefaultSelector() as ready:
            ready.register(proc.stdout, selectors.EVENT_READ)
            require(ready.select(10), "timed out starting " + str(command[1]))
            line = proc.stdout.readline().strip()
        match = re.fullmatch(pattern, line)
        require(match, "fixture did not report readiness: " + str(command[1]))
        yield match
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdin.close()
        proc.stdout.close()


@contextmanager
def provider(params, seed, args):
    if not shutil.which("node"):
        raise Pending("missing Node for the fixed model provider")
    try:
        import cryptography  # noqa: F401 — required by the existing local TLS fixture
    except ImportError:
        raise Pending("missing Python cryptography for local TLS fixture") from None
    with tempfile.TemporaryDirectory(prefix="m5-model-") as tmp, ExitStack() as stack:
        wd = Path(tmp)
        script = {**params, "seed": seed, "first_token_ms": args.first_token_ms, "token_interval_ms": args.token_interval_ms}
        (wd / "script.json").write_text(json.dumps(script))
        port = stack.enter_context(service(["node", str(Path(__file__).with_name("model-provider.mjs")), str(wd)],
                                           r"port=(\d+)"))[1]
        config = wd / "tls.conf"
        stack.enter_context(service([sys.executable, "-B", str(ROOT / "tools/tls-proxy.py"), "serve", "--upstream-port",
                                     port, "--config-out", str(config), "--model-name", "m5-script"],
                                    r"tls-proxy: listening=127\.0\.0\.1:\d+ upstream=127\.0\.0\.1:\d+"))
        yield wd, config


def audit_provider(wd, params, seed):
    requests = [json.loads(line) for line in (wd / "requests.jsonl").read_text().splitlines()]
    prompts = []
    for request in requests:
        options = request.get("stream_options")
        usage = options.get("include_usage") if isinstance(options, dict) else None
        expect_equal((request.get("model"), request.get("stream"), usage),
                     ("m5-script", True, True), "provider request options")
        messages = request.get("messages")
        expect_equal(len(messages), 1, "provider message count")
        content = messages[0].get("content") if isinstance(messages[0], dict) else None
        if not isinstance(content, str):
            raise InvalidObservation(f"expected a text prompt, observed {messages!r}", {})
        expect_equal(messages[0], {"role": "user", "content": content}, "provider message")
        prompts.append(content)
    expected = [f"M5 step {i} seed {seed}" for i in range(params["steps"])]
    expect_equal(sorted(prompts), sorted(expected), "prompts received by provider")
    return {"provider_requests": len(requests), "provider_connections": int((wd / "connections").read_text()),
            "provider_request_connections": int((wd / "request-connections").read_text())}


def model_steps(records, params, seed):
    n = params["steps"]
    rows = sorted((r for r in records if r["kind"] == "model-step"), key=lambda r: r["i"])
    require([r["i"] for r in rows] == list(range(n)), "fixed model step set differs")
    metrics = {k: [] for k in ("queue_ns", "first_token_ns", "stream_ns", "step_exec_ns")}
    replies, total = [], seed
    requests, execution = [], []
    for i,r in enumerate(rows):
        queued, sent, first, last = (integer(r[k], k) for k in ("queued_ns", "sent_ns", "first_ns", "last_ns"))
        begin, end = (integer(r[k], k) for k in ("begin_ns", "end_ns"))
        require(queued <= sent <= first <= last <= begin <= end and (not execution or execution[-1][1] <= begin),
                "model or execution timing out of order")
        reply = "add " + str(seed+i+1)
        total += seed+i+1
        if r["reply"] != reply or r["value"] != total:
            raise InvalidObservation(f"step {i}: expected {(reply, total)!r}, observed {(r['reply'], r['value'])!r}", {})
        requests.append((sent, last))
        execution.append((begin, end))
        replies.append(reply)
        for name, value in zip(metrics, [sent-queued, first-sent, last-first, end-begin]):
            metrics[name].append(value)
    expected = {"kind": "outcome", "result": total, "reply": replies, "input_tokens": 5*n, "output_tokens": 3*n}
    actual = one(records, "outcome")
    if actual != expected:
        raise InvalidObservation(f"D20 outcome expected {expected}, observed {actual}", metrics)
    metrics["model_execution_overlap_ns"] = overlap(requests, execution)
    return metrics


def experiment():
    return Experiment("q3-model", "bench-q3", sweep("steps", [4, 16]), model_steps)
