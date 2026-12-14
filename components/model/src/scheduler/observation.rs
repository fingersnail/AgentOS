use super::{Arc, Attribute, Counters, ExchangeObserver, Locked, ModelError, Value, Vec, attr};
use agent_base::sync::ThreadLock;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_http::{IdleLimits, TransferFailure};

/// Send completion belongs to a single attempt, including when tracing is off.
/// Accounting, send admission and idle expiry still share the original pool.
pub(super) struct RequestObserver {
    stage_id: Option<u64>,
    shared: Arc<Counters>,
    interval: Option<Arc<iface_model::RequestInterval>>,
    sent: AtomicBool,
    received: AtomicBool,
    transfer: ThreadLock<(Option<u64>, Option<TransferFailure>)>,
}

impl RequestObserver {
    pub(super) fn new(
        stage_id: Option<u64>,
        interval: Option<Arc<iface_model::RequestInterval>>,
        shared: Arc<Counters>,
    ) -> Self {
        Self {
            stage_id,
            interval,
            shared,
            sent: AtomicBool::new(false),
            received: AtomicBool::new(false),
            transfer: ThreadLock::new((None, None)),
        }
    }
}

impl super::Job {
    pub(super) fn sent(&self) -> bool {
        self.observation
            .as_ref()
            .is_some_and(|o| o.sent.load(Ordering::Acquire))
    }

    pub(super) fn failure_fields(
        &self,
        error: &ModelError,
        reason_key: &str,
        deadline_expired: bool,
    ) -> Vec<Attribute> {
        // dispatch creates a fresh observer slot. A backoff terminal cannot inherit
        // a failed socket or byte count from the attempt that scheduled the retry.
        let (written, failure) = self
            .observation
            .as_ref()
            .map(|observer| observer.transfer.with(|value| *value))
            .unwrap_or_default();
        let reason = match error {
            ModelError::Transport | ModelError::OutcomeUnknown if deadline_expired => "deadline",
            ModelError::Transport | ModelError::OutcomeUnknown => match failure {
                Some(TransferFailure::Connect) => "connect",
                Some(TransferFailure::Timeout) => "timeout",
                Some(TransferFailure::Reset) => "reset",
                Some(TransferFailure::Closed) => "closed",
                Some(TransferFailure::Transport) | None => "transport",
            },
            ModelError::RateLimited { .. } => "rate_limited",
            ModelError::RequestRejected { .. } => "request_rejected",
            ModelError::InvalidResponse => "invalid_response",
            ModelError::Cancelled => "cancelled",
            ModelError::InvalidRequest => "invalid_request",
            ModelError::QueueFull => "queue_full",
            ModelError::Context => "context",
            ModelError::Event => "event",
            ModelError::OutputLimit => "output_limit",
            ModelError::ContentFiltered => "content_filtered",
            ModelError::UnknownRequest => "unknown_request",
        };
        let mut fields = alloc::vec![
            Attribute {
                name: "phase".into(),
                value: Value::Text(self.phase.into())
            },
            Attribute {
                name: reason_key.into(),
                value: Value::Text(reason.into())
            },
        ];
        if let ModelError::RequestRejected { status } = error {
            fields.push(attr("http_status", u64::from(*status)));
        }
        if let Some(n) = written {
            fields.push(attr("request_bytes_written", n));
        }
        if let Some(observer) = &self.observation {
            fields.push(Attribute {
                name: "request_sent".into(),
                value: Value::Bool(observer.sent.load(Ordering::Acquire)),
            });
        }
        fields
    }
}

impl ExchangeObserver for RequestObserver {
    fn pool_scope(&self) -> Option<Arc<dyn ExchangeObserver>> {
        Some(self.shared.clone())
    }
    fn idle_limits(&self) -> Option<IdleLimits> {
        self.shared.idle_limits()
    }
    fn now_ns(&self) -> u64 {
        self.shared.now_ns()
    }
    fn idle_until(&self, deadline: u64) {
        self.shared.idle_until(deadline);
    }
    fn may_send(&self) -> bool {
        self.shared.may_send()
    }
    fn connected(&self) {
        self.shared.connected();
    }
    fn tls_established(&self) {
        self.shared.tls_established();
    }
    fn request_sent(&self, first: bool) {
        self.sent.store(true, Ordering::Release);
        if let Some(interval) = &self.interval {
            interval.sent(self.shared.now_ns());
        }
        self.shared.request_sent(first);
        if let Some(id) = self.stage_id {
            self.shared.timing("call.sent", id, u64::from(first));
        }
    }
    fn request_transfer(&self, written: u64, failure: Option<TransferFailure>) {
        self.transfer
            .with(|transfer| *transfer = (Some(written), failure));
    }
    fn response_started(&self) {
        self.shared.response_started();
    }
    fn trace_first_read(&self) -> bool {
        self.stage_id.is_some() && !self.received.load(Ordering::Relaxed)
    }
    fn timing(&self, phase: &'static str, a: u64, b: u64) {
        self.shared.timing(phase, a, b);
        let Some(id) = self.stage_id else { return };
        match phase {
            "http.encoded" => self.shared.timing("call.encoded", id, 0),
            "http.readable" => self.shared.timing("call.readable", id, 0),
            "http.first_read_begin" => self.shared.timing("call.first_read_begin", id, a),
            "http.received" if !self.received.swap(true, Ordering::Relaxed) => {
                self.shared.timing("call.first_byte", id, 0);
            }
            "model.parsed" => self.shared.timing("call.parsed", id, 0),
            _ => {}
        }
    }
}
