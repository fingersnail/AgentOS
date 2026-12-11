"""Observe provider usage and output timing without changing the reply bytes."""
import hashlib
import json
import re


def session_number(lane, body):
    if lane is not None and lane.isdecimal():
        return int(lane)
    for message in reversed(body.get("messages", [])):
        if message.get("role") == "user" and isinstance(message.get("content"), str):
            match = re.search(r"任务 (\d+)（", message["content"])
            if match:
                return int(match[1])
    return 0


def frames(stream, streaming):
    if not streaming:
        yield stream.read().decode("utf-8")
        return
    buf = bytearray()
    for line in stream:
        buf.extend(line)
        if line.rstrip(b"\r\n") == b"":
            yield buf.decode("utf-8")
            buf.clear()
    if buf:
        yield buf.decode("utf-8")


def payload(frame, streaming):
    if streaming:
        data = "\n".join(line[5:].removeprefix(" ") for line in frame.splitlines() if line.startswith("data:"))
        if not data or data == "[DONE]":
            return {}
    else:
        data = frame
    return json.loads(data)


def chat_stop_text(events):
    """Read the text of a normally terminated primary choice."""
    parts = []
    reasons = []
    done = False
    for event in events:
        wire = event["wire"]
        if any(line.startswith("data:") and line[5:].strip() == "[DONE]" for line in wire.splitlines()):
            done = True
            continue
        for choice in payload(wire, True).get("choices", []):
            if choice.get("index", 0) != 0:
                continue
            if done:
                return None
            delta = choice.get("delta") or {}
            if delta.get("tool_calls"):
                return None
            parts.append(delta.get("content") or "")
            if reason := choice.get("finish_reason"):
                reasons.append(reason)
    return "".join(parts) if done and reasons == ["stop"] else None


def evidence(events, streaming):
    ins = outs = logical_bytes = None
    times, units, indices, byte_counts = [], [], [], []
    for index, event in enumerate(events):
        obj = payload(event["wire"], streaming)
        source = obj.get("response", obj.get("message", obj))
        usage = source.get("usage") or obj.get("usage") or {}
        if usage.get("token_count_rule") == "logical-utf8-ceil4-v1":
            logical_bytes = usage["logical_output_bytes"]
        if "prompt_tokens" in usage:
            ins = usage["prompt_tokens"]
        if "input_tokens" in usage:
            counts = [usage["input_tokens"],usage.get("cache_creation_input_tokens",0),usage.get("cache_read_input_tokens",0)]
            ins = sum(counts) if all(type(n) is int for n in counts) else None
        outs = usage.get("completion_tokens", usage.get("output_tokens", outs))
        choice = next(iter(obj.get("choices", [])), {})
        delta = choice.get("delta", {}) or {}
        kind = obj.get("type", "")
        output = (delta.get("content") or delta.get("reasoning_content") or delta.get("tool_calls")
                  or (kind == "content_block_delta" and obj.get("delta"))
                  or (kind.startswith("response.") and kind.endswith(".delta") and obj.get("delta")))
        if output:
            if isinstance(output, dict):
                text = "".join(v for k, v in output.items() if k != "type" and isinstance(v, str))
            elif isinstance(output, list):
                text = "".join(str(v) for call in output for v in call.get("function", {}).values())
            else:
                text = str(output)
            if not text:
                continue
            indices.append(index)
            byte_counts.append(len(text.encode("utf-8")))
            times.append(event["offset_ns"])
            explicit = (choice.get("logprobs") or {}).get("content")
            units.append(len(explicit) if explicit else None)
    exact = bool(times) and all(n == 1 for n in units) and len(units) == outs
    if logical_bytes is not None and (type(logical_bytes) is not int or logical_bytes < 0
                                      or outs != max(1, (logical_bytes + 3) // 4)):
        raise ValueError("fixed reply token count differs from logical UTF-8 length")
    return dict(**({"logical_output_bytes": logical_bytes} if logical_bytes is not None else {}),
                input_tokens=ins, output_tokens=outs, first_output_ns=times[0] if times else None,
                delta_frames=indices, delta_bytes=byte_counts,
                delta_times_ns=times, delta_intervals_ns=[b-a for a,b in zip(times,times[1:])],
                token_intervals_ns=[b-a for a,b in zip(times,times[1:])] if exact else None,
                timing_granularity="token" if exact else ("delta" if times else "response"),
                sha256=hashlib.sha256("".join(e["wire"] for e in events).encode()).hexdigest())


def schedule(call, uniform):
    events = call["events"]
    if not uniform:
        return [e["offset_ns"] for e in events]
    n = call["output_tokens"]
    if not isinstance(n, int) or n < 0 or call.get("input_tokens") is None or call.get("usage_source")=="placeholder":
        raise ValueError("uniform replay needs input and output token usage")
    if "logical_output_bytes" in call:
        return logical_targets(call, call["logical_output_bytes"])
    end = 40_000_000 + max(0, n-1)*5_000_000
    sizes = call["delta_bytes"]
    if not sizes:
        return [end] * len(events)
    cumulative = 0
    total = sum(sizes)
    offsets = {}
    for ordinal, (index, size) in enumerate(zip(call["delta_frames"], sizes, strict=True), 1):
        cumulative += size
        tokens = ordinal if call["timing_granularity"] == "token" else n * cumulative // total
        offsets[index] = 40_000_000 + max(0, tokens - 1)*5_000_000
    elapsed, result = 0, []
    for index in range(len(events)):
        elapsed = offsets.get(index, elapsed)
        result.append(elapsed)
    return result

def logical_round(plan, index):
    size = plan["logical_bytes"][index]
    return dict(task=plan["task"], logical_round=index, logical_bytes=size, logical_tokens=max(1,(size+3)//4),
                script_sha256=plan["sha256"], logical_sha256=plan["round_sha256"][index])


def logical_targets(call, byte_count):
    """Q361 uses the common logical UTF-8 reply for the uniform delay on every protocol."""
    if type(byte_count) is not int or byte_count < 0:
        raise ValueError("missing logical response bytes")
    tokens = max(1, (byte_count + 3) // 4)
    # The first output arrives at 40 ms. Even a one-frame tool reply finishes
    # only after its logical token interval, when the stream sends its terminator.
    end = 40_000_000 + tokens * 5_000_000
    indices = call["delta_frames"]
    times = {}
    sizes = call["delta_bytes"]
    progress = 0
    total = max(1,sum(sizes))
    for index, size in zip(indices, sizes, strict=True):
        times[index] = 40_000_000 + tokens * 5_000_000 * progress // total
        progress += size
    elapsed = 0
    result = []
    for i in range(len(call["events"])):
        elapsed = times.get(i,elapsed)
        result.append(end if not indices or i > indices[-1] else elapsed)
    result[-1] = end
    return result
