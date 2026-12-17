//! Retries end transport attempts. Completion or failure ends the logical request,
//! including a request that expires before its first or next attempt.
use super::{row, worker::Worker};
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::ToString,
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_event::Event;
use iface_kernel::Value;
use iface_model::{MODEL_COMPLETED, MODEL_FAILED, MODEL_PROGRESS, MODEL_RETRY};
use iface_object::ObjectId;
use iface_platform::Locked;
use serde_json::{Value as Json, json};

struct Publication {
    kind: &'static str,
    source: ObjectId,
    time_ns: u64,
    attempt: u64,
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    retry_reason: Option<alloc::string::String>,
    failure_reason: Option<alloc::string::String>,
    phase: Option<alloc::string::String>,
    request_bytes_written: Option<u64>,
    request_sent: Option<bool>,
    request_bytes_expected: Option<u64>,
    response_bytes_read: Option<u64>,
    connection_reused: Option<bool>,
}

// Other carriers can publish a whole burst between replay polls. Keep exactly
// the fields used for the attempt audit, independent of ordinary inbox retention.
pub(crate) struct ModelPublications(ThreadLock<Vec<Publication>>);
impl ModelPublications {
    pub fn new() -> Self {
        Self(ThreadLock::new(Vec::new()))
    }
    pub fn record(&self, event: &Event) {
        let number = |name| {
            event
                .attributes
                .iter()
                .find(|a| a.name == name)
                .and_then(|a| {
                    if let Value::U64(n) = a.value {
                        Some(n)
                    } else {
                        None
                    }
                })
        };
        let kind = match event.kind.as_str() {
            MODEL_PROGRESS if number("chunk") == Some(1) => MODEL_PROGRESS,
            MODEL_COMPLETED => MODEL_COMPLETED,
            MODEL_FAILED => MODEL_FAILED,
            MODEL_RETRY => MODEL_RETRY,
            _ => return,
        };
        let text = |name: &str| {
            event.attributes.iter().find_map(|a| match &a.value {
                Value::Text(value) if a.name == name => Some(value.clone()),
                _ => None,
            })
        };
        let flag = |name: &str| {
            event.attributes.iter().find_map(|a| match a.value {
                Value::Bool(value) if a.name == name => Some(value),
                _ => None,
            })
        };
        let record = Publication {
            kind,
            source: event.source.clone(),
            time_ns: event.time_ns,
            attempt: number("attempt").expect("model attempt number"),
            input: number("input_tokens"),
            output: number("output_tokens"),
            cached: number("cached_input_tokens"),
            retry_reason: text("retry_reason"),
            failure_reason: text("failure_reason"),
            phase: text("phase"),
            request_bytes_written: number("request_bytes_written"),
            request_sent: flag("request_sent"),
            request_bytes_expected: number("request_bytes_expected"),
            response_bytes_read: number("response_bytes_read"),
            connection_reused: flag("connection_reused"),
        };
        self.0.with(|pending| pending.push(record));
    }
}

pub(super) struct Attempts {
    publications: Arc<ModelPublications>,
    early: Vec<Publication>,
    last_retry: BTreeMap<ObjectId, u64>,
    first_progress: BTreeMap<ObjectId, u64>,
    completion_starts: BTreeMap<ObjectId, u64>,
    pub first_token: Vec<u64>,
    pub retried_requests: BTreeSet<ObjectId>,
    pub count: usize,
    pub unknown_usage: usize,
    pub retries: usize,
    pub exceptions: Vec<Json>,
    pub failed_requests: Vec<Json>,
    pub completed_requests: Vec<alloc::string::String>,
}
impl Attempts {
    pub fn new(publications: Arc<ModelPublications>) -> Self {
        Self {
            publications,
            early: Vec::new(),
            last_retry: BTreeMap::new(),
            first_progress: BTreeMap::new(),
            completion_starts: BTreeMap::new(),
            first_token: Vec::new(),
            retried_requests: BTreeSet::new(),
            count: 0,
            unknown_usage: 0,
            retries: 0,
            exceptions: vec![],
            failed_requests: vec![],
            completed_requests: vec![],
        }
    }
    // A direct call may publish its first output before submit returns. Join
    // by the full request ID regardless of which observation drains first.
    pub fn model_interval(&mut self, request: &ObjectId, start: u64) {
        if let Some(first) = self.first_progress.remove(request) {
            self.first_token.push(first - start);
        } else {
            self.completion_starts.insert(request.clone(), start);
        }
    }
    pub fn drain(&mut self, worker: &Worker, final_drain: bool) {
        let earlier = core::mem::take(&mut self.early);
        let new = self.publications.0.with(core::mem::take);
        let mut unbound = BTreeSet::new();
        for e in earlier.into_iter().chain(new) {
            if e.kind == MODEL_PROGRESS {
                if let Some(start) = self.completion_starts.remove(&e.source) {
                    self.first_token.push(e.time_ns - start);
                } else {
                    self.first_progress.entry(e.source).or_insert(e.time_ns);
                }
                continue;
            }
            let retrying = e.kind == MODEL_RETRY;
            // A transport on another carrier can publish before submit returns
            // its request ID. Keep that request's attempts in wire order until
            // the Harness binds the segment. At shutdown report unmatched ones too.
            if unbound.contains(&e.source) {
                self.early.push(e);
                continue;
            }
            let segment = worker.attempt_segment(&e.source, retrying);
            if segment.is_none() && !final_drain {
                unbound.insert(e.source.clone());
                self.early.push(e);
                continue;
            }
            if let Some(record) = self.record_outcome(e, segment) {
                row(&*worker.serial, record);
            }
        }
    }

    fn record_outcome(
        &mut self,
        e: Publication,
        segment: Option<(Arc<str>, Arc<str>, Arc<str>)>,
    ) -> Option<Json> {
        let attempt = e.attempt;
        let retrying = e.kind == MODEL_RETRY;
        let previous = if retrying {
            self.retried_requests.insert(e.source.clone());
            self.last_retry.insert(e.source.clone(), attempt)
        } else {
            self.last_retry.remove(&e.source)
        };
        let new_attempt = attempt > 0 && previous != Some(attempt);
        if retrying && !new_attempt {
            return None;
        }
        if new_attempt {
            self.count += 1;
            self.retries += usize::from(attempt > 1);
            self.unknown_usage += usize::from(e.input.is_none() || e.output.is_none());
        }
        if e.kind == MODEL_FAILED {
            self.retried_requests.remove(&e.source);
        }
        // Ordinary successes share a compact list in the summary. Keep the normal
        // measured path free of per-request serial output.
        if e.kind == MODEL_COMPLETED {
            self.completed_requests.push(e.source.to_string());
            if attempt == 1 && new_attempt {
                return None;
            }
        }
        let mut record = json!({"kind":"model-attempt","request":e.source.to_string(),
            "attempt":attempt,"retry":new_attempt && attempt>1,"outcome":e.kind,"input_tokens":e.input,
            "output_tokens":e.output,"cached_input_tokens":e.cached,
            "terminal":!retrying,"counts_as_attempt":new_attempt,
            "segment":segment.map(|(instance,turn,id)|
                json!({"instance":&*instance,"turn_id":&*turn,"segment_id":&*id}))});
        record["time_ns"] = e.time_ns.into();
        if let Some(size) = e.request_bytes_expected {
            record["request_bytes_expected"] = size.into();
        }
        if let Some(size) = e.response_bytes_read {
            record["response_bytes_read"] = size.into();
        }
        if let Some(reused) = e.connection_reused {
            record["connection_reused"] = reused.into();
        }
        if let Some(phase) = e.phase {
            record["phase"] = phase.into();
        }
        if let Some(reason) = e.failure_reason {
            record["failure_reason"] = reason.into();
        }
        if let Some(reason) = e.retry_reason {
            record["retry_reason"] = reason.into();
        }
        if let Some(bytes) = e.request_bytes_written {
            record["request_bytes_written"] = bytes.into();
        }
        if let Some(sent) = e.request_sent {
            record["request_sent"] = sent.into();
        }
        if new_attempt {
            self.exceptions.push(record.clone());
        }
        if e.kind == MODEL_FAILED {
            self.failed_requests.push(record.clone());
        }
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_event::Attribute;

    #[test]
    fn logical_terminals_and_wire_attempts_are_accounted_independently() {
        let mut attempts = Attempts::new(Arc::new(ModelPublications::new()));
        let outcome = |id, kind, attempt, phase: &str, reason: &str, written| Publication {
            source: ObjectId {
                kind: "model-request".into(),
                random: id,
            },
            kind,
            attempt,
            time_ns: 1,
            cached: None,
            input: (kind == MODEL_COMPLETED).then_some(4),
            output: (kind == MODEL_COMPLETED).then_some(2),
            retry_reason: (kind == MODEL_RETRY).then(|| reason.into()),
            failure_reason: (kind == MODEL_FAILED).then(|| reason.into()),
            phase: Some(phase.into()),
            request_bytes_written: written,
            request_sent: written.map(|_| false),
            request_bytes_expected: written.map(|_| 32),
            response_bytes_read: written.map(|_| 0),
            connection_reused: written.map(|_| true),
        };
        for e in [
            outcome(1, MODEL_FAILED, 0, "queued", "deadline", None),
            outcome(2, MODEL_RETRY, 1, "in_flight", "reset", Some(12)),
            outcome(3, MODEL_RETRY, 1, "in_flight", "reset", Some(16)),
            outcome(4, MODEL_COMPLETED, 1, "in_flight", "", None),
            outcome(2, MODEL_FAILED, 1, "backoff", "deadline", None),
            outcome(3, MODEL_FAILED, 2, "in_flight", "closed", Some(7)),
            outcome(5, MODEL_RETRY, 1, "in_flight", "closed", Some(0)),
            outcome(5, MODEL_COMPLETED, 2, "in_flight", "", None),
        ] {
            attempts.record_outcome(e, None);
        }
        assert_eq!(
            (attempts.count, attempts.retries, attempts.unknown_usage),
            (6, 2, 4)
        );
        assert_eq!(attempts.completed_requests.len(), 2);
        assert_eq!(attempts.failed_requests.len(), 3);
        let failure = &attempts.failed_requests[2];
        assert_eq!(failure["time_ns"], 1);
        assert_eq!(failure["request_bytes_expected"], 32);
        assert_eq!(failure["request_bytes_written"], 7);
        assert_eq!(failure["response_bytes_read"], 0);
        assert_eq!(failure["connection_reused"], true);
        assert!(attempts.failed_requests[1].get("connection_reused").is_none());
        for (e, phase) in attempts
            .failed_requests
            .iter()
            .take(2)
            .zip(["queued", "backoff"])
        {
            assert_eq!(e["terminal"], true);
            assert_eq!(e["counts_as_attempt"], false);
            assert_eq!(e["phase"], phase);
            assert_eq!(e["failure_reason"], "deadline");
            assert!(e.get("request_bytes_written").is_none());
            assert!(e.get("request_sent").is_none());
        }
        let closed = &attempts.failed_requests[2];
        assert_eq!(closed["failure_reason"], "closed");
        assert_eq!(closed["request_bytes_written"], 7);
        assert_eq!(closed["counts_as_attempt"], true);
        assert!(
            attempts
                .exceptions
                .iter()
                .all(|e| e["counts_as_attempt"] == true)
        );
        let mut ids: BTreeSet<_> = attempts
            .completed_requests
            .iter()
            .map(|id| id.as_str())
            .collect();
        for failure in &attempts.failed_requests {
            assert!(ids.insert(failure["request"].as_str().unwrap()));
        }
        assert_eq!(ids.len(), 5);
    }

    #[test]
    fn retains_bursts_and_only_the_first_committed_chunk() {
        let events = ModelPublications::new();
        let mut event = Event {
            id: ObjectId {
                kind: "event".into(),
                random: 1,
            },
            kind: MODEL_PROGRESS.into(),
            source: ObjectId {
                kind: "model.request".into(),
                random: 0,
            },
            related: vec![],
            time_ns: 0,
            cause: None,
            attributes: vec![
                Attribute {
                    name: "chunk".into(),
                    value: Value::U64(1),
                },
                Attribute {
                    name: "attempt".into(),
                    value: Value::U64(1),
                },
            ],
            content: Value::Unit,
        };
        for request in 0..512 {
            event.source.random = request;
            event.kind = MODEL_PROGRESS.into();
            event.attributes[0].value = Value::U64(1);
            events.record(&event);
            event.attributes[0].value = Value::U64(2);
            events.record(&event);
            event.kind = MODEL_COMPLETED.into();
            events.record(&event);
        }
        let batch = events.0.with(core::mem::take);
        assert_eq!(batch.len(), 1024);
        for (request, pair) in batch.chunks_exact(2).enumerate() {
            assert_eq!(pair[0].source.random, request as u128);
            assert_eq!(pair[1].source, pair[0].source);
            assert_eq!(
                (pair[0].kind, pair[1].kind),
                (MODEL_PROGRESS, MODEL_COMPLETED)
            );
            assert!(pair[1].retry_reason.is_none());
            assert_eq!(pair[1].request_bytes_written, None);
        }
        event.kind = MODEL_RETRY.into();
        event.attributes.extend([
            Attribute {
                name: "retry_reason".into(),
                value: Value::Text("reset".into()),
            },
            Attribute {
                name: "request_bytes_written".into(),
                value: Value::U64(11),
            },
        ]);
        events.record(&event);
        let retries = events.0.with(core::mem::take);
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].retry_reason.as_deref(), Some("reset"));
        assert_eq!(retries[0].request_bytes_written, Some(11));
        event.kind = MODEL_FAILED.into();
        event.attributes.extend([
            Attribute {
                name: "phase".into(),
                value: Value::Text("in_flight".into()),
            },
            Attribute {
                name: "failure_reason".into(),
                value: Value::Text("reset".into()),
            },
        ]);
        events.record(&event);
        let failures = events.0.with(core::mem::take);
        assert_eq!(failures[0].phase.as_deref(), Some("in_flight"));
        assert_eq!(failures[0].failure_reason.as_deref(), Some("reset"));
        assert_eq!(failures[0].request_bytes_written, Some(11));
    }
}
