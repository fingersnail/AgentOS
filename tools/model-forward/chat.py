"""OpenAI-compatible chat completions upstream with an API key read from a file on every call."""
import contextlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import socket
import stat
import urllib.parse

from convert import BadResponse, InvalidChat, UpstreamQuota


class KeyFileError(ValueError):
    """The key file is unreadable or malformed. The message never contains its bytes."""


def loopback(host):
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


class ChatCompletions:
    """The listener fixes this upstream for its entire lifetime.

    The key stays in the file named at startup. Each call reads it again, puts it
    in the upstream Authorization header and drops it; it is never stored,
    logged or returned to the guest.
    """
    chat = True

    def __init__(self, base_url, key_file, reasoning_effort=None):
        url = urllib.parse.urlsplit(base_url)
        if (url.scheme not in ("http", "https") or not url.hostname or url.query or url.fragment
                or url.username or url.password):
            raise ValueError("invalid upstream base URL")
        # A cleartext key may only cross the loopback interface.
        if url.scheme == "http" and not loopback(url.hostname):
            raise ValueError("plain HTTP upstream must be a loopback address")
        self.scheme, self.host, self.port = url.scheme, url.hostname, url.port
        self.path = url.path.rstrip("/") + "/chat/completions"
        if reasoning_effort is not None and not re.fullmatch(r"[a-z]{1,16}", reasoning_effort):
            raise ValueError("invalid reasoning effort")
        # Added to requests that carry none; the guest itself never sets it.
        self.reasoning_effort = reasoning_effort
        self.key_file = Path(key_file)
        if not self.key_file.is_absolute():
            raise ValueError("API key file path must be absolute")
        self.read_key()

    def read_key(self):
        try:
            fd = os.open(self.key_file, os.O_RDONLY | os.O_NONBLOCK)
        except OSError:
            raise KeyFileError("API key file is unreadable") from None
        with os.fdopen(fd, "rb") as file:
            if not stat.S_ISREG(os.fstat(file.fileno()).st_mode):
                raise KeyFileError("API key file is not a regular file")
            data = file.read(4097)
        key = data.strip()
        if len(data) > 4096 or not re.fullmatch(rb"[\x21-\x7e]+", key):
            raise KeyFileError("API key file is malformed")
        return key.decode("ascii")

    @contextlib.contextmanager
    def post(self, body):
        connection = http.client.HTTPSConnection if self.scheme == "https" else http.client.HTTPConnection
        headers = {"Content-Type": "application/json",
                   "Accept": "text/event-stream" if body.get("stream") else "application/json",
                   "Authorization": "Bearer " + self.read_key()}
        # Reasoning models can think for minutes; this bounds one socket wait, not the whole reply.
        with contextlib.closing(connection(self.host, self.port, timeout=300)) as conn:
            conn.connect()
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            conn.request("POST", self.path, json.dumps(body, ensure_ascii=False).encode(), headers)
            del headers
            with conn.getresponse() as response:
                yield response


def passthrough(chat, model, reasoning_effort=None):
    """Accept a guest request for this run's model. The body is forwarded unchanged,
    except that the run's reasoning effort is added when the request names none."""
    if (not isinstance(chat, dict) or chat.get("model") != model or not isinstance(chat.get("messages"), list)
            or not chat["messages"] or not isinstance(chat.get("stream", False), bool)):
        raise InvalidChat()
    if reasoning_effort and "reasoning_effort" not in chat:
        chat = dict(chat, reasoning_effort=reasoning_effort)
    return chat, chat.get("stream", False)


def counts(raw):
    """Token counts for calls.jsonl, or None when the upstream sent no usable usage."""
    if not isinstance(raw, dict) or type(raw.get("prompt_tokens")) is not int:
        return None
    details = raw.get("prompt_tokens_details")
    cached = details.get("cached_tokens") if isinstance(details, dict) else None
    return dict(prompt_tokens=raw["prompt_tokens"], completion_tokens=raw.get("completion_tokens"),
                prompt_tokens_details=dict(cached_tokens=cached))


def chunks(reader):
    """Yield (raw data, parsed chunk) for each upstream SSE event until [DONE].

    Raises BadResponse when the stream ends without [DONE] or carries an error.
    """
    limit = 8 * 1024 * 1024
    data = bytearray()
    while True:
        line = reader.readline(limit + 1)
        if len(line) > limit or len(data) + len(line) > limit:
            raise BadResponse()
        if not line:
            raise BadResponse()
        if line in (b"\r\n", b"\n"):
            if not data:
                continue
            raw = bytes(data.rstrip(b"\n"))
            data.clear()
            if raw.strip() == b"[DONE]":
                return
            chunk = json.loads(raw)
            if not isinstance(chunk, dict):
                raise BadResponse()
            if "error" in chunk:
                failure = chunk["error"]
                code = failure.get("code") if isinstance(failure, dict) else None
                if code in ("insufficient_quota", "rate_limit_exceeded", "usage_limit_reached"):
                    raise UpstreamQuota()
                raise BadResponse()
            yield raw, chunk
        elif line.startswith(b"data:"):
            data.extend(line[5:].removeprefix(b" ").rstrip(b"\r\n") + b"\n")


def produced(chunk):
    """Whether a chunk carries reply text or a tool call (reasoning text does not count)."""
    for choice in chunk.get("choices") or ():
        delta = choice.get("delta") if isinstance(choice, dict) else None
        if isinstance(delta, dict) and (delta.get("content") or delta.get("tool_calls")):
            return True
    return False
