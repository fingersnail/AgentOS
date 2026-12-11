"""Native segmented model traffic for the original asyncio scheduler and bwrap tools."""
from collections import defaultdict
from functools import lru_cache, partial
import hashlib
import json
import resource

try:
    from worker import ModelPool
except ModuleNotFoundError:
    from campaigns.t0382.worker import ModelPool


TOOL = {"type": "function", "function": {"name": "q1_effect", "description": "Apply this recorded turn's effects",
        "parameters": {"additionalProperties": False, "properties": {"instance": {"type": "string"},
        "ordinal": {"minimum": 0, "type": "integer"}, "turn": {"type": "string"}},
        "required": ["instance", "turn", "ordinal"], "type": "object"}}}


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


def varint(length):
    data = bytearray()
    while length >= 128:
        data.append(0x80 | (length & 0x7f))
        length >>= 7
    data.append(length)
    return bytes(data)


@lru_cache(maxsize=8192)
def prefix(instance, family, tokens):
    text = f"{instance} {family}" + " x" * tokens
    raw = text.encode()
    # Sealed segment, System, a single StoredPart::Text. This is the persistent
    # postcard representation used by components/context to hash the prefix.
    block = hashlib.sha256(b"S\x00\x01\x00" + varint(len(raw)) + raw).digest()
    key = hashlib.sha256(b"q1-trace" + block).hexdigest()
    return compact(dict(role="system", content=text)), key


OPTIONS = b',"tools":[' + compact(TOOL) + b'],"stream":true,"stream_options":{"include_usage":true}'


def body_for(key, family, tokens):
    pieces = []
    cache_key = None
    for length, count in ((1024, tokens // 1024), (tokens % 1024, 1)):
        if length and count:
            message, digest = prefix(key[0], family, length)
            if cache_key is None:
                cache_key = digest
            pieces.extend([message] * count)
    pieces.append(compact(dict(role="user", content="Q1_TURN " + " ".join(key))))
    body = b'{"model":"q1-trace","messages":[' + b",".join(pieces) + b"]" + OPTIONS
    if cache_key is not None:
        body += b',"prompt_cache_key":' + compact(cache_key)
    return body + b"}"


def recipes(plan):
    from q1.trace_model import model_slots
    result = {}
    for copy in plan["copies"]:
        instance = copy["instance"]
        turns = result.setdefault(instance, {})
        for turn in plan["groups"][copy["template"]]["turns"]:
            slots = model_slots(turn, True)
            turns[turn["turn_id"]] = [(turn.get("prefix_model") or {}).get("family", turn["agent_id"]),
                                      [None if slot is None else slot.get("cached_input_tokens") or 0 for slot in slots]]
    return result


def validate_recipes(plan):
    expected = {(scope, turn) for _, scope, turn, *_ in plan["arrivals"]}
    actual = {(scope, turn) for scope, turns in plan["native_recipes"].items() for turn in turns}
    if expected != actual or len(expected) != len(plan["arrivals"]):
        raise ValueError("transport recipes must cover each registered arrival exactly once")


class NativePool(ModelPool):
    path = "/v1/chat/completions"

    def __init__(self, port, host, *, plan, counts):
        super().__init__(port, host)
        self.plan = plan
        self.counts = counts
        self.next_slot = defaultdict(int)

    def request_head(self, length):
        # The host reference reaches the same virtual authority through its
        # local relay. The HTTP peer and both guests see identical field bytes.
        return (f"POST {self.path} HTTP/1.1\r\nHost: 10.0.2.2:{self.port}\r\n"
                f"Content-Type: application/json\r\nAccept: text/event-stream\r\n"
                f"Content-Length: {length}\r\n\r\n").encode()

    @staticmethod
    def decode(data):
        done = False
        for line in data.splitlines():
            if not line.startswith(b"data:"):
                continue
            payload = line[5:].strip()
            if payload == b"[DONE]":
                done = True
            elif payload:
                event = json.loads(payload)
                if "error" in event:
                    raise ValueError("TraceModel returned an error frame")
        if not done:
            raise ValueError("incomplete native TraceModel stream")

    async def request(self, history):
        prompt = next(m["content"] for m in reversed(history)
                      if m["role"] == "user" and isinstance(m["content"], str))
        _, instance, turn = prompt.split()
        key = (instance, turn)
        family, slots = self.plan[instance][turn]
        ordinal = self.next_slot[key]
        if ordinal < len(slots) and slots[ordinal] is not None:
            await self.send(body_for(key, family, slots[ordinal]))
        self.next_slot[key] += 1
        if ordinal < self.counts[key]:
            value = dict(instance=instance, turn=turn, ordinal=ordinal)
            return {"content": [dict(type="tool_use", name="q1_effect", id=f"effect-{ordinal}", input=value)]}
        return {"content": [dict(type="text", text="OK")]}


def worker_file_limits(plan):
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    before = [soft, hard]
    # The 10,000-identity burst opens a pipe per live bubblewrap tool process.
    # Keep the same foreground worker and tool fanout on the host and in Linux.
    if len(plan["owners"]) >= 10_000:
        hard = hard if hard == resource.RLIM_INFINITY else max(hard, 65_536)
        resource.setrlimit(resource.RLIMIT_NOFILE, (65_536, hard))
    return dict(before=before, effective=list(resource.getrlimit(resource.RLIMIT_NOFILE)))


def pool_factory(config):
    keys = [(row[1], row[2]) for row in config["arrivals"]]
    counts = {k: sum(bool(b) or i + 1 < len(buckets) for i, b in enumerate(buckets))
              for k, buckets in zip(keys, config["effects"], strict=True)}
    return partial(NativePool, plan=config["native_recipes"], counts=counts)
