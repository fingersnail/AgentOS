"""Replay structural model and tool phases. No production prompt or command is an input."""
from collections import defaultdict
from contextlib import contextmanager
from dataclasses import dataclass
from io import BytesIO
import json
import math
import re
from threading import Lock
import time

from .fixture_provider import FixtureProvider, stream
from .proxy import request_digest


MARKER = re.compile(r"\bQ1_TURN ([A-Za-z0-9-]+) (T[A-Za-z0-9-]+)\b")
RUNNING_SESSION = re.compile(r"^Process running with session ID (\d+)\s*$", re.MULTILINE)
PLACEHOLDER_TOKENS = 0  # Both protocols use the same numeric pair.
# Cap replay input at 80% of each stock client's reported context window.
CLI_INPUT_CAP = {"messages": 1_000_000 * 4 // 5, "responses": 258_400 * 4 // 5}


def model_slots(turn, native):
    """A native control exchange lets tools preceding the first model run first."""
    phases = [p for p in turn["phases"] if p["kind"] in ("tool", "model")]
    models = [p for p in phases if p["kind"] == "model"]
    if native and models and phases[0]["kind"] == "tool":
        return [None, *models]
    return models


def index_trace(trace, *, native=False):
    turns, incoming, sent = {}, {}, defaultdict(list)
    for copy in trace["copies"]:
        scope = copy["instance"]
        group = trace["groups"][copy["template"]]
        for turn in group["turns"]:
            turns[scope,turn["turn_id"]] = turn
            if turn.get("trigger_message_id"):
                incoming[scope,turn["trigger_message_id"]] = turn["turn_id"]
        for message in group["messages"]:
            if message.get("sender_turn_id"):
                sent[scope,message["sender_turn_id"]].append(message)
    effects = {}
    for key, turn in turns.items():
        calls = [p for p in turn["phases"] if p["kind"]=="model"]
        slots = model_slots(turn, native)
        prelude = len(slots) - len(calls)
        buckets = [[] for _ in slots] or [[]]
        seen = 0
        for phase in turn["phases"]:
            if phase["kind"]=="model":
                seen += 1
            if phase["kind"]=="tool":
                effect = dict(kind="work", category=phase["tool_category"], status=phase.get("tool_status"),
                              duration_ms=phase["duration_ms"], at_ms=phase.get("at_ms"))
                if native:
                    effect["segment_id"] = phase["segment_id"]
                buckets[max(0,seen-1+prelude)].append(effect)
        for m in sent[key]:
            preceding = sum(p.get("at_ms") is not None and p["at_ms"]<=m["at_ms"] for p in calls)
            buckets[max(0,preceding-1+prelude)].append(dict(kind="message",message_id=m["message_id"],
                receiver=m["receiver_agent_id"],turn=incoming.get((key[0],m["message_id"])),at_ms=m["at_ms"]))
        effects[key] = buckets if native else [sorted(b,key=lambda e:e["at_ms"] if e.get("at_ms") is not None else -1) for b in buckets]
    return turns,effects


def marker(body):
    messages = body.get("messages",body.get("input",[]))
    if isinstance(messages,str):
        messages = [dict(role="user",content=messages)]
    for msg in reversed(messages):
        if not isinstance(msg,dict) or msg.get("role")!="user":
            continue
        # A native continuation can put the turn marker just after a newline.
        # JSON escaping would put the letter 'n' before it and hide its word boundary.
        for text in reversed(message_texts(msg)):
            matches = MARKER.findall(text)
            if matches:
                return matches[-1]
        matches = MARKER.findall(json.dumps(msg.get("content",""),ensure_ascii=False))
        if matches:
            return matches[-1]
    raise ValueError("trace request lacks a known turn marker")


class MeasuredText(FixtureProvider):
    model = "q1-trace"

    def __init__(self, phase, text="OK"):
        super().__init__(text)
        self.phase = phase

    def token_counts(self, body):
        return self.phase["input_tokens"],self.phase["output_tokens"]


def advertised(tools, namespace=None):
    for tool in tools:
        if tool.get("type")=="namespace":
            yield from advertised(tool.get("tools",[]),tool["name"])
        else:
            definition = tool.get("function",tool)
            if definition.get("name"):
                yield namespace,definition["name"],definition.get("parameters",definition.get("input_schema",{}))


def message_texts(message):
    content = message.get("content") or []
    if isinstance(content, str):
        return [content]
    if not isinstance(content, list):
        return []
    return [item["text"] for item in content if isinstance(item, dict) and isinstance(item.get("text"), str)]


def running_session(body, *, turn_prompt=None, compact=False):
    """Read the stock Codex tool's last receipt since this turn's user message."""
    items = body.get("input")
    if not isinstance(items, list):
        return None
    for item in reversed(items):
        if not isinstance(item, dict):
            continue
        if item.get("role") == "user":
            if compact:
                # The last user message asks for the summary. Its history
                # contains the tool receipt that the summary must preserve.
                compact = False
                continue
            if turn_prompt is None:
                return None
            text = "\n".join(message_texts(item))
            summary = text.rpartition(turn_prompt + "\n")[2]
            found = RUNNING_SESSION.match(summary)
            return int(found[1]) if found else None
        if item.get("type") == "function_call_output":
            value = item.get("output")
            if not isinstance(value, str):
                return None
            found = RUNNING_SESSION.search(value)
            return int(found[1]) if found else None
    return None


def tool_reply(route, name, args, phase, streaming, namespace=None):
    encoded = json.dumps(args,separators=(",",":"))
    inp,out = phase["input_tokens"],phase["output_tokens"]
    usage = dict(input_tokens=inp,output_tokens=out)
    call_id = "call_"+phase["segment_id"]
    if route == "messages":
        block = dict(type="tool_use",id=call_id,name=name,input=args)
        msg = dict(id="msg_"+call_id,type="message",role="assistant",model="q1-trace",content=[block],
                   stop_reason="tool_use",stop_sequence=None,usage=usage)
        chunks = [dict(type="message_start",message=msg|{"content":[],"stop_reason":None}),
                  dict(type="content_block_start",index=0,content_block=block|{"input":{}}),
                  dict(type="content_block_delta",index=0,delta=dict(type="input_json_delta",partial_json=encoded)),
                  dict(type="content_block_stop",index=0),dict(type="message_delta",delta={"stop_reason":"tool_use"},
                  usage={"output_tokens":out}),dict(type="message_stop")]
    elif route == "responses":
        item = dict(type="function_call",id="fc_"+call_id,call_id=call_id,name=name,arguments=encoded,status="completed")
        if namespace:
            item["namespace"] = namespace
        msg = dict(id="resp_"+call_id,object="response",model="q1-trace",created_at=1,status="completed",
                   output=[item],usage=usage|{"total_tokens":None if None in (inp,out) else inp+out})
        chunks = [dict(type="response.created",response=msg|{"output":[],"status":"in_progress"}),
                  dict(type="response.output_item.added",output_index=0,item=item|{"arguments":"","status":"in_progress"}),
                  dict(type="response.function_call_arguments.delta",item_id=item["id"],output_index=0,delta=encoded),
                  dict(type="response.function_call_arguments.done",item_id=item["id"],output_index=0,arguments=encoded),
                  dict(type="response.output_item.done",output_index=0,item=item),dict(type="response.completed",response=msg)]
    else:
        fn = dict(id=call_id,type="function",function=dict(name=name,arguments=encoded))
        base = dict(id="chat_"+call_id,model="q1-trace",created=1)
        chat_usage = dict(prompt_tokens=inp,completion_tokens=out,total_tokens=inp+out)
        msg = base | dict(object="chat.completion",choices=[dict(index=0,finish_reason="tool_calls",
                          message=dict(role="assistant",content=None,tool_calls=[fn]))],usage=chat_usage)
        chunks = [base|dict(object="chat.completion.chunk",choices=[dict(index=0,delta={"tool_calls":[fn|{"index":0}]},
                        finish_reason=None)]),base|dict(object="chat.completion.chunk",choices=[dict(index=0,delta={},
                        finish_reason="tool_calls")]),base|dict(object="chat.completion.chunk",choices=[],usage=chat_usage)]
    wire = stream(chunks,route!="chat/completions") if streaming else json.dumps(msg)
    if streaming and route=="chat/completions":
        wire += "data: [DONE]\n\n"
    response = BytesIO(wire.encode())
    response.status = 200
    response.getheader = lambda *args: "text/event-stream" if streaming else "application/json"
    return response


def compaction_request(route, body):
    if route == "messages":
        # Claude retains its tool catalogue and appends its summary instruction
        # to the latest user message, alongside the preceding tool result.
        messages = body.get("messages")
        if not isinstance(messages, list) or not messages:
            return False
        last = messages[-1]
        return isinstance(last, dict) and last.get("role") == "user" and any(
            text.startswith("CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.")
            and "<summary> block" in text for text in message_texts(last))
    if route == "responses" and isinstance(body.get("input"), list):
        last_user = next((m for m in reversed(body["input"]) if isinstance(m, dict) and m.get("role") == "user"), {})
        if any(t.startswith("You are now acting as a compaction engine for this AI coding assistant.")
               for t in message_texts(last_user)):
            return True
    if route != "responses" or body.get("tools") or not isinstance(body.get("input"), list):
        return False
    for message in reversed(body["input"]):
        if isinstance(message, dict) and message.get("role") == "user":
            return any(text.startswith("You are performing a CONTEXT CHECKPOINT COMPACTION.")
                       for text in message_texts(message))
    return False


def title_request(route, body):
    if route != "responses" or body.get("tools") or not isinstance(body.get("input"), list):
        return False
    for message in reversed(body["input"]):
        if isinstance(message, dict) and message.get("role") == "user":
            return any(text.startswith("Generate the session title from this JSON array of human messages:\n")
                       for text in message_texts(message))
    return False


@dataclass
class TraceDelivery:
    ordinal: int
    poll: int
    sent: bool = False


def native_tool_timeout_ms(buckets):
    # A later ticket can wait for work carried over from an earlier model segment.
    work_ms = sum(effect.get("duration_ms") or 0 for bucket in buckets
                  for effect in bucket if effect["kind"] == "work")
    return max(120000, work_ms + 30000)


class TraceModel:
    key,model,temperature = "", "q1-trace", 0.0

    def __init__(self, trace, interpreter=False, *, cli_sessions=False):
        self.turns,self.effects = index_trace(trace, native=cli_sessions)
        self.interpreter = interpreter
        self.nodes = {}
        self.run = None
        self.frames = {}
        self.next = defaultdict(int)
        self.polls = defaultdict(int)
        self.observed = []
        self.cli_sessions = cli_sessions
        self.session_locks = {(instance, turn["agent_id"]): Lock()
                              for (instance, _), turn in self.turns.items()}
        self.requests = {}

    def schedule(self,key):
        phases = model_slots(self.turns[key], self.cli_sessions)
        frames = []
        for bucket,effects in enumerate(self.effects[key]):
            more = bucket+1<len(phases)
            actions = []
            if not self.interpreter and (effects or more):
                actions.append(("ticket",bucket))
            if self.interpreter:
                for effect in effects:
                    if effect["kind"]=="work":
                        ms = effect["duration_ms"] or 0
                        if not math.isfinite(ms) or ms<0:
                            raise ValueError("invalid tool duration in trace")
                        # The published MCP tool accepts up to 300 seconds per foreground call.
                        while ms>295_000:
                            actions.append(("work",(295_000,False)))
                            ms -= 295_000
                        actions.append(("work",(ms,effect.get("status")=="failed")))
                    elif effect.get("turn"):
                        actions.extend([("schema",None),("message",effect)])
                if more and not actions:
                    actions.append(("continue",None))
            for index,action in enumerate(actions or [None]):
                frames.append((phases[bucket] if index==0 and bucket<len(phases) else None,action))
        return frames

    def invocation(self,tools,key,action):
        kind,value = action
        choices = list(advertised(tools))
        if kind == "poll":
            for ns, name, _ in choices:
                if name == "write_stdin":
                    return ns, name, dict(session_id=value, chars="", yield_time_ms=30000)
            raise ValueError("running native command has no advertised write_stdin tool")
        if kind in ("work","continue"):
            for ns,name,_ in choices:
                if "session" in f"{ns or ''}.{name}".lower() and name.lower().endswith("python"):
                    ms,failed = value if kind=="work" else (0,False)
                    code = f"import time\ntime.sleep({ms/1000!r})\n"
                    code += 'raise RuntimeError("recorded tool failure")' if failed else 'print("OK")'
                    return ns,name,dict(code=code,timeout=min(300,max(30,ms/1000+5)))
            raise ValueError("VM mock account does not advertise the session Python interpreter")
        if kind in ("message","schema"):
            for ns,name,_ in choices:
                if name.rsplit("__",1)[-1]=="hatg_instruction":
                    if kind=="schema":
                        return ns,name,dict(instruction="GetInstructionSchema",arguments={"instruction":"DeliverMessage"})
                    recipient = self.nodes[key[0]+"/"+value["receiver"]]
                    marker = f"Q1_TURN {key[0]} {value['turn']} Q1_CAUSE {value['message_id']}"
                    args = dict(resident_id=recipient,message={"content_parts":[{"type":"text","text":marker}]})
                    return ns,name,dict(instruction="DeliverMessage",arguments=args,
                                        idempotency_key=f"m7:{self.run}:{key[0]}:{value['message_id']}")
            raise ValueError("VM mock account needs its Resident-scoped HATG instruction tool for recorded deliveries")
        ticket = dict(instance=key[0],turn=key[1],ordinal=value)
        cmd = f"python3 /opt/q1/q1_effect.py {key[0]} {key[1]} {value}"
        for ns,name,schema in choices:
            if name=="q1_effect" or name.endswith("__q1_effect"):
                return ns,name,ticket
            if name == "bash" and "description" in schema.get("properties", {}):
                return ns, name, dict(command=cmd, description="Apply recorded trace tools",
                                      timeoutMs=native_tool_timeout_ms(self.effects[key]))
            if name in ("Bash","exec_command","shell_command","shell"):
                if name=="exec_command" or "cmd" in schema.get("properties",{}):
                    return ns,name,dict(cmd=cmd)
                if schema.get("properties",{}).get("command",{}).get("type")=="array":
                    return ns,name,dict(command=["python3","/opt/q1/q1_effect.py",*key,str(value)])
                return ns,name,dict(command=cmd)
        raise ValueError("trace fixture effect tool is unavailable")

    @contextmanager
    def response(self, route, body, query):
        key = marker(body)
        owner = key[0], self.turns[key]["agent_id"]
        # A CLI carries its native conversation in the body. The guest can send
        # identical bodies for distinct scheduled segments of a turn.
        digest = request_digest(body) if self.cli_sessions else None
        with self.session_locks[owner]:
            if key not in self.frames:
                self.frames[key] = self.schedule(key)
            reservation = TraceDelivery(self.next[key], self.polls[key] + 1)
            if self.cli_sessions:
                reservation = self.requests.setdefault((owner, route, digest), reservation)
            ordinal = reservation.ordinal
            compact = self.cli_sessions and compaction_request(route, body)
            # dsh can request a session title before its first model turn.
            control = "compact" if compact else None
            if self.cli_sessions and not control and title_request(route, body):
                control = "title"
            turn_prompt = "Q1_TURN " + " ".join(key) if self.cli_sessions else None
            session = running_session(body, turn_prompt=turn_prompt, compact=compact) if route == "responses" else None
            if control:
                phase, action = None, None
                control_id = control + "-" + digest
            elif session is not None:
                phase, action = None, ("poll", session)
                control_id = f"poll-{ordinal}-{reservation.poll}"
            else:
                frames = self.frames[key]
                phase, action = frames[ordinal] if ordinal < len(frames) else (None, None)
                control_id = f"control-{ordinal}"
            extra = phase is None
            if extra:
                phase = dict(segment_id=control_id, input_tokens=None, output_tokens=None, duration_ms=None)
            start = time.monotonic_ns()
            delay = phase["duration_ms"]
            if delay and not reservation.sent:
                time.sleep(delay / 1000)
            published = {k: phase[k] for k in ("input_tokens", "output_tokens")}
            placeholder = None in published.values()
            usage = dict.fromkeys(published, PLACEHOLDER_TOKENS) if placeholder else published
            provenance = dict(usage_source="placeholder" if placeholder else "recorded",
                              publication_usage=published, wire_usage=usage)
            cap = CLI_INPUT_CAP.get(route) if self.cli_sessions and not placeholder else None
            if cap is not None and usage["input_tokens"] > cap:
                usage = dict(usage, input_tokens=cap)
                provenance.update(usage_source="cli_input_capped", wire_usage=usage,
                                  cli_input_token_cap=cap, cli_usage_route=route)
            wire_phase = phase | usage
            if action:
                ns, name, params = self.invocation(body.get("tools", []), key, action)
                result = tool_reply(route, name, params, wire_phase, body.get("stream", False), ns)
            else:
                reply = turn_prompt if compact else "OK"
                if compact and route == "messages":
                    # Claude discards prior messages. Preserve the current frame
                    # so consecutive continuations have distinct request bodies.
                    reply = f"<summary>{turn_prompt}\nNext replay frame: {ordinal + 1}</summary>"
                if compact and session is not None:
                    reply += f"\nProcess running with session ID {session}"
                with MeasuredText(wire_phase, reply).response(route, body, query) as response:
                    result = response
            identity = dict(instance=key[0], turn_id=key[1], segment_id=phase["segment_id"],
                            extra=extra, **provenance)
            if self.cli_sessions:
                identity.update(trace_request_sha256=digest, trace_retry=reservation.sent)
            result.trace_identity = identity
            ready = time.monotonic_ns()
            yield result
            if getattr(result, "delivery_failed", False) or reservation.sent:
                return
            reservation.sent = True
            if not control:
                if session is not None:
                    self.polls[key] = max(self.polls[key], reservation.poll)
                else:
                    self.next[key] = max(self.next[key], ordinal + 1)
            self.observed.append(dict(**identity, ordinal=ordinal, start_ns=start,
                end_ns=ready, planned_ms=delay,
                input_tokens=phase["input_tokens"], output_tokens=phase["output_tokens"],
                action=control or (action[0] if action else None)))
