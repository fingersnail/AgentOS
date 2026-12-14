//! OpenAI-compatible Chat Completions wire driver. HTTP transfers body bytes
//! via iface-http. Tool argument fragments stay strings until the whole call
//! is available, including when the split falls inside JSON syntax.
use crate::sse;
use alloc::{string::String, vec, vec::Vec};
use core::str;
use iface_http::{Request, ResponseHead};
use iface_model::{ModelError, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc2822};

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename = "function")]
pub struct ToolCall<S = String> {
    pub id: S,
    pub function: FunctionCall<S>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FunctionCall<S = String> {
    pub name: S,
    pub arguments: S,
}

/// Copy cached JSON fragments verbatim. The caller only supplies validated raw
/// values. Model names and request parameters still use serde's JSON escaping.
pub(crate) fn encode_cached(
    target: &str,
    model: &str,
    messages: &[alloc::sync::Arc<serde_json::value::RawValue>],
    tools: Option<&serde_json::value::RawValue>,
    options: &serde_json::Map<String, Value>,
    capacity: usize,
) -> Result<Request, serde_json::Error> {
    let mut body = Vec::with_capacity(capacity);
    body.extend_from_slice(br#"{"model":"#);
    body.extend_from_slice(serde_json::to_string(model)?.as_bytes());
    body.extend_from_slice(br#","messages":["#);
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            body.push(b',');
        }
        body.extend_from_slice(message.get().as_bytes());
    }
    body.push(b']');
    if let Some(tools) = tools {
        body.extend_from_slice(br#","tools":"#);
        body.extend_from_slice(tools.get().as_bytes());
    }
    body.extend_from_slice(br#","stream":true,"stream_options":{"include_usage":true}"#);
    if !options.is_empty() {
        let object = serde_json::to_vec(options)?;
        body.push(b',');
        body.extend_from_slice(&object[1..object.len() - 1]);
    }
    body.push(b'}');
    Ok(post(target, body))
}

fn post(target: &str, body: Vec<u8>) -> Request {
    Request {
        method: "POST".into(),
        target: target.into(),
        headers: vec![
            ("Content-Type".into(), b"application/json".to_vec()),
            ("Accept".into(), b"text/event-stream".to_vec()),
        ],
        body,
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Delta {
    Text {
        choice: u32,
        text: String,
    },
    Tool {
        choice: u32,
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
    },
    FinishReason {
        choice: u32,
        reason: String,
    },
    Usage(Usage),
    Done,
}

#[derive(Deserialize)]
struct Chunk {
    choices: Vec<Choice>,
    usage: Option<TokenCounts>,
}

#[derive(Deserialize)]
struct Choice {
    index: u32,
    delta: ChoiceDelta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChoiceDelta {
    content: Option<String>,
    tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: u32,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct TokenCounts {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

pub struct ChatStream {
    events: sse::Decoder,
    done: bool,
}

impl From<sse::LimitExceeded> for ModelError {
    fn from(_: sse::LimitExceeded) -> Self {
        Self::InvalidResponse
    }
}

impl ChatStream {
    /// unix_now is UTC seconds since the epoch; delta-seconds Retry-After works
    /// with no wall clock. An unusable field still reports RateLimited.
    pub fn from_head(
        head: &ResponseHead,
        unix_now: Option<i64>,
        max_event_bytes: usize,
    ) -> Result<Self, ModelError> {
        if head.status == 429 {
            let retry_after_ns =
                single_header(head, "Retry-After").and_then(|field| retry_after(field, unix_now));
            return Err(ModelError::RateLimited { retry_after_ns });
        }
        // A client error is a refusal, not a malformed model decision. Leave
        // transient timeouts, early data and explicit retry hints recoverable.
        if (400..500).contains(&head.status)
            && !matches!(head.status, 408 | 425)
            && single_header(head, "Retry-After")
                .and_then(|field| retry_after(field, unix_now))
                .is_none()
        {
            return Err(ModelError::RequestRejected { status: head.status });
        }
        if !(200..300).contains(&head.status) {
            return Err(ModelError::InvalidResponse);
        }
        match single_header(head, "Content-Type") {
            Some(mime)
                if mime
                    .split(|&b| b == b';')
                    .next()
                    .is_some_and(|v| v.trim_ascii().eq_ignore_ascii_case(b"text/event-stream")) => {
            }
            _ => return Err(ModelError::InvalidResponse),
        }
        Ok(Self {
            events: sse::Decoder::new(max_event_bytes),
            done: false,
        })
    }

    /// Returns model deltas as soon as the enclosing SSE event ends.
    pub fn feed(&mut self, body: &[u8]) -> Result<Vec<Delta>, ModelError> {
        self.feed_observed(body, |_| {})
    }

    pub(crate) fn feed_observed(
        &mut self,
        body: &[u8],
        mut mark: impl FnMut(&'static str),
    ) -> Result<Vec<Delta>, ModelError> {
        let mut out = Vec::new();
        self.events.visit(body, |_, data, _| {
            if self.done {
                return Err(ModelError::InvalidResponse);
            }
            if data == "[DONE]" {
                self.done = true;
                out.push(Delta::Done);
                return Ok(());
            }
            mark("model.parse_event");
            let first = out.len();
            let chunk: Chunk =
                serde_json::from_str(data).map_err(|_| ModelError::InvalidResponse)?;
            for choice in chunk.choices {
                if let Some(text) = choice.delta.content.filter(|s| !s.is_empty()) {
                    out.push(Delta::Text {
                        choice: choice.index,
                        text,
                    });
                }
                for tool in choice.delta.tool_calls.into_iter().flatten() {
                    let f = tool.function.unwrap_or_default();
                    out.push(Delta::Tool {
                        choice: choice.index,
                        index: tool.index,
                        id: tool.id,
                        name: f.name,
                        arguments: f.arguments,
                    });
                }
                if let Some(reason) = choice.finish_reason {
                    out.push(Delta::FinishReason {
                        choice: choice.index,
                        reason,
                    });
                }
            }
            if let Some(usage) = chunk.usage {
                out.push(Delta::Usage(Usage {
                    input_tokens: usage.prompt_tokens,
                    output_tokens: usage.completion_tokens,
                    cached_input_tokens: usage.prompt_tokens_details.map_or(0, |p| p.cached_tokens),
                }));
            }
            if out[first..]
                .iter()
                .any(|d| matches!(d, Delta::Text { choice: 0, .. }))
            {
                mark("model.parsed_text");
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// A finish_reason belongs to one choice. The usage-only event can follow
    /// it, so a transport EOF before the SSE terminator is an incomplete reply.
    pub fn end(mut self) -> Result<(), ModelError> {
        self.events.eof();
        if self.done {
            Ok(())
        } else {
            Err(ModelError::Transport)
        }
    }
}

fn single_header<'a>(head: &'a ResponseHead, name: &str) -> Option<&'a [u8]> {
    let mut fields = head
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let (_, value) = fields.next()?;
    fields.next().is_none().then_some(value)
}

fn retry_after(field: &[u8], unix_now: Option<i64>) -> Option<u64> {
    let value = str::from_utf8(field.trim_ascii()).ok()?;
    let seconds = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        value.parse::<u64>().ok()?
    } else {
        let due = OffsetDateTime::parse(value, &Rfc2822)
            .ok()?
            .unix_timestamp();
        due.saturating_sub(unix_now?).max(0) as u64
    };
    Some(seconds.saturating_mul(1_000_000_000))
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use alloc::sync::Arc;
    use serde_json::{json, value::to_raw_value};

    #[test]
    fn cached_envelope_matches_typed_encoding_byte_for_byte() {
        let history = [
            Message::System {
                content: "line\nquoted \"text\"".into(),
            },
            Message::User {
                content: "雪".into(),
            },
        ];
        let tools = [json!({"name":"reader"})];
        let raw_tools = to_raw_value(&tools).unwrap();
        let model = "test\\model";
        for count in 0..=history.len() {
            let messages = &history[..count];
            let raw: Vec<_> = messages
                .iter()
                .map(|m| Arc::from(to_raw_value(m).unwrap()))
                .collect();
            for with_tools in [false, true] {
                for options in [
                    serde_json::Map::new(),
                    serde_json::Map::from_iter([("x\"y".into(), json!(["\n", true]))]),
                ] {
                    let mut expected = alloc::format!(
                        r#"{{"model":{},"messages":{}"#,
                        serde_json::to_string(model).unwrap(),
                        serde_json::to_string(messages).unwrap(),
                    );
                    if with_tools {
                        expected.push_str(r#","tools":[{"name":"reader"}]"#);
                    }
                    expected.push_str(r#","stream":true,"stream_options":{"include_usage":true}"#);
                    for (key, value) in &options {
                        expected.push_str(&alloc::format!(
                            ",{}:{value}",
                            serde_json::to_string(key).unwrap()
                        ));
                    }
                    expected.push('}');
                    let cached = encode_cached(
                        "/",
                        model,
                        &raw,
                        with_tools.then_some(&*raw_tools),
                        &options,
                        0,
                    )
                    .unwrap();
                    assert_eq!(expected.as_bytes(), cached.body);
                }
            }
        }
    }
}
