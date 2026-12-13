"""Validate native CLI tool results and follow their shell output cursors."""
import hashlib
import json
import re
import time


PAGE_TOKENS = 8192


class NativeShellError(ValueError):
    def __init__(self, call_id, logical, pending, content, exit_code=None):
        raw = content.encode("utf-8")
        self.receipt = dict(call_id=call_id, logical_round=logical, native_tool_error=True,
                            activity=pending["activity"] if pending else None,
                            result_bytes=len(raw), result_sha256=hashlib.sha256(raw).hexdigest(),
                            result=content, exit_code=exit_code)
        origin = "shell control" if pending else "recorded shell"
        details = "returned an error" if exit_code is None else f"exited with code {exit_code}"
        super().__init__(f"native {origin} {details} at round {logical} ({call_id})")


def tool_result_block(route, req, call_id):
    if route == "responses":
        for item in reversed(req.get("input", [])):
            if isinstance(item, dict) and item.get("type") == "function_call_output" and item.get("call_id") == call_id:
                return item
    else:
        for message in reversed(req.get("messages", [])):
            for block in reversed(message.get("content", []) if isinstance(message.get("content"), list) else []):
                if isinstance(block, dict) and block.get("type") == "tool_result" and block.get("tool_use_id") == call_id:
                    return block
    return None


def native_result(route, req, call_id, logical, pending):
    block = tool_result_block(route, req, call_id)
    if block is None:
        return None
    if route == "responses":
        return block.get("output")
    content = block.get("content", "")
    if isinstance(content, list):
        if not all(isinstance(b, dict) and b.get("type") == "text" and isinstance(b.get("text"), str) for b in content):
            return None
        content = "".join(b["text"] for b in content)
    if block.get("is_error"):
        if not isinstance(content, str):
            raise ValueError("native tool error has no text result")
        raise NativeShellError(call_id, logical, pending, content)
    return content


class InterpreterResultError(ValueError):
    receipt_field = "native_interpreter_error"

    def __init__(self, call_id, logical, block, status):
        result = json.dumps(block, ensure_ascii=False, separators=(",", ":"))
        raw = result.encode()
        self.receipt = dict(call_id=call_id, logical_round=logical, exit_code=status.get("exit_code"),
                            reason=status.get("reason"), result=result, result_bytes=len(raw),
                            result_sha256=hashlib.sha256(raw).hexdigest())
        super().__init__(f"resident interpreter {call_id} did not complete round {logical}: "
                         f"{self.receipt['reason']} (exit {self.receipt['exit_code']})")


def require_interpreter_result(route, req, call_id, logical, *, allow_running=False):
    block = tool_result_block(route, req, call_id)
    if block is None:
        raise InterpreterResultError(call_id, logical, None, {"reason": "missing tool result"})
    content = block.get("output" if route == "responses" else "content")
    # Codex may put a timing prefix before the MCP server's JSON text block.
    texts = ([part.get("text") for part in content if isinstance(part, dict) and part.get("type") in ("text", "input_text")]
             if isinstance(content, list) else [content])
    statuses = []
    for text in texts:
        if not isinstance(text, str):
            continue
        try:
            status = json.loads(text)
        except ValueError:
            continue
        if (isinstance(status, dict) and (type(status.get("exit_code")) is int
                or ("exit_code" in status and status["exit_code"] is None))
                and isinstance(status.get("reason"), str) and isinstance(status.get("output"), str)):
            statuses.append(status)
    status = statuses[0] if len(statuses) == 1 else {"reason": "missing or ambiguous interpreter status"}
    running = (allow_running and status["reason"] == "running" and status.get("exit_code") is None
               and status.get("output") == "")
    if block.get("is_error") or not (running or (status["reason"] == "exit" and status.get("exit_code") == 0)):
        raise InterpreterResultError(call_id, logical, block, status)
    return status


def observe_interpreter(route, req, logical, ordinal, pending, tool, resumable):
    source = f"call_{ordinal - 1}"
    status = require_interpreter_result(route, req, source, logical, allow_running=resumable)
    running = status["reason"] == "running"
    if not running and pending is None:
        return None
    activity = status.get("activity")
    if (not isinstance(activity, str) or not re.fullmatch("[0-9a-f]{32}", activity)
            or (pending and pending["activity"] != activity)):
        raise ValueError("resident continuation lost its activity")
    page = status["output"].encode()
    result = json.dumps(status, sort_keys=True, separators=(",", ":")).encode()
    receipt = dict(round=logical, source=source, activity=activity, state="running" if running else "completed",
                   exit_code=status["exit_code"], offset=0, next_offset=len(page),
                   page_sha256=hashlib.sha256(page).hexdigest(), result_bytes=len(result),
                   result_sha256=hashlib.sha256(result).hexdigest())
    if pending:
        receipt["since_control_ns"] = time.monotonic_ns() - pending["sent_ns"]
    if not running:
        return receipt, None, None
    args = dict(code="", resume=activity)
    receipt.update(kind="session_result", id=f"call_{ordinal}", arguments=args)
    return receipt, (*tool, args), dict(activity=activity, sent_ns=time.monotonic_ns())


def codex_page(text):
    parts = re.split(r"(?m)^(?:Final output|Output):\n", text, maxsplit=1)
    header, content = parts if len(parts) == 2 else (text, "")
    running = re.search(r"(?m)^Process running with session ID (\d+)\s*$", header)
    exited = re.search(r"(?m)^Process exited with code (-?\d+)\s*$", header)
    if bool(running) == bool(exited):
        return None
    return (running[1] if running else None, int(exited[1]) if exited else None, content.encode())


def claude_page(text, pending):
    if not pending:
        match = re.fullmatch(r"Command running in background with ID: ([A-Za-z0-9_-]+)\. Output is being written to: [^\r\n]+\s*",text)
        return (match[1], None, b"") if match else None
    import xml.etree.ElementTree as ET
    # A TaskOutput read returns accumulated output. The adapter stores its
    # digest and verifies the already observed prefix before advancing.
    try:
        fields = ET.fromstring("<receipt>" + text + "</receipt>")
    except ET.ParseError as exc:
        raise ValueError("invalid CLI task output") from exc
    state = fields.findtext("status")
    if fields.findtext("task_id") != pending["activity"] or state not in ("running", "completed", "failed"):
        raise ValueError("CLI task ended unexpectedly or changed identity")
    data = (fields.findtext("output") or "").encode()
    prefix = data[:pending["offset"]]
    if len(prefix) != pending["offset"] or hashlib.sha256(prefix).hexdigest() != pending["prefix_sha256"]:
        raise ValueError("CLI task returned different bytes before the current offset")
    value = fields.findtext("exit_code")
    if state != "running" and value is None:
        raise ValueError("CLI task returned no terminal exit")
    return pending["activity"], None if state == "running" else int(value), data


def require_foreground_bash_result(req, call_id, logical):
    text = native_result("messages", req, call_id, logical, None)
    if not isinstance(text, str):
        raise ValueError(f"missing native Bash result for {call_id} at round {logical}")
    running = claude_page(text, None)
    if running:
        raise ValueError(f"native Bash {call_id} is still running as {running[0]} at fixed round {logical}")


def observe(route, req, tools, logical, ordinal, pending, catalog):
    source = "call_" + str(ordinal-1)
    text = native_result(route, req, source, logical, pending)
    if not isinstance(text, str):
        if pending:
            raise ValueError("missing native result for the outstanding shell control")
        raise ValueError(f"missing native shell result for {source} at round {logical}")
    page = codex_page(text) if route == "responses" else claude_page(text,pending)
    if page is None:
        if pending:
            raise ValueError("missing terminal status for native shell control")
        return None
    activity, code, data = page
    if pending is None and code is not None:
        if code != 0:
            raise NativeShellError(source, logical, None, text, exit_code=code)
        return None
    if pending and activity is not None and activity != pending["activity"]:
        raise ValueError("native shell continuation changed activity")
    if pending:
        activity = pending["activity"]
    offset = pending["offset"] if pending else 0
    chunk = data[offset:] if route == "messages" else data
    if re.search(r"(?:…|\.\.\.)\s*\d+ (?:tokens|characters|bytes) truncated",text):
        raise ValueError("CLI truncated the observed shell page")
    receipt = dict(round=logical, source=source, activity=activity, state="running" if code is None else "completed",
                   exit_code=code, offset=offset, next_offset=offset+len(chunk), page_sha256=hashlib.sha256(chunk).hexdigest(),
                   result_sha256=hashlib.sha256(text.encode()).hexdigest(), result_bytes=len(text.encode()))
    if pending:
        receipt["since_control_ns"] = time.monotonic_ns()-pending["sent_ns"]
    if code is not None:
        return receipt, None, None
    name = "write_stdin" if route == "responses" else "TaskOutput"
    for ns, tool, schema in catalog(tools):
        if tool == name:
            args = (dict(session_id=int(activity), chars="", yield_time_ms=5000) if route == "responses"
                    else dict(task_id=activity, block=True, timeout=30000))
            if route == "responses" and "max_output_tokens" in (schema.get("properties") or {}):
                args["max_output_tokens"] = PAGE_TOKENS
            receipt.update(kind=name,id="call_"+str(ordinal),arguments=args)
            state = dict(activity=activity,offset=receipt["next_offset"],sent_ns=time.monotonic_ns())
            if route == "messages":
                state["prefix_sha256"] = hashlib.sha256(data).hexdigest()
            return receipt, (ns,tool,args), state
    raise ValueError("CLI returned a live process without its native polling tool")


def verify_controls(row, plan):
    # The guest uses observe() without the host-side evidence readers installed.
    from q1.linux_wire import verify_controls as verify
    return verify(row, plan)
