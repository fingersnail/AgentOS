//! OpenAI-compatible provider over a streaming iface-http client.
use crate::{
    chat::{ChatStream, Delta},
    prompt,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_context::Contexts;
use iface_http::{Error, ExchangeObserver, HttpClient, ResponsePart, ResponseStream};
use iface_model::{
    Chunk, FinishReason, Finished, ModelError, Provider, ProviderOptions, ProviderStream, Request,
    Tool, Usage,
};
use iface_platform::UtcClock;

pub use crate::prompt::EncodedSegments;

pub struct OpenAiProvider {
    pub encoded: EncodedSegments,
    pub client: Arc<dyn HttpClient>,
    pub contexts: Arc<dyn Contexts>,
    pub target: String,
    pub utc: Option<Arc<dyn UtcClock>>,
    /// Assembled by the origin owner. The request body and events omit credentials.
    pub headers: iface_http::Headers,
}
fn http_error(e: Error) -> ModelError {
    match e {
        Error::Protocol => ModelError::InvalidResponse,
        Error::InvalidRequest => ModelError::InvalidRequest,
        _ => ModelError::Transport,
    }
}
impl Provider for OpenAiProvider {
    fn expire_idle(&self, observer: &Arc<dyn ExchangeObserver>, now: u64) -> Option<u64> {
        self.client.expire_idle(observer, now)
    }
    fn sends_on_poll(&self) -> bool {
        self.client.sends_on_poll()
    }
    fn can_prepare_on_submit(&self) -> bool {
        self.client.can_prepare_on_submit()
    }
    fn start(
        &self,
        req: &Request,
        options: ProviderOptions<'_>,
    ) -> Result<Box<dyn ProviderStream>, ModelError> {
        let ProviderOptions { transport, sources } = options;
        let observer = transport.observer.clone();
        // The in-kernel provider accepts native interface names. HTTPS endpoints
        // receive portable function names in both declarations and history.
        let portable = self.target.starts_with("https://");
        if let Some(o) = &observer {
            o.timing("model.encode_begin", req.caller.activity.random as u64, 0);
        }
        let mut reads = prompt::SealedReads::default();
        let local_pin = if sources.is_none() {
            prompt::pin_source(&*self.contexts, req)?
        } else {
            Vec::new()
        };
        let mut http = prompt::request(
            req,
            self.contexts.as_ref(),
            &self.encoded,
            &self.target,
            portable,
            &mut reads,
            sources.unwrap_or(&local_pin),
        )?;
        drop(local_pin);
        http.headers.extend(self.headers.iter().cloned());
        if let Some(o) = &observer {
            o.timing("model.encoded", 0, 0);
            if reads.total != 0 {
                o.timing("model.sealed_reads", reads.total, reads.shared);
                o.timing(
                    "model.sealed_materialization",
                    reads.copied_bytes,
                    reads.reused,
                );
            }
        }
        let response = self.client.start(http, transport).map_err(http_error)?;
        Ok(Box::new(Stream {
            observer,
            credential: crate::credential::Credential::from_headers(&self.headers),
            response,
            chat: None,
            utc: self.utc.clone(),
            tools: req.tools.clone(),
            portable,
            calls: BTreeMap::new(),
            tool_bytes: 0,
            chunks: VecDeque::new(),
            usage: None,
            finish_reason: None,
            done: false,
            ended: false,
            yielded: false,
        }))
    }
}

#[derive(Default)]
struct Fragments {
    id: String,
    name: String,
    args: String,
}
struct Stream {
    observer: Option<Arc<dyn ExchangeObserver>>,
    credential: crate::credential::Credential,
    response: Box<dyn ResponseStream>,
    chat: Option<ChatStream>,
    utc: Option<Arc<dyn UtcClock>>,
    tools: Vec<Tool>,
    portable: bool,
    calls: BTreeMap<u32, Fragments>,
    tool_bytes: usize,
    chunks: VecDeque<Chunk>,
    usage: Option<Usage>,
    finish_reason: Option<FinishReason>,
    done: bool,
    ended: bool,
    yielded: bool,
}
impl Stream {
    fn delta(&mut self, d: Delta) -> Result<(), ModelError> {
        match d {
            Delta::Text { choice: 0, text } if self.finish_reason.is_none() => {
                let safe = self.credential.text(text)?;
                if !safe.is_empty() {
                    self.chunks.push_back(Chunk::Text(safe));
                }
            }
            Delta::Tool {
                choice: 0,
                index,
                id,
                name,
                arguments,
            } if self.finish_reason.is_none() => {
                let part = self.calls.entry(index).or_default();
                for (slot, piece) in [
                    (&mut part.id, id),
                    (&mut part.name, name),
                    (&mut part.args, arguments),
                ] {
                    if let Some(s) = piece {
                        self.tool_bytes = self.tool_bytes.saturating_add(s.len());
                        if self.tool_bytes > 256 * 1024 {
                            return Err(ModelError::InvalidResponse);
                        }
                        if slot.is_empty() {
                            *slot = s;
                        } else {
                            slot.push_str(&s);
                        }
                    }
                }
                if self.calls.len() > 64 {
                    return Err(ModelError::InvalidResponse);
                }
            }
            Delta::FinishReason { choice: 0, reason } if self.finish_reason.is_none() => {
                let reason = FinishReason::parse(&reason)?;
                self.finish_reason = Some(reason);
                let suffix = self.credential.end();
                if !suffix.is_empty() {
                    self.chunks.push_back(Chunk::Text(suffix));
                }
                if reason.check().is_err() {
                    // Wait for usage and EOF. Partial calls must never reach the executor.
                    self.calls.clear();
                    return Ok(());
                }
                if (reason == FinishReason::ToolCalls) == self.calls.is_empty() {
                    return Err(ModelError::InvalidResponse);
                }
                let mut ids = BTreeSet::new();
                for (_, f) in core::mem::take(&mut self.calls) {
                    self.credential.check(&f.id)?;
                    self.credential.check(&f.name)?;
                    self.credential.check(&f.args)?;
                    // Escaped JSON strings become ordinary text in kernel arguments.
                    if self.credential.is_configured()
                        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&f.args)
                    {
                        self.credential
                            .check(&alloc::string::ToString::to_string(&value))?;
                    }
                    if f.id.is_empty() || !ids.insert(f.id.clone()) {
                        return Err(ModelError::InvalidResponse);
                    }
                    self.chunks.push_back(prompt::invocation(
                        f.id,
                        f.name,
                        f.args,
                        &self.tools,
                        self.portable,
                    ));
                }
            }
            Delta::Usage(u) if self.usage.is_none() => {
                self.usage = Some(u);
                if let Some(o) = &self.observer {
                    o.timing("model.usage", 0, 0);
                }
            }
            Delta::Done if self.finish_reason.is_some() && !self.done => {
                self.done = true;
                if let Some(o) = &self.observer {
                    o.timing("model.done", 0, 0);
                }
            }
            _ => return Err(ModelError::InvalidResponse),
        }
        Ok(())
    }
}
impl ProviderStream for Stream {
    fn can_restart_text(&self) -> bool {
        self.tools.is_empty()
            && self.calls.is_empty()
            && self.finish_reason.is_none()
            && self.usage.is_none()
            && !self.done
    }

    fn take_decoded_text(&mut self) -> Vec<String> {
        let mut text = Vec::new();
        while matches!(self.chunks.front(), Some(Chunk::Text(_))) {
            if let Some(Chunk::Text(part)) = self.chunks.pop_front() {
                text.push(part);
            }
        }
        text
    }
    fn has_buffered_output(&self) -> bool {
        !self.chunks.is_empty()
            || self.finish_reason.is_some()
            || self.response.has_buffered_parts()
    }
    fn arm_ready(&mut self, wake: Box<dyn FnOnce() + Send>) -> Option<u64> {
        // Exhausting our decode budget is a cooperative yield. No transport
        // wait was registered and the last readable edge may already be spent.
        if self.yielded {
            wake();
            return Some(u64::MAX);
        }
        self.response.arm_ready(wake)
    }
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
        self.yielded = false;
        if let Some(chunk) = self.chunks.pop_front() {
            return Ok(Some(chunk));
        }
        if self.ended {
            return Err(ModelError::UnknownRequest);
        }
        // A response head, partial SSE frame or usage-only frame can leave more
        // HTTP parts ready. Only yield on a real read wait or after a bounded turn.
        for _ in 0..8 {
            let part = match self.response.poll() {
                Ok(part) => part,
                Err(Error::Busy) => None,
                Err(e) => return Err(http_error(e)),
            };
            match part {
                Some(ResponsePart::Head(h)) if self.chat.is_none() => {
                    let now = self
                        .utc
                        .as_ref()
                        .and_then(|c| i64::try_from(c.unix_seconds().ok()?).ok());
                    self.chat = Some(ChatStream::from_head(&h, now, 256 * 1024)?);
                }
                Some(ResponsePart::Body(bytes)) => {
                    let deltas = self
                        .chat
                        .as_mut()
                        .ok_or(ModelError::InvalidResponse)?
                        .feed_observed(&bytes, |phase| {
                            if let Some(o) = &self.observer {
                                o.timing(phase, 0, 0);
                            }
                        })?;
                    if let Some(o) = &self.observer {
                        o.timing("model.parsed", bytes.len() as u64, deltas.len() as u64);
                    }
                    for d in deltas {
                        self.delta(d)?;
                    }
                    if let Some(o) = &self.observer {
                        o.timing("model.merged", self.chunks.len() as u64, 0);
                    }
                }
                Some(ResponsePart::End) => {
                    self.chat.take().ok_or(ModelError::InvalidResponse)?.end()?;
                    if !self.done {
                        return Err(ModelError::InvalidResponse);
                    }
                    self.ended = true;
                    return Ok(Some(Chunk::Finished(Finished {
                        usage: self.usage.take().ok_or(ModelError::InvalidResponse)?,
                        reason: self.finish_reason.ok_or(ModelError::InvalidResponse)?,
                    })));
                }
                None => return Ok(None),
                _ => return Err(ModelError::InvalidResponse),
            }
            if let Some(chunk) = self.chunks.pop_front() {
                return Ok(Some(chunk));
            }
        }
        self.yielded = true;
        Ok(None)
    }
}
