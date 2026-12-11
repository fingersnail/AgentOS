"""Measure only the newly submitted task with the CLI's normal logged-in provider."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from uuid import UUID

from q1.grading import assess
from q1.steps import reduce_trace
from q1.workloads import reply_content, request


def counts(value):
    keys = ("input_tokens", "output_tokens", "cached_input_tokens", "cache_read_input_tokens",
            "cache_creation_input_tokens", "reasoning_output_tokens")
    return {k:value[k] for k in keys if type(value.get(k)) is int and value[k] >= 0}


def codex_calls(thread_id, days):
    if not thread_id:
        return []
    try:
        identifier = str(UUID(thread_id))
    except ValueError:
        return []
    sessions = Path(os.environ.get("CODEX_HOME", Path.home()/".codex"))/"sessions"
    calls = []
    for day in sorted(set(days)):
        for path in (sessions/day).glob("rollout-*-"+identifier+".jsonl"):
            previous = None
            with path.open() as source:
                for line in source:
                    if '"token_count"' not in line:
                        continue
                    event = json.loads(line)
                    data = event.get("payload", {})
                    if event.get("type") != "event_msg" or data.get("type") != "token_count":
                        continue
                    info = data.get("info") or {}
                    used = counts(info.get("last_token_usage") or {})
                    total = info.get("total_token_usage")
                    if not used or total == previous:
                        continue
                    previous = total
                    calls.append(dict(source="codex.token_count", ended_at=event.get("timestamp"), **used,
                                      start_ns=None, first_token_ns=None, end_ns=None))
    return calls


def run_logged(side, task, index, port, directory, timeout, trace=False, interpreter=None, answer_dir=None):
    directory.mkdir(parents=True, exist_ok=True)
    day = lambda: datetime.now(timezone.utc).strftime("%Y/%m/%d")
    start_day = day()
    if side == "codex":
        argv = ["codex", "exec", "--json", "--skip-git-repo-check", "--sandbox", "workspace-write", "-"]
    elif side == "claude":
        argv = ["claude", "--print", "--verbose", "--output-format", "stream-json", "--include-partial-messages",
                "--no-session-persistence", "--strict-mcp-config", "--tools", "Read,Write,Edit,Bash",
                "--allowedTools", "Read,Write,Edit,Bash", "--permission-mode", "dontAsk"]
    else:
        raise ValueError("unknown logged-in CLI")
    env = {**os.environ,"Q1_RSS_SERIES":"1"}
    if interpreter:
        argv = [sys.executable,str(interpreter),*argv]
        stats = directory.resolve()/"interpreter.jsonl"
        stats.touch()
        env["M7_INTERPRETER_STATS"] = str(stats)
    monitor = Path(__file__).resolve().parents[1]/"q1"/"account.py"
    argv = [sys.executable, "-B", str(monitor), str(directory.resolve()/"usage.json"), *argv]
    calls, active, summary_usage = [], None, {}
    api_ms = None
    reply, thread_id, error_kind = None, None, None
    first = time.monotonic_ns()
    with (tempfile.TemporaryDirectory(prefix="q1-task-") as tmp, tempfile.TemporaryFile(mode="w+") as errors,
          tempfile.TemporaryDirectory(prefix="q1-syscalls-") as scratch):
        windows = {}
        trace_prefix = Path(scratch)/"task"
        if trace:
            argv = ["strace","-ff","-qq","-ttt","-T","-s","0","-yy","-e","trace=execve,read,write",
                    "-o",str(trace_prefix),*argv]
        proc = subprocess.Popen(argv, cwd=tmp, env=env,
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors,
                                text=True, errors="replace", start_new_session=True)
        def expire():
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        timer = threading.Timer(timeout, expire)
        timer.start()
        try:
            try:
                with proc.stdin:
                    proc.stdin.write(request(task, index, port, False)["prompt"]+"\n")
            except BrokenPipeError:
                pass  # The CLI can report a launch failure before reading the task.
            with proc.stdout:
                for line in proc.stdout:
                    now = time.monotonic_ns()
                    try:
                        event = json.loads(line)
                    except ValueError:
                        continue
                    if not isinstance(event, dict):
                        continue
                    kind = event.get("type")
                    if side == "codex":
                        item = event.get("item", {})
                        if trace and item.get("type")=="command_execution":
                            if kind=="item.started":
                                windows[item["id"]] = {"start_utc_ns":time.time_ns()}
                            elif kind=="item.completed" and item.get("id") in windows:
                                windows[item["id"]]["end_utc_ns"] = time.time_ns()
                        if kind == "thread.started":
                            thread_id = event.get("thread_id")
                        elif kind == "item.completed" and item.get("type") == "agent_message":
                            reply = item.get("text")
                        elif kind == "turn.completed":
                            summary_usage = counts(event.get("usage", {}))
                        elif kind in ("error", "turn.failed"):
                            diagnostic = str(event.get("error", event.get("message", "")))
                            error_kind = "authentication" if re.search(r"(?i)unauthorized|not logged in|authentication|invalid_api_key", diagnostic) else kind
                    else:
                        part = event.get("event", {})
                        if kind == "stream_event" and part.get("type") == "message_start":
                            active = dict(source="claude.message_stream", start_ns=now, first_token_ns=None, end_ns=None,
                                          **counts(part["message"].get("usage", {})))
                        elif active and part.get("type") == "content_block_delta":
                            if active["first_token_ns"] is None:
                                active["first_token_ns"] = now
                        elif active and part.get("type") == "message_delta":
                            active.update(counts(part.get("usage", {})))
                        elif active and part.get("type") == "message_stop":
                            active["end_ns"] = now
                            calls.append(active)
                            active = None
                        elif kind == "result":
                            duration = event.get("duration_api_ms")
                            if type(duration) in (int, float) and duration >= 0:
                                api_ms = duration
                            if event.get("is_error"):
                                error_kind = ("authentication" if re.search(r"(?i)unauthorized|not logged in|authentication|invalid_api_key",
                                              str(event.get("result", ""))) else "result.is_error")
                            else:
                                reply = event.get("result")
                            summary_usage = counts(event.get("usage", {}))
            rc = proc.wait()
        finally:
            timer.cancel()
            if proc.poll() is None:
                expire()
                proc.wait()
        end = time.monotonic_ns()
        if side == "codex":
            calls = codex_calls(thread_id, (start_day, day()))
        if trace:
            bounded = [w for w in windows.values() if "end_utc_ns" in w]
            phases = reduce_trace(trace_prefix,Path(tmp),bounded)
            phases["open_steps"] = len(windows)-len(bounded)
            (directory/"steps.json").write_text(json.dumps(phases))
        completed = rc == 0 and not error_kind and isinstance(reply,str)
        grade = assess(task,reply_content(reply) if completed else None,
                       (answer_dir or directory/"answers")/f"{index:04d}-{task.name}")
        if not completed:
            errors.seek(0)
            # Select a fixed diagnostic code without exporting any session or provider text.
            diagnostic = errors.read(65536)
            if isinstance(reply, str):
                diagnostic += reply
            match = re.search(r"(?i)\b(unauthorized|usage limit|rate limit|not logged in|authentication|quota)\b", diagnostic)
            reason = match.group().lower() if match else error_kind or "missing final reply"
            grade["reason"] = f"{side} exit={rc}, {reason}"
    usage_file = directory/"usage.json"
    return dict(id=index, task=task.name, completed=bool(completed),
                **grade, calls=calls, aggregate_usage=summary_usage, api_duration_ms=api_ms,
                start_ns=first,end_ns=end,elapsed_ns=end-first,
                usage=json.loads(usage_file.read_bytes()) if usage_file.is_file() else None)
