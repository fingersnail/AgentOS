"""The Agent OS chat dialect and the Responses streaming wire format."""
import json
import time
import uuid


class InvalidChat(ValueError):
    pass


class BadResponse(ValueError):
    pass


class UpstreamQuota(BadResponse):
    pass


def string(obj, key):
    value = obj.get(key)
    if not isinstance(value, str):
        raise InvalidChat()
    return value


def objects(obj, key):
    value = obj.get(key, [])
    if not isinstance(value, list) or not all(isinstance(x, dict) for x in value):
        raise InvalidChat()
    return value


def function(obj):
    if obj.get("type") != "function" or not isinstance(obj.get("function"), dict):
        raise InvalidChat()
    return obj["function"]


def request(chat, model):
    if not isinstance(chat, dict) or chat.get("model") != model:
        raise InvalidChat()
    messages = objects(chat, "messages")
    if not messages:
        raise InvalidChat()
    inputs, instructions = [], []
    for msg in messages:
        role = msg.get("role")
        if role == "system" and not inputs:
            instructions.append(string(msg, "content"))
        elif role in ("system", "user"):
            inputs.append(dict(role="developer" if role == "system" else role,
                               content=string(msg, "content")))
        elif role == "assistant":
            calls = objects(msg, "tool_calls")
            if msg.get("content") is not None or not calls:
                inputs.append(dict(role=role, content=string(msg, "content")))
            for call in calls:
                fn = function(call)
                inputs.append(dict(type="function_call", call_id=string(call, "id"),
                                   name=string(fn, "name"), arguments=string(fn, "arguments")))
        elif role == "tool":
            inputs.append(dict(type="function_call_output", call_id=string(msg, "tool_call_id"),
                               output=string(msg, "content")))
        else:
            raise InvalidChat()
    body = dict(model=model, input=inputs, instructions="\n\n".join(instructions),
                store=False, stream=True)
    tools = []
    for tool in objects(chat, "tools"):
        fn = function(tool)
        entry = dict(type="function", name=string(fn, "name"))
        for key in ("parameters", "description", "strict"):
            if key in fn:
                entry[key] = fn[key]
        tools.append(entry)
    if tools:
        body["tools"] = tools
    if "prompt_cache_key" in chat:
        body["prompt_cache_key"] = string(chat, "prompt_cache_key")
    if not isinstance(chat.get("stream", False), bool):
        raise InvalidChat()
    options = chat.get("stream_options") or {}
    if not isinstance(options, dict) or not isinstance(options.get("include_usage", False), bool):
        raise InvalidChat()
    return body, chat.get("stream", False), options.get("include_usage", False)


def events(reader):
    # Limit individual SSE records. Upstream read deadlines belong to the transport.
    limit = 8 * 1024 * 1024
    data = bytearray()
    while True:
        line = reader.readline(limit + 1)
        if len(line) > limit or len(data) + len(line) > limit:
            raise BadResponse()
        if not line or line in (b"\r\n", b"\n"):
            if data:
                if data.strip() == b"[DONE]":
                    return
                event = json.loads(data)
                if not isinstance(event, dict):
                    raise BadResponse()
                yield event
                data.clear()
            if not line:
                return
        elif line.startswith(b"data:"):
            data.extend(line[5:].removeprefix(b" ").rstrip(b"\r\n") + b"\n")


def usage(raw):
    def count(value):
        if type(value) is not int or value < 0:
            raise BadResponse()
        return value
    if not isinstance(raw, dict):
        raise BadResponse()
    prompt, completion = count(raw.get("input_tokens")), count(raw.get("output_tokens"))
    details = raw.get("input_tokens_details") or {}
    if not isinstance(details, dict):
        raise BadResponse()
    return dict(prompt_tokens=prompt, completion_tokens=completion, total_tokens=prompt + completion,
                prompt_tokens_details=dict(cached_tokens=count(details.get("cached_tokens", 0))))


class Completion:
    """Use the same delta sequence for the streaming and aggregate replies."""
    def __init__(self, model):
        self.base = dict(id="chatcmpl-" + uuid.uuid4().hex, model=model, created=int(time.time()))
        self.text = []
        self.calls = {}
        self.usage = None
        self.finish = None

    def _call(self, output_index, item):
        if output_index in self.calls:
            raise BadResponse()
        position = len(self.calls)
        fn = dict(name=item["name"], arguments=item.get("arguments", ""))
        call = dict(id=item["call_id"], type="function", function=fn)
        self.calls[output_index] = (position, call)
        return {"tool_calls": [dict(index=position, **call)]}

    def consume(self, event):
        kind = event.get("type")
        if kind == "response.output_text.delta" or kind == "response.refusal.delta":
            delta = event["delta"]
            if not isinstance(delta, str):
                raise BadResponse()
            self.text.append(delta)
            return {"content": delta}
        if kind == "response.output_item.added" and event["item"]["type"] == "function_call":
            return self._call(event["output_index"], event["item"])
        if kind == "response.function_call_arguments.delta":
            index, call = self.calls[event["output_index"]]
            fragment = event["delta"]
            call["function"]["arguments"] += fragment
            return {"tool_calls": [dict(index=index, function=dict(arguments=fragment))]}
        if kind in ("response.completed", "response.incomplete"):
            response = event["response"]
            self.usage = usage(response["usage"])
            if kind == "response.incomplete":
                detail = response.get("incomplete_details") or {}
                self.finish = "length" if detail.get("reason") == "max_output_tokens" else "content_filter"
            else:
                self.finish = "tool_calls" if self.calls else "stop"
        elif kind in ("error", "response.failed"):
            source = event.get("response") if kind == "response.failed" else event
            failure = source.get("error", source) if isinstance(source, dict) else None
            if isinstance(failure, dict) and failure.get("code") in (
                    "insufficient_quota", "rate_limit_exceeded", "usage_limit_reached"):
                raise UpstreamQuota()
            raise BadResponse()
        return None

    def chunk(self, delta, finish=None):
        return dict(**self.base, object="chat.completion.chunk",
                    choices=[dict(index=0, delta=delta, finish_reason=finish)])

    def usage_chunk(self):
        return dict(**self.base, object="chat.completion.chunk", choices=[], usage=self.usage)

    def result(self):
        message = dict(role="assistant", content="".join(self.text))
        if self.calls:
            message["tool_calls"] = [call for _, call in self.calls.values()]
            if not self.text:
                message["content"] = None
        return dict(**self.base, object="chat.completion", usage=self.usage,
                    choices=[dict(index=0, finish_reason=self.finish, message=message)])
