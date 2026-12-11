"""Offline protocol fixture. Its scripted answers never contribute real-model quality samples."""
from contextlib import contextmanager
from io import BytesIO
import json
import re


def stream(records, named):
    return "".join((f"event: {r['type']}\n" if named else "") +
                   "data: " + json.dumps(r, ensure_ascii=False) + "\n\n" for r in records)


class FixtureProvider:
    model, key, temperature = "q1-fixture", "", 0.0

    def __init__(self, text='{"fixture":true}', usage=(7,3)):
        self.text,self.usage = text,usage

    def answer(self, body):
        return self.text

    def token_counts(self, body):
        return self.usage

    @contextmanager
    def response(self, route, body, query):
        text = self.answer(body)
        inp, out = self.token_counts(body)
        if route == "messages":
            block = {"type":"text", "text":text}
            msg = dict(id="msg_q1", type="message", role="assistant", model=self.model, content=[block],
                       stop_reason="end_turn", stop_sequence=None, usage={"input_tokens":inp, "output_tokens":out})
            events = [dict(type="message_start", message=msg | {"content":[], "stop_reason":None}),
                      dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
                      dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text=text)),
                      dict(type="content_block_stop", index=0),
                      dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
                           usage=dict(output_tokens=out)), dict(type="message_stop")]
        elif route == "responses":
            block = dict(type="output_text", text=text, annotations=[])
            item = dict(type="message", id="msg_q1", role="assistant", status="completed", content=[block])
            msg = dict(id="resp_q1", object="response", created_at=1, status="completed", model=self.model,
                       output=[item], usage=dict(input_tokens=inp, output_tokens=out,
                                                 total_tokens=inp+out if None not in (inp,out) else None))
            events = [dict(type="response.created", response=msg | {"status":"in_progress","output":[]}),
                      dict(type="response.output_item.added", output_index=0, item=item | {"content":[]}),
                      dict(type="response.content_part.added", item_id=item["id"], output_index=0, content_index=0,
                           part=block | {"text":""}),
                      dict(type="response.output_text.delta", item_id=item["id"], output_index=0, content_index=0, delta=text),
                      dict(type="response.output_text.done", item_id=item["id"], output_index=0, content_index=0, text=text),
                      dict(type="response.content_part.done", item_id=item["id"], output_index=0, content_index=0, part=block),
                      dict(type="response.output_item.done", output_index=0, item=item),
                      dict(type="response.completed", response=msg)]
        else:
            base = dict(id="chatcmpl_q1", model=self.model, created=1)
            usage = dict(prompt_tokens=inp, completion_tokens=out, total_tokens=inp+out if None not in (inp,out) else None)
            msg = base | dict(object="chat.completion", choices=[dict(index=0, finish_reason="stop",
                             message=dict(role="assistant", content=text))], usage=usage)
            events = [base | dict(object="chat.completion.chunk", choices=[dict(index=0, delta=d, finish_reason=reason)])
                      for d, reason in ((dict(role="assistant"),None),(dict(content=text),None),({},"stop"))]
            events.append(base | dict(object="chat.completion.chunk", choices=[], usage=usage))
        streaming = body.get("stream", False)
        wire = stream(events, route != "chat/completions") if streaming else json.dumps(msg)
        if streaming and route == "chat/completions":
            wire += "data: [DONE]\n\n"
        incoming = BytesIO(wire.encode())
        incoming.status = 200
        incoming.getheader = lambda *args: "text/event-stream" if streaming else "application/json"
        yield incoming


class GatewayFixture(FixtureProvider):
    """Let the actual steward, router and worker process a task with a fixed worker answer."""
    def answer(self, body):
        messages = body.get("messages", [])
        system = "\n".join(m.get("content","") for m in messages if m.get("role") == "system")
        steward, router = "你是管家" in system, "你是路由" in system
        if not steward and not router:
            return self.text
        candidates = "\n".join(m.get("content","") for m in messages if m.get("role") == "user")
        roster = re.search(r"分工与积压\n([^\n]+)", candidates)
        workers = json.loads(roster.group(1)) if roster else []
        if not workers:
            raise ValueError("gateway supplied no numbered candidate to the routing fixture")
        choice = workers[0]["number"]
        result = {"candidates": [choice]} if steward else {"choice": choice, "reason": "采用本轮实际候选"}
        result["environment"] = "general"
        return json.dumps(result, ensure_ascii=False)
