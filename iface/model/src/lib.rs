#![no_std]
#![forbid(unsafe_code)]

//! Model I/O requests, provider streams, tool calls and usage.

extern crate alloc;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_context::ContextView;
use iface_environment::Signature;
pub use iface_http::ExchangeObserver;
use iface_kernel::{Call, CallContext, Value};
use iface_object::ObjectId;

/// JSON representation of a kernel value in model parameters and tool results.
pub fn value_json(value: &Value) -> serde_json::Value {
    use alloc::string::ToString;
    use serde_json::Value as Json;
    match value {
        Value::Unit => Json::Null,
        Value::Bool(b) => (*b).into(),
        Value::U64(n) => (*n).into(),
        Value::I64(n) => (*n).into(),
        Value::Text(s) => s.clone().into(),
        Value::Bytes(bytes) => serde_json::json!(bytes),
        Value::Object(id) => id.to_string().into(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// Descriptions in signature parameter order. Extra entries are ignored on the wire.
    pub parameter_descriptions: Vec<String>,
    pub signature: Signature,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub caller: CallContext,
    pub context: ContextView,
    pub model: String,
    pub parameters: Vec<(String, Value)>,
    pub tools: Vec<Tool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// System-wide cumulative model transport and provider-cache observations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ModelCounters {
    pub connections: u64,
    pub request_connections: u64,
    pub tls_handshakes: u64,
    pub model_io_requests: u64,
    pub direct_requests: u64,
    /// Cached input tokens reported by the provider.
    pub prefix_cache_hits: u64,
}

/// A provider may stop after emitting only part of a tool call or text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Unspecified,
}
impl FinishReason {
    pub fn parse(reason: &str) -> Result<Self, ModelError> {
        match reason {
            "stop" => Ok(Self::Stop),
            "tool_calls" => Ok(Self::ToolCalls),
            "length" => Ok(Self::Length),
            "content_filter" => Ok(Self::ContentFilter),
            _ => Err(ModelError::InvalidResponse),
        }
    }
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Stop => Some("stop"),
            Self::ToolCalls => Some("tool_calls"),
            Self::Length => Some("length"),
            Self::ContentFilter => Some("content_filter"),
            Self::Unspecified => None,
        }
    }
    pub fn check(self) -> Result<(), ModelError> {
        match self {
            Self::Length => Err(ModelError::OutputLimit),
            Self::ContentFilter => Err(ModelError::ContentFiltered),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Finished {
    pub usage: Usage,
    pub reason: FinishReason,
}
impl core::ops::Deref for Finished {
    type Target = Usage;
    fn deref(&self) -> &Usage {
        &self.usage
    }
}
impl From<Usage> for Finished {
    fn from(usage: Usage) -> Self {
        Self {
            usage,
            reason: FinishReason::Unspecified,
        }
    }
}

pub type Outcome = Result<Vec<Chunk>, ModelError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Chunk {
    Text(String),
    Tool {
        id: String,
        call: Call,
    },
    /// Preserve the original call ID and arguments for a correlated tool error.
    InvalidTool {
        id: String,
        name: String,
        arguments: String,
    },
    Finished(Finished),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelError {
    InvalidRequest,
    QueueFull,
    Context,
    Event,
    RateLimited { retry_after_ns: Option<u64> },
    Transport,
    /// The transport accepted the complete POST but no complete reply was
    /// verified. The provider may have executed it. Do not replay the turn.
    OutcomeUnknown,
    /// The provider refused this request before returning a model answer.
    /// A new decision or another agent cannot correct a protocol rejection.
    RequestRejected { status: u16 },
    InvalidResponse,
    OutputLimit,
    ContentFiltered,
    UnknownRequest,
    Cancelled,
}

pub trait ProviderStream: Send {
    /// Only an unfinished text stream with no actions or settlement can be
    /// restarted by a caller that allows speculative text replacement.
    fn can_restart_text(&self) -> bool {
        false
    }

    /// Arm a one-shot after an empty poll. A successful registration returns the
    /// next absolute clock deadline (u64::MAX for an untimed wait). The wake
    /// may run before this method returns. Poll-only streams return None.
    fn arm_ready(&mut self, _wake: Box<dyn FnOnce() + Send>) -> Option<u64> {
        None
    }

    /// Take only consecutive text already decoded alongside the last polled
    /// chunk. Never read the transport or consume a tool or terminal chunk.
    fn take_decoded_text(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// Output is buffered, or the model has sent a finish reason. The scheduler
    /// can poll again on this carrier, still checking the transport at EOF.
    fn has_buffered_output(&self) -> bool {
        false
    }

    /// None means no chunk is ready. Finished is the terminal chunk.
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError>;
}

/// The scheduler supplies observation and pinned input revisions for this exchange.
#[derive(Default)]
pub struct ProviderOptions<'a> {
    pub transport: iface_http::ExchangeOptions,
    pub sources: Option<&'a [Arc<iface_context::PinnedSnapshot>]>,
}

pub trait Provider: Send + Sync {
    fn expire_idle(&self, _observer: &Arc<dyn ExchangeObserver>, _now: u64) -> Option<u64> {
        None
    }
    /// Starting a stream may prepare transport, but sends no model request bytes
    /// until the first poll. The scheduler can overlap dialing with opening output.
    fn sends_on_poll(&self) -> bool {
        false
    }
    /// A submitter with an idle permit may prepare a stream without blocking
    /// or sending request bytes.
    fn can_prepare_on_submit(&self) -> bool {
        false
    }
    fn start(
        &self,
        request: &Request,
        options: ProviderOptions<'_>,
    ) -> Result<Box<dyn ProviderStream>, ModelError>;
}

/// Guest monotonic timestamps for a single logical model request. The first
/// successful transport send starts the interval, including across retries.
pub struct RequestInterval {
    sent: AtomicU64,
    terminal: AtomicU64,
}

impl Default for RequestInterval {
    fn default() -> Self {
        Self {
            sent: AtomicU64::new(u64::MAX),
            terminal: AtomicU64::new(u64::MAX),
        }
    }
}

impl RequestInterval {
    pub fn sent(&self, ns: u64) {
        let _ = self
            .sent
            .compare_exchange(u64::MAX, ns, Ordering::Release, Ordering::Relaxed);
    }

    pub fn terminal(&self, ns: u64) {
        self.terminal.store(ns, Ordering::Release);
    }

    pub fn bounds(&self) -> Option<(u64, Option<u64>)> {
        let terminal = self.terminal.load(Ordering::Acquire);
        let sent = self.sent.load(Ordering::Acquire);
        (sent != u64::MAX).then_some((sent, (terminal != u64::MAX).then_some(terminal)))
    }
}

#[derive(Default)]
pub struct SubmitOptions {
    /// Keep shared prefixes alive until the provider finishes reading them.
    pub sources: Vec<Arc<iface_context::PinnedSnapshot>>,
    /// Transport timestamps for this request, independent of connection pooling.
    pub interval: Option<Arc<RequestInterval>>,
}

pub trait ModelIo: Send + Sync {
    fn counters(&self) -> ModelCounters {
        ModelCounters::default()
    }
    fn submit(&self, request: Request) -> Result<ObjectId, ModelError> {
        self.submit_with(request, SubmitOptions::default())
    }
    fn submit_with(&self, request: Request, options: SubmitOptions) -> Result<ObjectId, ModelError>;
    /// An agent turn must not restart even a text-only decision after upload.
    /// Backends supporting speculative text retries must disable them here.
    fn submit_turn(&self, request: Request, options: SubmitOptions) -> Result<ObjectId, ModelError> {
        self.submit_with(request, options)
    }
    fn cancel(&self, request: &ObjectId) -> Result<(), ModelError>;
    fn take_result(&self, caller: &CallContext, request: &ObjectId) -> Option<Outcome>;
}

/// A driver tick performs bounded nonblocking work. Usage is attributed to the
/// Agent that submitted the request even if another activity polls the driver.
pub trait ModelControl: Send + Sync {
    /// Earliest absolute clock time at which queued or parked work needs another poll.
    fn next_poll_ns(&self) -> Option<u64> {
        None
    }
    /// Concurrent carriers that can usefully advance independent model exchanges.
    fn poll_width(&self) -> usize {
        usize::from(self.active())
    }
    fn active(&self) -> bool {
        false
    }
    fn poll(&self) -> Result<bool, ModelError>;
    /// Cumulative provider-reported tokens for this driver's live Agent.
    /// Deleting the Agent releases its totals. An unknown Agent reads as zero.
    fn usage(&self, agent: &ObjectId) -> Usage;
}

/// Public transport facts for provider diagnostics. Credentials stay with the driver.
pub struct TransportSecurity {
    pub https: bool,
    pub authenticated: bool,
}

/// The configured model name and request service, or the boot configuration error.
pub type ConfiguredModel = Result<(String, Arc<dyn ModelIo>), String>;
pub const MODEL_CONFIGURATION: &str = "set MODEL_BASE_URL and MODEL_NAME in boot.cfg to use a model";

pub const MODEL_PROGRESS: &str = "model.progress";
pub const MODEL_RETRY: &str = "model.retry";
pub const MODEL_COMPLETED: &str = "model.completed";
pub const MODEL_FAILED: &str = "model.failed";
