"""Loopback-only deterministic tool-call provider for the real noninteractive clients."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import threading
import time
from urllib.parse import urlsplit

from clients import SESSION_TIMEOUT_MAX, SESSION_TIMEOUT_MIN


def catalog(tools, namespace=None):
    for tool in tools:
        if tool.get("type") == "namespace":
            yield from catalog(tool.get("tools", []), tool["name"])
        elif tool.get("name"):
            yield namespace, tool["name"], tool.get("parameters", tool.get("input_schema", {}))


def invocation(tools, code, persistent, *, fixed_file=False, foreground_wait_ms=None, sync_shell=False,
               adapter_wait_ms=0, job_lifetime_ms=None, terminal_job_lifetime_ms=None, replay=None,
               observe_shell=False, reference_shell_budget=False, wait_for_exit=False):
    lifetime = job_lifetime_ms or terminal_job_lifetime_ms
    if foreground_wait_ms is not None and (type(foreground_wait_ms) is not int or foreground_wait_ms <= 0):
        raise ValueError("foreground_wait_ms must be a positive integer")
    if sync_shell:
        if persistent or not fixed_file or foreground_wait_ms is None:
            raise ValueError("synchronous shell requires a fixed noninteractive foreground budget")
        budget = max(foreground_wait_ms, adapter_wait_ms)
        if terminal_job_lifetime_ms and terminal_job_lifetime_ms > budget:
            raise ValueError("the registered synchronous shell cannot return a continuing activity after its foreground budget")
        command = "exec /step-clock python3 -c " + shlex.quote(code)
        for namespace, name, schema in catalog(tools):
            properties = schema.get("properties", {})
            if name in ("shell", "shell_command") and "command" in properties and "timeout_ms" in properties:
                value = ["/bin/bash", "-c", command] if properties["command"].get("type") == "array" else command
                return namespace, name, dict(command=value, timeout_ms=job_lifetime_ms or budget)
        offered = sorted(n for _, n, _ in catalog(tools) if n in ("shell", "shell_command", "exec_command"))
        raise ValueError(f"Codex did not declare a synchronous shell with timeout_ms; shell tools: {offered}")
    for namespace, name, schema in catalog(tools):
        full = f"{namespace or ''}.{name}".lower()
        if persistent and "session" in full and name.lower().endswith("python"):
            args = {"code": code}
            properties = schema.get("properties", {})
            bounds = properties.get("timeout")
            # A client may strip numeric constraints when converting an MCP
            # tool to a function schema. The session server still enforces them.
            if bounds is not None:
                floor = max(SESSION_TIMEOUT_MIN, bounds.get("minimum", SESSION_TIMEOUT_MIN))
                ceiling = min(SESSION_TIMEOUT_MAX, bounds.get("maximum", SESSION_TIMEOUT_MAX))
                if floor > ceiling:
                    raise ValueError("resident tool has no supported timeout")
            if adapter_wait_ms:
                if type(adapter_wait_ms) is not int or adapter_wait_ms < 0:
                    raise ValueError("resident adapter wait must be positive integer milliseconds")
                seconds = adapter_wait_ms / 1000
                if bounds is None or not floor <= seconds <= ceiling:
                    raise ValueError("resident tool cannot represent the registered timeout")
                args["timeout"] = seconds
            if wait_for_exit and bounds is not None:
                # A final observation must collect the exit of the existing process.
                # Its signed yield interval stays inside the observer. The enclosing
                # interpreter can wait up to the child budget and the tool's own cap.
                if lifetime is not None:
                    ceiling = min(lifetime / 1000, ceiling)
                args["timeout"] = max(args.get("timeout", 0), floor, ceiling)
                if (lifetime and lifetime > args["timeout"] * 1000 and replay is not None
                        and {"job_lifetime_ms", "resume", "replay"} <= properties.keys()):
                    args["job_lifetime_ms"] = lifetime
            if replay is not None and "replay" in properties:
                args["replay"] = replay
            return namespace, name, args
        if not persistent and name in ("exec_command", "shell_command", "shell", "Bash", "bash"):
            command = "exec /step-clock python3 -c " + shlex.quote(code)
            properties = schema.get("properties", {})
            if "cmd" in properties:
                from shell_continuation import PAGE_TOKENS
                # The first live page is part of the same byte stream as later write_stdin results.
                args = {"cmd": command, "max_output_tokens": PAGE_TOKENS if job_lifetime_ms or observe_shell else 100}
            elif properties.get("command", {}).get("type") == "array":
                args = {"command": ["/bin/bash", "-c", command]}
            else:
                args = {"command": command}
            # The fixed file script has no polling turn. Use the same initial
            # foreground wait as the guest when the native tool advertises it.
            can_wait = fixed_file and name == "exec_command" and "yield_time_ms" in properties
            if name == "bash" and "description" in properties and "timeoutMs" in properties:
                args["description"] = "Run the recorded terminal step"
                if lifetime or foreground_wait_ms:
                    args["timeoutMs"] = max(lifetime or foreground_wait_ms, adapter_wait_ms)
                return namespace, name, args
            if foreground_wait_ms is not None and not can_wait:
                # An observed Bash command may yield early. Its native timeout can enforce the
                # whole foreground window when the signed child also ends at that exact boundary.
                if not (fixed_file and name == "Bash" and reference_shell_budget and observe_shell
                        and lifetime == foreground_wait_ms and "timeout" in properties):
                    raise ValueError("fixed foreground wait requires exec_command.yield_time_ms")
                bounds = properties["timeout"]
                if not bounds.get("minimum", 0) <= lifetime <= bounds.get("maximum", float("inf")):
                    raise ValueError("native Bash cannot represent the signed timeout")
            if name == "Bash" and lifetime and "timeout" in properties:
                # This is a command timeout, not an initial foreground wait.
                args["timeout"] = lifetime
            if can_wait:
                args["yield_time_ms"] = max(foreground_wait_ms or 30_000, adapter_wait_ms)
            return namespace, name, args
    raise ValueError("requested execution tool missing: " + str([(ns,n) for ns,n,_ in catalog(tools)]))


def session_turn(tools, session, ordinal, session_id, wait_ms):
    """Encode a planned move on a single interactive CLI process."""
    if type(wait_ms) is not int or wait_ms <= 0:
        raise ValueError("interactive replay needs its registered foreground wait")
    name = "exec_command" if ordinal == 0 else "write_stdin"
    if ordinal == 0:
        args = dict(cmd=session["open"], tty=True)
    else:
        if session_id is None:
            raise ValueError("interactive CLI did not return a live session")
        args = dict(session_id=session_id, chars=session["writes"][ordinal - 1])
    args["yield_time_ms"] = wait_ms
    for namespace, tool, schema in catalog(tools):
        properties = schema.get("properties", {})
        if tool == name and set(args) <= set(properties):
            if "max_output_tokens" in properties:
                args["max_output_tokens"] = 512
            return namespace, name, args
    raise ValueError(f"interactive replay requires the native {name} arguments")


def terminal_return(output, wait_ms, round_trip_ns):
    wall = re.search(r"(?m)^Wall time:\s*([\d.]+) seconds?\s*$", output)
    native_ns = round(float(wall.group(1)) * 1_000_000_000) if wall else None
    elapsed = native_ns if native_ns is not None else round_trip_ns
    if re.search(r"(?m)^Process exited with code -?\d+\s*$", output):
        reason = "process_exit"
    elif re.search(r"(?m)^Process running with session ID \d+\s*$", output):
        reason = "yield" if elapsed >= wait_ms * 1_000_000 else "output_idle"
    else:
        reason = "missing_process_status"
    receipt = dict(yield_time_ms=wait_ms, waited_ns=elapsed, return_reason=reason,
                   clock="cli_wall" if native_ns is not None else "provider_round_trip", round_trip_ns=round_trip_ns)
    marker = re.search(r"(?m)^Q544 (\{[^\r\n]+\})\s*$", output)
    if marker:
        receipt["guest_observation"] = json.loads(marker.group(1))
    return receipt


def logical_usage(body):
    size = len(body.encode("utf-8"))
    return {"input_tokens": 8, "output_tokens": max(1, (size + 3) // 4),
            "logical_output_bytes": size, "token_count_rule": "logical-utf8-ceil4-v1"}


def logical_call(name, values):
    return json.dumps([[name, values]], ensure_ascii=False, separators=(",", ":"))


def events(route, i, tool, answer, logical=None, *, control=False):
    text = tool is None
    call = "call_" + str(i)
    usage = logical_usage(answer if logical is None else logical)
    if control:
        usage.pop("logical_output_bytes")
        usage.pop("token_count_rule")
    if route == "messages":
        block = (dict(type="text", text=answer) if text else
                 dict(type="tool_use", id=call, name=tool[1], input=tool[2]))
        stop = "end_turn" if text else "tool_use"
        msg = dict(id=f"msg_{i}", type="message", role="assistant", model="m7-fixture",
                   content=[block], stop_reason=stop, stop_sequence=None, usage=usage)
        initial = dict(type="text", text="") if text else block | dict(input={})
        delta = dict(type="text_delta", text=answer) if text else dict(type="input_json_delta", partial_json=json.dumps(tool[2]))
        return msg, [dict(type="message_start", message=msg | dict(content=[], stop_reason=None)),
                     dict(type="content_block_start", index=0, content_block=initial),
                     dict(type="content_block_delta", index=0, delta=delta), dict(type="content_block_stop", index=0),
                     dict(type="message_delta", delta=dict(stop_reason=stop, stop_sequence=None), usage=usage),
                     dict(type="message_stop")]
    item_id = "item_" + str(i)
    response = dict(id=f"resp_{i}", object="response", model="m7-fixture", created_at=1,
                    status="completed", usage=usage | dict(total_tokens=usage["input_tokens"] + usage["output_tokens"]))
    if text:
        block = dict(type="output_text", text=answer, annotations=[])
        item = dict(type="message", id=item_id, role="assistant", content=[block], status="completed")
        partial = item | dict(status="in_progress", content=[])
        deltas = [dict(type="response.content_part.added", item_id=item_id, output_index=0, content_index=0, part=block|dict(text="")),
                  dict(type="response.output_text.delta", item_id=item_id, output_index=0, content_index=0, delta=answer),
                  dict(type="response.output_text.done", item_id=item_id, output_index=0, content_index=0, text=answer),
                  dict(type="response.content_part.done", item_id=item_id, output_index=0, content_index=0, part=block)]
    else:
        ns, name, args = tool
        item = dict(type="function_call", id=item_id, call_id=call, name=name, arguments=json.dumps(args), status="completed")
        if ns:
            item["namespace"] = ns
        partial = item | dict(arguments="", status="in_progress")
        deltas = [dict(type="response.function_call_arguments.delta", item_id=item_id, output_index=0, delta=item["arguments"]),
                  dict(type="response.function_call_arguments.done", item_id=item_id, output_index=0, arguments=item["arguments"])]
    response["output"] = [item]
    return response, [dict(type="response.created", response=response|dict(status="in_progress", output=[])),
                      dict(type="response.output_item.added", output_index=0, item=partial), *deltas,
                      dict(type="response.output_item.done", output_index=0, item=item),
                      dict(type="response.completed", response=response)]


class ArrivalBarrier:
    """Release one batch after all arrivals, expiring only when arrivals stop."""
    def __init__(self, size, timeout, action):
        self.remaining = size
        self.timeout = timeout
        self.action = action
        self.condition = threading.Condition()
        self.deadline = None
        self.broken = False

    def abort(self):
        with self.condition:
            if self.remaining:
                self.broken = True
                self.condition.notify_all()

    def wait(self):
        with self.condition:
            if self.broken or not self.remaining:
                raise threading.BrokenBarrierError
            self.remaining -= 1
            self.deadline = time.monotonic() + self.timeout
            if not self.remaining:
                try:
                    self.action()
                except BaseException:
                    self.broken = True
                    raise
                finally:
                    self.condition.notify_all()
            while self.remaining and not self.broken:
                left = self.deadline - time.monotonic()
                if left <= 0:
                    self.abort()
                else:
                    self.condition.wait(left)
            if self.broken:
                raise threading.BrokenBarrierError


class ReadyClients:
    def __init__(self, size, timeout):
        self.released = None
        self.barrier = ArrivalBarrier(size, timeout, self.release)

    def release(self):
        self.released = time.monotonic_ns()

    def arrive(self):
        entered = time.monotonic_ns()
        self.barrier.wait()
        return entered, self.released


class ReplayHTTPServer(ThreadingHTTPServer):
    request_queue_size = 256


class Replay:
    def __init__(self, codes, persistent, work, ready_clients=None, template=None, plan=None, *, cli=None, lane=0):
        self.codes, self.persistent, self.work = codes, persistent, Path(work) if work is not None else None
        self.sent, self.tools, self.errors = [], [], []
        self.cli = cli
        self.lane = lane
        self.bash_results = []
        self.ready_clients = ready_clients
        self.template = template
        self.plan = plan
        self.replies = []
        self.rendezvous = None
        self.turns = 0
        self.polls = 0
        self.session_id = None
        self.pending_shell = None
        self.resumable = False
        self.shell_controls = []
        self.shell_terminals = []
        self.response_control = None
        self.logical_index = None

    def response(self, route, req):
        ordinal = self.turns
        self.turns += 1
        tools = req.get("tools", [])
        codex = route == "responses" and self.cli != "dsh"
        if self.cli == "dsh":
            tools = [tool for tool in tools if tool.get("name") == "bash"]
            if ordinal:
                call_id = f"call_{ordinal - 1}"
                prior = [item for item in req.get("input", []) if isinstance(item, dict)
                         and item.get("type") == "function_call_output" and item.get("call_id") == call_id]
                if len(prior) != 1 or "output" not in prior[0]:
                    raise ValueError(f"missing native bash result for {call_id}")
                from dsh_receipts import native_return
                self.bash_results.append(native_return(call_id, prior[0]["output"]))
        self.response_control = None
        turn = ordinal - len(self.shell_controls) if self.plan else ordinal
        self.logical_index = turn
        seen = None
        # Requests rejected by a fixed plan still count on the wire. A retry
        # cannot skip their unissued logical step or index past the recording.
        if self.plan:
            if turn != len(self.sent):
                raise ValueError("request outside the fixed sequence")
            if self.persistent and 0 < turn <= len(self.tools):
                from shell_continuation import observe_interpreter
                seen = observe_interpreter(route, req, turn - 1, ordinal, self.pending_shell,
                                           self.tools[turn - 1], self.resumable)
            # A foreground-only round needs its matching tool result even when
            # the next response is just the transport closeout.
            if (route == "messages" and not self.persistent and 0 < turn <= len(self.tools)
                    and self.tools[turn - 1][1] == "Bash"
                    and turn - 1 not in self.plan.get("terminal_observations", ())):
                from shell_continuation import require_foreground_bash_result
                require_foreground_bash_result(req, f"call_{ordinal - 1}", turn - 1)
        if turn == 0 and self.ready_clients:
            self.rendezvous = self.ready_clients.arrive()
        session = self.plan.get("terminal_session") if self.plan else None
        if session is not None and (not codex or self.persistent
                                    or len(session["writes"]) + 1 != len(self.codes)):
            raise ValueError("interactive replay requires one Codex PTY turn per command")
        registered = self.plan and turn-1 in self.plan.get("terminal_observations", ())
        if (registered and session is None and not self.persistent and 0 < turn <= len(self.tools)
                and self.tools[turn - 1][1] in ("exec_command", "Bash")):
            from shell_continuation import observe
            seen = observe(route,req,tools,turn-1,ordinal,self.pending_shell,catalog)
        if seen:
            receipt, tool, self.pending_shell = seen
            if tool is not None:
                self.polls += 1
                self.shell_controls.append(receipt)
                self.response_control = receipt
                return events(route,ordinal,tool,"",logical_call("shell_control",tool[2]),control=True)
            self.shell_terminals.append(receipt)
            if receipt["exit_code"] != 0:
                raise ValueError(f"native adapter process exited {receipt['exit_code']}")
        if self.plan and turn == len(self.plan["rounds"]):
            script = self.plan.get("sha256")
            if (self.plan.get("final_tool_reply") is True and 0 < turn == len(self.codes) and script
                    and script == os.environ.get("AGENT_OS_D77_SCRIPT_SHA256")):
                # A yielded final command still has to finish before the single transport closeout.
                self.response_control = {"kind": "replay_end", "after_round": turn - 1}
                self.logical_index = None
                return events(route, ordinal, None, "complete", control=True)
            raise ValueError("request outside the fixed sequence")
        running = None
        previous_output = None
        if codex and not self.persistent and turn:
            # Unified exec can return a live session after its first wait. Wait on
            # that same session before issuing the next logical workload step.
            for item in reversed(req.get("input", [])):
                if (isinstance(item, dict) and item.get("type") == "function_call_output"
                        and item.get("call_id") == f"call_{ordinal - 1}"):
                    output = item.get("output", "")
                    previous_output = output
                    running = re.search(r"(?m)^Process running with session ID (\d+)\s*$", output) if isinstance(output, str) else None
                    if session is not None:
                        if isinstance(output, str) and turn <= len(self.replies):
                            self.replies[turn - 1]["terminal_return"] = terminal_return(
                                output, session["yield_time_ms"], time.monotonic_ns() - self.sent[turn - 1])
                        if running:
                            observed = int(running.group(1))
                            if self.session_id is not None and observed != self.session_id:
                                raise ValueError("interactive CLI returned a different session ID")
                            self.session_id = observed
                        break
                    if running:
                        if self.plan:
                            raise ValueError("v2 step still running at the next fixed turn")
                        for ns, name, _ in catalog(tools):
                            if name == "write_stdin":
                                self.polls += 1
                                params = dict(session_id=int(running.group(1)), chars="", yield_time_ms=5000)
                                return events(route, turn, (ns, name, params), "", logical_call("poll", [int(running.group(1))]))
                        raise ValueError("CLI returned a live process without its polling tool")
                    break
        if session is not None and turn:
            if (running is not None) != (turn < len(self.codes)):
                raise ValueError(f"unexpected interactive CLI process state at turn {turn}")
            if not running and (not isinstance(previous_output, str) or not re.search(
                    r"(?m)^Process exited with code 0\s*$", previous_output)):
                raise ValueError("interactive CLI has no successful exit receipt for the final move")
        if self.template:
            name, body = self.template
            if turn == 0:
                tool = None
                if route == "messages" and not self.persistent:
                    tool = next(((ns, n, {"file_path": "/work/" + name, "content": body})
                                 for ns, n, _ in catalog(tools) if n == "Write"), None)
                if tool is None:
                    # Some restricted Claude installations expose Bash immediately
                    # and defer Write. Use the native tool in this request's schema.
                    tool = invocation(tools, f"from pathlib import Path\nPath({name!r}).write_bytes({body.encode()!r})",
                                      self.persistent)
                self.tools.append([tool[0], tool[1]])
                return events(route, turn, tool, "", logical_call("write_file", [name, body]))
            if not self.sent and self.work is not None:
                output = self.work / name
                if not output.is_file() or output.read_bytes() != body.encode():
                    results = [block.get("content") for message in req.get("messages", [])
                               for block in message.get("content", []) if isinstance(block, dict)
                               and block.get("type") == "tool_result"] if route == "messages" else [
                                   item.get("output") for item in req.get("input", []) if isinstance(item, dict)
                                   and item.get("type") == "function_call_output"]
                    raise ValueError(f"missing {name} after template tool, {req.get('model')}, "
                                     f"{len(req.get('messages', []))} messages: " + str(results)[-450:])
        i = len(self.sent)
        if i and self.work is not None:
            # Every turn must have actually run in the tool workspace.
            ready = (self.work / "steps.jsonl")
            if not ready.exists() or len(ready.read_text().splitlines()) != min(i, len(self.codes)):
                results = [v for v in req.get("input", []) if isinstance(v,dict) and v.get("type")=="function_call_output"]
                if route == "messages":
                    results = [m for m in req.get("messages", []) if m["role"]=="user"][-1:]
                raise ValueError("step did not execute: " + json.dumps(results,ensure_ascii=False)[-800:])
        tool = None
        if i < len(self.codes):
            wait = self.plan.get("foreground_wait_ms") if self.plan else None
            if self.plan and self.plan.get("reference_shell_budget") and i not in self.plan.get("terminal_observations", ()):
                # Native compute and file operations have no shell foreground window in the signed guest plan.
                wait = None
            if session is not None:
                interaction_wait = session["yield_time_ms"]
                if type(interaction_wait) is not int or type(wait) is not int or not 0 < interaction_wait <= wait:
                    raise ValueError("interactive yield must fit the registered foreground wait")
                tool = session_turn(tools, session, i, self.session_id, interaction_wait)
            else:
                sync_shell = bool(self.plan and self.plan.get("codex_sync_shell")
                                  and codex and not self.persistent)
                if sync_shell:
                    wait = self.plan.get("codex_sync_wait_ms", wait)
                adapter_wait = self.plan.get("adapter_wait_ms", {}).get(str(i), 0) if self.plan else 0
                observe_shell = bool(self.plan and i in self.plan.get("terminal_observations", ()))
                replay = None
                wait_for_exit = observe_shell
                if self.persistent and self.plan and (self.plan.get("adapter_wait_ms") or observe_shell):
                    sessions = [op for op in self.plan.get("recorded_sessions", {}).values() if op["ordinal"] == i]
                    if sessions:
                        wait_for_exit = any(op.get("expected") not in (None, "running") for op in sessions)
                    replay = dict(lane=self.lane, round=i, sessions=[op["session"] for op in sessions])
                tool = invocation(tools, self.codes[i], self.persistent, fixed_file=bool(self.plan),
                                  foreground_wait_ms=wait, adapter_wait_ms=adapter_wait, sync_shell=sync_shell,
                                  replay=replay, observe_shell=observe_shell, wait_for_exit=wait_for_exit,
                                  reference_shell_budget=bool(self.plan and self.plan.get("reference_shell_budget")),
                                  job_lifetime_ms=self.plan.get("job_lifetime_ms", {}).get(str(i)) if self.plan else None,
                                  terminal_job_lifetime_ms=self.plan.get("terminal_job_lifetime_ms", {}).get(str(i)) if self.plan else None)
            self.tools.append([tool[0],tool[1]])
            self.resumable = self.persistent and "job_lifetime_ms" in tool[2]
        elif i > len(self.codes):
            raise ValueError("unexpected extra turn")
        self.sent.append(time.monotonic_ns())
        if self.plan:
            reply = self.plan["rounds"][turn]
            logical = ("complete" if reply == "complete" or reply == [{"tool": "complete"}]
                       else json.dumps(reply, sort_keys=True, ensure_ascii=False, separators=(",", ":")))
        else:
            logical = logical_call("python", [self.codes[i]]) if tool else None
        return events(route, ordinal, tool, "complete", logical)

    @contextmanager
    def serving(self, bind=("127.0.0.1", 0)):
        replay = self
        class Handler(BaseHTTPRequestHandler):
            disable_nagle_algorithm = True

            def log_message(self, *args):
                pass

            def do_POST(self):
                path = urlsplit(self.path).path
                req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                step = control = None
                if path.endswith("/count_tokens"):
                    body, ctype = b'{"input_tokens":8}', "application/json"
                else:
                    try:
                        resp, frames = replay.response(path.rsplit("/", 1)[-1], req)
                    except (KeyError, OSError, ValueError, threading.BrokenBarrierError) as exc:
                        replay.errors.append(str(exc))
                        self.send_error(400, "fixture rejected request")
                        return
                    if req.get("stream"):
                        body = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in frames).encode()
                        ctype = "text/event-stream"
                    else:
                        body, ctype = json.dumps(resp).encode(), "application/json"
                    if replay.plan:
                        from q1.model_wire import logical_round
                        control = replay.response_control
                        if control is None:
                            step = logical_round(replay.plan, replay.logical_index)
                self.send_response(200)
                if control is not None:
                    self.send_header("X-Q1-Shell-Control", json.dumps(control,separators=(",",":")))
                if step is not None:
                    self.send_header("X-Q1-File-Round", json.dumps(step, separators=(",", ":")))
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                if step is not None:
                    replay.replies.append(dict(step, wire_sha256=hashlib.sha256(body).hexdigest()))

        with ReplayHTTPServer(bind, Handler) as http:
            thread = threading.Thread(target=http.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
            thread.start()
            try:
                yield http.server_port
            finally:
                http.shutdown()
                thread.join()
