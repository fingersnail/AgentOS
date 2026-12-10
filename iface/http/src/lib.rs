#![no_std]
#![forbid(unsafe_code)]

//! HTTP clients, server requests and message-oriented WebSocket connections.

extern crate alloc;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

pub type Headers = Vec<(String, Vec<u8>)>;

#[derive(Clone, Eq, PartialEq)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl core::fmt::Debug for Request {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("target", &self.target)
            .field("header_count", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Headers,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResponsePart {
    Head(ResponseHead),
    Body(Vec<u8>),
    End,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SocketMessage {
    Text(String),
    Binary(Vec<u8>),
    Close { code: Option<u16>, reason: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Busy,
    InvalidRequest,
    Protocol,
    Closed,
    Transport,
    Timeout,
}

pub trait ResponseStream: Send {
    /// Arm a one-shot after an empty poll. A successful registration returns the
    /// next absolute clock deadline (u64::MAX for an untimed wait). The wake
    /// may run before this method returns. Poll-only streams return None.
    fn arm_ready(&mut self, _wake: Box<dyn FnOnce() + Send>) -> Option<u64> {
        None
    }

    /// Framed parts already available to the decoder without a further read.
    fn has_buffered_parts(&self) -> bool {
        false
    }
    fn poll(&mut self) -> Result<Option<ResponsePart>, Error>;
}

/// Transport events for exchanges sharing an accounting scope and connection pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IdleLimits {
    pub count: usize,
    pub lifetime_ns: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferFailure {
    Connect,
    Timeout,
    Reset,
    Closed,
    Transport,
}

pub trait ExchangeObserver: Send + Sync {
    /// An exchange-specific observer can share idle sockets with its accounting scope.
    fn pool_scope(&self) -> Option<Arc<dyn ExchangeObserver>> {
        None
    }
    fn idle_limits(&self) -> Option<IdleLimits> {
        None
    }
    fn now_ns(&self) -> u64 {
        0
    }
    fn idle_until(&self, _deadline: u64) {}
    /// Recheck an origin cooldown before the first application request byte.
    fn may_send(&self) -> bool {
        true
    }
    fn connected(&self);
    fn tls_established(&self);
    fn request_sent(&self, first_on_connection: bool);
    /// HTTP bytes accepted by the local transport (including headers), at
    /// send completion or failure. This does not acknowledge peer receipt.
    fn request_transfer(&self, _written: u64, _failure: Option<TransferFailure>) {}
    /// First response headers received, or an exchange abandoned before them.
    fn response_started(&self) {}
    /// Collect socket wake and read timestamps until the first response byte.
    fn trace_first_read(&self) -> bool {
        false
    }
    /// Opt-in diagnostics. Values are counts or opaque identifiers, never payloads.
    fn timing(&self, _phase: &'static str, _a: u64, _b: u64) {}
}

#[derive(Default)]
pub struct ExchangeOptions {
    pub observer: Option<Arc<dyn ExchangeObserver>>,
    /// Bypass the idle pool at checkout and close the connection after the exchange.
    pub fresh_connection: bool,
}

pub trait HttpClient: Send + Sync {
    /// Drop expired idle sockets for this observer and return the next expiry.
    fn expire_idle(&self, _observer: &Arc<dyn ExchangeObserver>, _now: u64) -> Option<u64> {
        None
    }
    /// Starting an exchange can dial, but writes no HTTP bytes until the stream is polled.
    fn sends_on_poll(&self) -> bool {
        false
    }
    /// Nonblocking preparation on a submitting carrier is supported. The first
    /// HTTP write still belongs to the receive stream's first poll.
    fn can_prepare_on_submit(&self) -> bool {
        false
    }
    /// Transfer the request, including its body, to a new HTTP exchange.
    fn start(
        &self,
        request: Request,
        options: ExchangeOptions,
    ) -> Result<Box<dyn ResponseStream>, Error>;
}

/// One-shot notification after a nonblocking operation made no progress. The
/// callback may run during registration. A false return requires polling.
pub type ReadyWake = Box<dyn FnOnce() + Send>;

pub trait WebSocket: Send {
    fn receive(&mut self) -> Result<Option<SocketMessage>, Error>;
    fn send(&mut self, message: &SocketMessage) -> Result<(), Error>;
    /// Number of in-flight read notifications, when the transport exposes it.
    fn read_waiters(&self) -> Option<usize> {
        None
    }
    fn notify_ready(&mut self, _wake: ReadyWake) -> bool {
        false
    }
}

pub trait Responder: Send {
    fn respond(&mut self, head: &ResponseHead, body: &[u8]) -> Result<(), Error>;
    fn upgrade(&mut self, subprotocol: Option<&str>) -> Result<Box<dyn WebSocket>, Error>;
    fn notify_ready(&mut self, _wake: ReadyWake) -> bool {
        false
    }
}

pub struct Incoming {
    pub request: Request,
    pub responder: Box<dyn Responder>,
}

pub trait HttpServer: Send + Sync {
    /// When idle HTTP connections can expire, call accept again by this monotonic deadline.
    fn next_idle_deadline_ns(&self) -> Option<u64> {
        None
    }
    fn accept(&self) -> Result<Option<Incoming>, Error>;
    /// Arm after an empty accept. Queued requests, transport errors and new
    /// connections each make the next accept eligible to run.
    fn notify_ready(&self, _wake: ReadyWake) -> bool {
        false
    }
}
