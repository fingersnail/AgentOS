//! One FIFO and a bounded set of nonblocking streams per provider.
//! Queue and accounting locks are released before calling services.
use crate::{
    prompt,
    usage::{Accounts, UsageOwners},
};
mod observation;
mod readiness;
use agent_base::sha256::{Digest, Sha256};
use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_activity::{Activities, State as ActivityState, WaitCondition};
use iface_context::{Contexts, Part};
use iface_event::{Attribute, Candidate, Cause, Event, Events};
use iface_kernel::{CallContext, Value};
use iface_measure::{FixedRecord, Measurements, TraceId};
use iface_model::*;
use iface_object::ObjectId;
use iface_platform::{Clock, Entropy, Locked};
use readiness::{Ready, Ticket};

pub struct Services {
    pub activities: Arc<dyn Activities>,
    pub provider: Arc<dyn Provider>,
    pub contexts: Arc<dyn Contexts>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub events: Arc<dyn Events>,
    pub candidates: Arc<dyn Fn(Vec<Candidate>) + Send + Sync>,
    pub measurements: Option<Arc<dyn Measurements>>,
    pub current_cpu: fn() -> u32,
}
#[derive(Clone, Copy)]
pub struct Policy {
    pub timeout_ns: u64,
    pub capacity: usize,
    pub in_flight: usize,
    pub requests_per_minute: u64,
    pub tokens_per_minute: u64,
    pub idle_limit: usize,
    pub idle_ns: u64,
    pub min_interval_ns: u64,
    pub max_retries: u32,
    pub backoff_ns: u64,
}
impl Policy {
    fn parallel(&self) -> bool {
        self.requests_per_minute == 0 && self.tokens_per_minute == 0 && self.min_interval_ns == 0
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            timeout_ns: 120_000_000_000,
            capacity: 16_384,
            in_flight: 16,
            requests_per_minute: 0,
            tokens_per_minute: 0,
            idle_limit: 16,
            idle_ns: 30_000_000_000,
            min_interval_ns: 0,
            max_retries: 3,
            backoff_ns: 100_000_000,
        }
    }
}
// Queued requests own their input. Receive state is allocated on dispatch.
struct Queued {
    restart_text: bool,
    source_cpu: u32,
    trace_activity: Option<TraceId>,
    interval: Option<Arc<iface_model::RequestInterval>>,
    sources: Vec<Arc<iface_context::PinnedSnapshot>>,
    sequence: u64,
    id: ObjectId,
    request: Request,
    attempt: u32,
    earliest: u64,
    deadline: u64,
    output_open: bool,
}
struct Job {
    phase: &'static str,
    permit: bool,
    queued: Queued,
    stream: Option<Box<dyn ProviderStream>>,
    observation: Option<Arc<observation::RequestObserver>>,
    progress_counter: Option<Arc<dyn iface_event::UnobservedPublications>>,
    prepare_error: Option<ModelError>,
    appended: u64,
    chunks: Vec<Chunk>,
}

// Each request has one event for a given kind, attempt and chunk position.
// Both individual publications and counted chunks use the wire identity.
fn event_number(request: u128, attempt: u32, kind: &str, ordinal: u64) -> u128 {
    let digest = Sha256::new()
        .chain_update(b"model-event-v0")
        .chain_update(request.to_le_bytes())
        .chain_update(attempt.to_le_bytes())
        .chain_update(ordinal.to_le_bytes())
        .chain_update(kind.as_bytes())
        .finalize();
    u128::from_le_bytes(digest[..16].try_into().unwrap())
}

#[test]
fn progress_trace_uses_the_existing_per_chunk_wire_identity() {
    let request = 0x70123456789abcdef0;
    assert_eq!(
        [1, 2, 3].map(|n| event_number(request, 2, MODEL_PROGRESS, n)),
        [
            0x2b3d87f9af04b84165af9d5f4f38339f,
            0x9cdf1d4ce109a9e6be0c18fe84055d41,
            0x87f874f2331f54a4a67832b81b39e463,
        ]
    );
}
impl Queued {
    fn dispatch(self) -> Job {
        Job {
            phase: if self.attempt == 0 {
                "queued"
            } else {
                "backoff"
            },
            permit: false,
            chunks: Vec::new(),
            queued: self,
            stream: None,
            observation: None,
            progress_counter: None,
            prepare_error: None,
            appended: 0,
        }
    }
}
impl core::ops::Deref for Job {
    type Target = Queued;
    fn deref(&self) -> &Queued {
        &self.queued
    }
}
impl core::ops::DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Queued {
        &mut self.queued
    }
}

struct OwnerSignal {
    owner: ObjectId,
    delivered: bool,
}
#[derive(Default)]
pub struct State {
    queue: VecDeque<Queued>,
    cancelled_queue: VecDeque<Queued>,
    active: VecDeque<Job>,
    waiting: BTreeMap<ObjectId, (u64, Job)>,
    timers: BTreeSet<(u64, ObjectId)>,
    // A carrier removes its job while polling, so the deque length is not the wire limit.
    in_flight: usize,
    flushing: bool,
    known: BTreeSet<ObjectId>,
    cancelled: BTreeSet<ObjectId>,
    results: BTreeMap<ObjectId, (CallContext, Outcome)>,
    next_start: u64,
    next_sequence: u64,
    token_window: VecDeque<(u64, u64)>,
    window_tokens: u128,
    outbox: VecDeque<Event>,
    signals: BTreeMap<ObjectId, OwnerSignal>,
    signal_cursor: Option<ObjectId>,
    undelivered: usize,
    last_owner_check: u64,
}
impl State {
    fn owner_sweep_deadline(&self) -> Option<u64> {
        if self.undelivered != 0 || self.signals.is_empty() {
            return None;
        }
        let interval = (1_000_000_000 / self.signals.len() as u64).max(1);
        Some(self.last_owner_check.saturating_add(interval))
    }
    fn forget_signal(&mut self, id: &ObjectId) {
        if self
            .signals
            .remove(id)
            .is_some_and(|signal| !signal.delivered)
        {
            self.undelivered -= 1;
        }
    }
    fn take_waiting(&mut self, id: &ObjectId) -> Option<Job> {
        let (at, job) = self.waiting.remove(id)?;
        self.timers.remove(&(at, id.clone()));
        Some(job)
    }
    fn resume(&mut self, id: &ObjectId) {
        if let Some(job) = self.take_waiting(id) {
            self.active.push_back(job);
        }
    }
    fn release(&mut self, job: &mut Job) {
        if core::mem::take(&mut job.permit) {
            self.in_flight -= 1;
        }
    }
    fn admit(&mut self, id: &ObjectId) -> Result<(), ModelError> {
        if self.results.contains_key(id) || !self.known.insert(id.clone()) {
            return Err(ModelError::Event);
        }
        Ok(())
    }
}
type EarlyResult = dyn Fn(&ObjectId, &ObjectId) -> bool + Send + Sync;

pub struct Scheduler<L> {
    services: Services,
    policy: Policy,
    state: L,
    usage: Arc<Accounts>,
    polling: AtomicBool,
    work_width: AtomicUsize,
    next_timer: AtomicU64,
    timer_changed: Option<fn()>,
    ready: Arc<Ready>,
    profile_calls: bool,
    counters: Arc<Counters>,
    reuse_connections: bool,
    notify: Option<fn()>,
    publication: Option<Arc<dyn Fn(&Event) + Send + Sync>>,
    early_result: Option<Arc<EarlyResult>>,
}

struct Counters {
    clock: Arc<dyn Clock>,
    cooldown: AtomicU64,
    wire_spacing: AtomicU64,
    awaiting_head: AtomicBool,
    idle_limits: iface_http::IdleLimits,
    next_expiry: AtomicU64,
    timing: Option<fn(&'static str, u64, u64)>,
    connections: AtomicU64,
    request_connections: AtomicU64,
    handshakes: AtomicU64,
    requests: AtomicU64,
    cached: AtomicU64,
}
impl ExchangeObserver for Counters {
    fn idle_limits(&self) -> Option<iface_http::IdleLimits> {
        Some(self.idle_limits)
    }
    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }
    fn idle_until(&self, deadline: u64) {
        self.next_expiry.fetch_min(deadline, Ordering::Release);
    }
    fn may_send(&self) -> bool {
        if self.awaiting_head.load(Ordering::Acquire) {
            return false;
        }
        let until = self.cooldown.load(Ordering::Acquire);
        if until == 0 {
            return true;
        }
        if self.clock.now_ns() < until {
            return false;
        }
        let _ = self
            .cooldown
            .compare_exchange(until, 0, Ordering::AcqRel, Ordering::Acquire);
        self.cooldown.load(Ordering::Acquire) == 0
    }
    fn timing(&self, phase: &'static str, a: u64, b: u64) {
        if let Some(record) = self.timing {
            record(phase, a, b);
        }
    }
    fn connected(&self) {
        self.timing("http.connected", 0, 0);
        self.connections.fetch_add(1, Ordering::Relaxed);
    }
    fn tls_established(&self) {
        self.timing("http.secure", 0, 0);
        self.handshakes.fetch_add(1, Ordering::Relaxed);
    }
    fn request_sent(&self, first: bool) {
        let interval = self.wire_spacing.load(Ordering::Relaxed);
        if interval != 0 {
            self.awaiting_head.store(true, Ordering::Release);
        }
        self.timing("http.sent", u64::from(first), 0);
        if first {
            self.request_connections.fetch_add(1, Ordering::Relaxed);
        }
        self.requests.fetch_add(1, Ordering::Relaxed);
    }
    fn response_started(&self) {
        let interval = self.wire_spacing.load(Ordering::Relaxed);
        if interval != 0 {
            // Receiving the head proves the preceding request reached the
            // origin. Pacing from TCP write alone can compress remote arrivals.
            self.cooldown.fetch_max(
                self.clock.now_ns().saturating_add(interval),
                Ordering::Release,
            );
            self.awaiting_head.store(false, Ordering::Release);
        }
    }
}
impl<L> Scheduler<L> {
    pub fn new(services: Services, policy: Policy, state: L) -> Self {
        Self::observed(services, policy, state, None)
    }
    pub fn observed(
        services: Services,
        policy: Policy,
        state: L,
        timing: Option<fn(&'static str, u64, u64)>,
    ) -> Self {
        let clock = services.clock.clone();
        Self {
            services,
            policy,
            state,
            usage: Arc::default(),
            polling: AtomicBool::new(false),
            work_width: AtomicUsize::new(0),
            next_timer: u64::MAX.into(),
            timer_changed: None,
            ready: Arc::new(Ready::new()),
            profile_calls: false,
            counters: Arc::new(Counters {
                timing,
                clock,
                cooldown: 0.into(),
                wire_spacing: rate_interval(1, policy.requests_per_minute).into(),
                awaiting_head: false.into(),
                idle_limits: iface_http::IdleLimits {
                    count: policy.idle_limit,
                    lifetime_ns: policy.idle_ns,
                },
                next_expiry: u64::MAX.into(),
                connections: 0.into(),
                request_connections: 0.into(),
                handshakes: 0.into(),
                requests: 0.into(),
                cached: 0.into(),
            }),
            reuse_connections: true,
            notify: None,
            publication: None,
            early_result: None,
        }
    }
    pub(crate) fn with_usage_owners(mut self, owners: Option<&UsageOwners>) -> Self {
        if let Some(owners) = owners {
            self.usage = owners.accounts();
        }
        self
    }
    /// Attach transport timestamps to request IDs without changing their shared connection pool.
    pub fn profile_calls(mut self, enabled: bool) -> Self {
        self.profile_calls = enabled;
        self
    }
    /// Disable transport reuse while preserving admission, rate limits and readiness waits.
    pub fn without_connection_pool(mut self) -> Self {
        self.reuse_connections = false;
        self
    }
    /// Schedule bounded carrier work after admitting a request, outside the queue lock.
    pub fn on_admission(mut self, notify: fn()) -> Self {
        self.notify = Some(notify);
        self
    }
    /// Wake the timer service when the earliest scheduler deadline changes.
    pub fn on_timer_change(mut self, notify: fn()) -> Self {
        self.timer_changed = Some(notify);
        self
    }
    /// Deliver a result that arrived before the owner registered its model wait.
    /// Returning true means the activation mailbox retained that exact completion.
    pub fn on_early_result(mut self, deliver: Arc<EarlyResult>) -> Self {
        self.early_result = Some(deliver);
        self
    }
    /// Observe a committed model event once, including events retried from the outbox.
    pub fn on_publication(mut self, observe: Arc<dyn Fn(&Event) + Send + Sync>) -> Self {
        self.publication = Some(observe);
        self
    }
    fn id(&self, kind: &str) -> Result<ObjectId, ModelError> {
        ObjectId::generate(kind, self.services.entropy.as_ref()).map_err(|_| ModelError::Event)
    }
}
fn attr(name: &str, value: u64) -> Attribute {
    Attribute {
        name: name.into(),
        value: Value::U64(value),
    }
}
const MINUTE_NS: u64 = 60_000_000_000;
fn rate_interval(units: u64, per_minute: u64) -> u64 {
    if per_minute == 0 {
        return 0;
    }
    let ns = (u128::from(units) * u128::from(MINUTE_NS)).div_ceil(u128::from(per_minute));
    ns.min(u128::from(u64::MAX)) as u64
}
impl<L: Locked<State>> Scheduler<L> {
    // Publish the count under the same lock as the queue transition. An IRQ
    // can then check for work without contending with a submitting carrier.
    fn change_work<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let (result, changed) = self.state.with(|s| {
            let result = change(s);
            let mut next_timer = s.timers.first().map_or(u64::MAX, |(at, _)| *at);
            let slots = if self.policy.tokens_per_minute == 0 {
                self.policy.in_flight.max(1)
            } else {
                1
            };
            let mut width = s.active.len() + s.cancelled_queue.len();
            if let Some(front) = s.queue.front() {
                next_timer = next_timer.min(front.deadline);
                let free = slots.saturating_sub(s.in_flight);
                if free != 0 {
                    let now = self.services.clock.now_ns();
                    let mut admission = s.next_start;
                    if front.earliest > now {
                        admission =
                            admission.max(s.queue.iter().map(|q| q.earliest).min().unwrap());
                    }
                    let tpm = self.policy.tokens_per_minute;
                    if tpm != 0
                        && s.window_tokens >= u128::from(tpm)
                        && let Some((at, _)) = s.token_window.front()
                    {
                        admission = admission.max(at.saturating_add(MINUTE_NS));
                    }
                    if admission <= now {
                        width += free.min(s.queue.len());
                    } else {
                        next_timer = next_timer.min(admission);
                    }
                }
            }
            // An early completion needs another chance as soon as its owner waits.
            // Once all wakes have landed, only cancelled-owner reclamation remains.
            // Visit one owner per timer, spreading an idle sweep over one second.
            if let Some(at) = s.owner_sweep_deadline() {
                next_timer = next_timer.min(at);
            }
            let maintenance = s.undelivered != 0 || !s.outbox.is_empty();
            let changed = self.next_timer.load(Ordering::Relaxed) != next_timer;
            self.next_timer.store(next_timer, Ordering::Release);
            self.work_width.store(
                width
                    .min(if self.policy.parallel() { slots } else { 1 })
                    .max(usize::from(maintenance)),
                Ordering::Release,
            );
            (result, changed)
        });
        if changed && let Some(notify) = self.timer_changed {
            notify();
        }
        result
    }
    // Retain an early completion until the activity has installed its wait.
    // A requester consumes its result once; progress never wakes a model wait.
    fn signal_owner(&self, id: ObjectId, owner: ObjectId, completing: bool) {
        let activity = self.services.activities.get_shared(&owner);
        let ended = activity
            .as_ref()
            .is_ok_and(|a| matches!(a.state, ActivityState::Ended(_)));
        let wait = WaitCondition::Model(id.clone());
        let waiting = activity
            .as_ref()
            .is_ok_and(|a| a.state == ActivityState::Waiting(wait.clone()));
        let woken = waiting && self.services.activities.signal(&wait).contains(&owner);
        let mailed = completing
            && !waiting
            && activity.is_ok()
            && !ended
            && self.early_result.as_ref().is_some_and(|deliver| {
                self.state.with(|s| s.results.contains_key(&id)) && deliver(&owner, &id)
            });
        if woken || mailed {
            self.counters
                .timing("model.woken", id.random as u64, owner.random as u64);
        }
        if activity.is_err() || ended || woken || mailed {
            self.change_work(|s| {
                if ended {
                    s.results.remove(&id);
                }
                if activity.is_err() || !s.results.contains_key(&id) {
                    s.forget_signal(&id);
                } else if (woken || mailed)
                    && let Some(signal) = s.signals.get_mut(&id)
                    && !signal.delivered
                {
                    signal.delivered = true;
                    s.undelivered -= 1;
                }
            });
        }
    }
    fn select_owner(&self, s: &mut State, at_capacity: bool) -> Option<(ObjectId, ObjectId)> {
        use core::ops::Bound::{Excluded, Unbounded};
        if s.signals.is_empty() {
            return None;
        }
        let now = self.services.clock.now_ns();
        if !at_capacity && s.owner_sweep_deadline().is_some_and(|at| now < at) {
            return None;
        }
        let (id, signal) = s.signal_cursor.as_ref()
            .and_then(|last| s.signals.range((Excluded(last), Unbounded)).next())
            .or_else(|| s.signals.first_key_value())?;
        s.signal_cursor = Some(id.clone());
        s.last_owner_check = now;
        Some((id.clone(), signal.owner.clone()))
    }
    fn emit(&self, job: &Job, kind: &str, content: Value, mut attributes: Vec<Attribute>) {
        attributes.push(attr("attempt", u64::from(job.attempt)));
        let caller = &job.request.caller;
        let id = ObjectId {
            kind: "event".into(),
            random: event_number(job.id.random, job.attempt, kind, job.appended),
        };
        let event = Event {
            id,
            kind: kind.into(),
            source: job.id.clone(),
            related: vec![
                caller.agent.clone(),
                caller.activity.clone(),
                job.request.context.context.clone(),
            ],
            time_ns: self.services.clock.now_ns(),
            cause: Some(Cause::Activity(caller.activity.clone())),
            attributes,
            content,
        };
        if matches!(kind, MODEL_COMPLETED | MODEL_FAILED)
            && let Some(interval) = &job.interval
        {
            interval.terminal(event.time_ns);
        }
        if matches!(kind, MODEL_PROGRESS | MODEL_COMPLETED | MODEL_FAILED)
            && self.state.with(|s| !s.flushing && s.outbox.is_empty())
            && self.publish_event(&event).is_ok()
        {
            return;
        }
        self.change_work(|s| s.outbox.push_back(event));
    }
    fn publish_event(&self, event: &Event) -> Result<(), ModelError> {
        let begin = self.profile_calls.then(|| self.services.clock.now_ns());
        let candidates = self
            .services
            .events
            .publish(event.clone())
            .map_err(|_| ModelError::Event)?;
        if let Some(observe) = &self.publication {
            observe(event);
        }
        if !candidates.is_empty() {
            (self.services.candidates)(candidates);
        }
        if let Some(begin) = begin {
            self.counters.timing(
                "call.event_ns",
                event.source.random as u64,
                self.services.clock.now_ns().saturating_sub(begin),
            );
        }
        match event.kind.as_str() {
            MODEL_PROGRESS => {
                self.counters
                    .timing("model.published", event.source.random as u64, event.time_ns)
            }
            MODEL_COMPLETED => {
                self.counters
                    .timing("model.completed", event.source.random as u64, event.time_ns)
            }
            MODEL_FAILED => {
                self.counters
                    .timing("model.failed", event.source.random as u64, event.time_ns)
            }
            _ => {}
        }
        Ok(())
    }
    fn flush_event(&self) -> Result<bool, ModelError> {
        let event = self.change_work(|s| {
            if s.flushing {
                return None;
            }
            let event = s.outbox.pop_front()?;
            s.flushing = true;
            Some(event)
        });
        let Some(event) = event else { return Ok(false) };
        let result = self.publish_event(&event);
        self.change_work(|s| {
            if result.is_err() {
                s.outbox.push_front(event);
            }
            s.flushing = false;
        });
        result.map(|_| true)
    }
    fn select(&self, now: u64, new_only: bool) -> Option<(Job, bool)> {
        // A refill starts new work only. Leave device wakes in FIFO order for
        // the carrier that can actually read the corresponding stream.
        let woken = if new_only { None } else { self.ready.pop() };
        self.change_work(|s| {
            if let Some((at, id)) = s.timers.first().cloned()
                && at <= now
            {
                s.resume(&id);
            }
            if let Some(job) = woken.and_then(|id| s.take_waiting(&id)) {
                let cancelled = s.cancelled.contains(&job.id);
                return Some((job, cancelled));
            }
            if let Some(job) = s.cancelled_queue.pop_front() {
                return Some((job.dispatch(), true));
            }
            let tpm = self.policy.tokens_per_minute;
            while s
                .token_window
                .front()
                .is_some_and(|(at, _)| now.saturating_sub(*at) >= MINUTE_NS)
            {
                s.window_tokens -= u128::from(s.token_window.pop_front().unwrap().1);
            }
            // Usage is learned at EOF. One token-metered stream at a time
            // prevents other streams from spending the same remaining budget.
            let slots = if tpm == 0 {
                self.policy.in_flight.max(1)
            } else {
                1
            };
            let next = match s.queue.front() {
                Some(front) if front.deadline <= now => Some(0),
                Some(_)
                    if s.in_flight < slots
                        && (tpm == 0 || s.window_tokens < u128::from(tpm))
                        && now >= s.next_start =>
                {
                    // A disconnected request backs off independently. A 429
                    // instead holds the entire source behind next_start.
                    s.queue
                        .iter()
                        .position(|q| q.earliest <= now || q.deadline <= now)
                }
                _ => None,
            };
            if let Some(index) = next {
                let next = s.queue.remove(index)?;
                if next.deadline > now {
                    let spacing = rate_interval(1, self.policy.requests_per_minute)
                        .max(self.policy.min_interval_ns);
                    s.next_start = s.next_start.max(now.saturating_add(spacing));
                }
                let cancelled = s.cancelled.contains(&next.id);
                let mut job = next.dispatch();
                if job.deadline > now && !cancelled {
                    job.permit = true;
                    s.in_flight += 1;
                }
                return Some((job, cancelled));
            }
            if !new_only && let Some(job) = s.active.pop_front() {
                let cancelled = s.cancelled.contains(&job.id);
                return Some((job, cancelled));
            }
            None
        })
    }
    fn storage<T, E>(
        &self,
        id: &ObjectId,
        op: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, ModelError> {
        let begin = self.profile_calls.then(|| self.services.clock.now_ns());
        let result = op().map_err(|_| ModelError::Context);
        if let Some(begin) = begin {
            self.counters.timing(
                "call.store_ns",
                id.random as u64,
                self.services.clock.now_ns().saturating_sub(begin),
            );
        }
        result
    }
    fn count_unobserved(&self, job: &mut Job, count: usize) -> Result<bool, ModelError> {
        let end = job
            .appended
            .checked_add(count as u64)
            .ok_or(ModelError::Context)?;
        // All chunks in this group became visible at the same context append.
        // The event index linearizes the whole count against new subscribers.
        let Some(counter) = &job.progress_counter else {
            return Ok(false);
        };
        let mut numbers = (job.appended..end)
            .map(|previous| event_number(job.id.random, job.attempt, MODEL_PROGRESS, previous + 1));
        if !counter.count_events(count, &job.request.caller.activity, &mut numbers) {
            return Ok(false);
        }
        if let Some(mark) = self.counters.timing {
            let now = self.services.clock.now_ns();
            for ordinal in job.appended + 1..=end {
                mark("model.appended", job.id.random as u64, ordinal);
                mark("model.published", job.id.random as u64, now);
            }
        }
        job.appended = end;
        Ok(true)
    }

    fn progress(
        &self,
        job: &mut Job,
        content: impl FnOnce() -> Result<Value, ModelError>,
    ) -> Result<(), ModelError> {
        if self.count_unobserved(job, 1)? {
            return Ok(());
        }
        let content = content()?;
        job.appended = job.appended.checked_add(1).ok_or(ModelError::Context)?;
        self.counters
            .timing("model.appended", job.id.random as u64, job.appended);
        self.emit(
            job,
            MODEL_PROGRESS,
            content,
            vec![attr("chunk", job.appended)],
        );
        Ok(())
    }
    fn rollback(&self, job: &mut Job) -> Result<(), ModelError> {
        if job.output_open {
            self.services
                .contexts
                .rollback_output(&job.request.context.context, &job.id)
                .map_err(|_| ModelError::Context)?;
        }
        job.appended = 0;
        Ok(())
    }
    fn close_output(&self, job: &mut Job) -> Result<(), ModelError> {
        if job.output_open {
            self.storage(&job.id, || {
                self.services
                    .contexts
                    .commit_output(&job.request.context.context, &job.id)
            })?;
            self.counters
                .timing("call.committed", job.id.random as u64, 0);
            job.output_open = false;
        }
        Ok(())
    }
    fn open_output(&self, job: &mut Job) -> Result<(), ModelError> {
        if !job.output_open {
            self.counters
                .timing("model.output_begin", job.id.random as u64, 0);
            self.storage(&job.id, || {
                self.services
                    .contexts
                    .begin_output(&job.request.context.context, &job.id)
            })?;
            job.output_open = true;
            if self.publication.is_none() {
                let caller = &job.request.caller;
                job.progress_counter = self.services.events.unobserved_publications_for(
                    MODEL_PROGRESS,
                    &job.id,
                    &[
                        caller.agent.clone(),
                        caller.activity.clone(),
                        job.request.context.context.clone(),
                    ],
                );
            }
            self.counters
                .timing("model.output_ready", job.id.random as u64, 0);
        }
        Ok(())
    }
    fn start_stream(&self, job: &mut Job) -> Result<(), ModelError> {
        self.counters.timing(
            "model.selected",
            job.id.random as u64,
            u64::from(job.attempt),
        );
        let provider = &self.services.provider;
        job.phase = "preparing";
        let lazy = provider.sends_on_poll();
        if !lazy {
            self.open_output(job)?;
        }
        job.phase = "in_flight";
        job.attempt = job.attempt.saturating_add(1);
        if let Some(measure) = &self.services.measurements
            && measure.enabled()
        {
            measure.record_fixed(FixedRecord {
                time_ns: self.services.clock.now_ns(),
                cpu: job.source_cpu,
                kind: "model.request",
                object: Some(TraceId { kind: "model-request", random: job.id.random }),
                activity: job.trace_activity,
                cause: None,
                value: u64::from(job.attempt),
            });
        }
        let observer = Arc::new(observation::RequestObserver::new(
            self.profile_calls.then_some(job.id.random as u64),
            job.interval.clone(),
            self.counters.clone(),
        ));
        job.observation = Some(observer.clone());
        let options = ProviderOptions {
            transport: iface_http::ExchangeOptions {
                observer: Some(observer),
                fresh_connection: !self.reuse_connections,
            },
            sources: Some(&job.sources),
        };
        job.stream = Some(provider.start(&job.request, options)?);
        Ok(())
    }
    fn drive(&self, job: &mut Job) -> Result<(bool, Option<Finished>), ModelError> {
        if let Some(error) = job.prepare_error.take() {
            return Err(error);
        }
        let started = job.stream.is_none();
        if started {
            self.start_stream(job)?;
            if !self.services.provider.sends_on_poll() {
                return Ok((true, None));
            }
        }
        self.open_output(job)?;
        let stream = job.stream.as_mut().unwrap();
        let chunk = stream.poll()?;
        // Token-metered exchanges settle actual usage before reopening admission.
        if matches!(&chunk, Some(Chunk::Finished(_))) && self.policy.tokens_per_minute == 0 {
            self.change_work(|s| s.release(job));
        }
        match chunk {
            None => Ok((false, None)),
            Some(Chunk::Text(text)) => {
                let tail = job.stream.as_mut().unwrap().take_decoded_text();
                self.counters
                    .timing("model.text_read", job.id.random as u64, job.appended + 1);
                self.counters.timing(
                    "model.text_batch",
                    job.id.random as u64,
                    1 + tail.len() as u64,
                );
                let mut joined =
                    String::with_capacity(text.len() + tail.iter().map(String::len).sum::<usize>());
                joined.push_str(&text);
                for part in &tail {
                    joined.push_str(part);
                }
                self.storage(&job.id, || {
                    self.services.contexts.append_output(
                        &job.request.context.context,
                        &job.id,
                        Part::Text(joined),
                    )
                })?;
                let unobserved = self.count_unobserved(job, 1 + tail.len())?;
                let parts = core::iter::once(text).chain(tail);
                if unobserved {
                    job.chunks.extend(parts.map(Chunk::Text));
                } else {
                    for part in parts {
                        job.chunks.push(Chunk::Text(part.clone()));
                        self.progress(job, || Ok(Value::Text(part)))?;
                    }
                }
                Ok((true, None))
            }
            Some(chunk @ (Chunk::Tool { .. } | Chunk::InvalidTool { .. })) => {
                let (id, name, arguments) = match &chunk {
                    Chunk::Tool { id, call } => (
                        id,
                        &call.name,
                        Cow::Owned(prompt::tool_arguments(call, &job.request.tools)?),
                    ),
                    Chunk::InvalidTool {
                        id,
                        name,
                        arguments,
                    } => (id, name, Cow::Borrowed(arguments.as_str())),
                    _ => unreachable!(),
                };
                let encode = || prompt::encode_tool_call(id, name, &arguments);
                let bytes = encode()?;
                self.storage(&job.id, || {
                    self.services.contexts.append_output(
                        &job.request.context.context,
                        &job.id,
                        Part::Bytes(bytes),
                    )
                })?;
                // A subscription can arrive during append. Only encode its event
                // after the publication count has been checked against the index.
                self.progress(job, || encode().map(Value::Bytes))?;
                job.chunks.push(chunk);
                Ok((true, None))
            }
            Some(Chunk::Finished(u)) => {
                job.chunks.push(Chunk::Finished(u));
                self.counters
                    .cached
                    .fetch_add(u.cached_input_tokens, Ordering::Relaxed);
                Ok((true, Some(u)))
            }
        }
    }
    fn finish_result(&self, job: &mut Job, error: Option<ModelError>, usage: Option<Usage>) {
        let chunks = core::mem::take(&mut job.chunks);
        let outcome = error.map_or(Ok(chunks), Err);
        if let Some(u) = usage {
            self.usage.record(&job.request.caller.agent, u);
        }
        let tpm = self.policy.tokens_per_minute;
        let now = if tpm != 0 {
            self.services.clock.now_ns()
        } else {
            0
        };
        self.change_work(|s| {
            s.release(job);
            s.cancelled.remove(&job.id);
            s.known.remove(&job.id);
            s.results.insert(job.id.clone(), (job.request.caller.clone(), outcome));
            if let Some(u) = usage && tpm != 0 {
                let tokens = u.input_tokens.saturating_add(u.output_tokens);
                if tokens != 0 {
                    s.token_window.push_back((now, tokens));
                    s.window_tokens += u128::from(tokens);
                    s.next_start = s
                        .next_start
                        .max(now.saturating_add(rate_interval(tokens, tpm)));
                }
            }
        });
        self.counters.timing("model.result_ready", job.id.random as u64, 0);
    }
    fn notify_owner(&self, job: &Job) {
        self.change_work(|s| {
            let first = s.signals.is_empty();
            if s.results.contains_key(&job.id)
                && let alloc::collections::btree_map::Entry::Vacant(entry) =
                    s.signals.entry(job.id.clone())
            {
                entry.insert(OwnerSignal {
                    owner: job.request.caller.activity.clone(),
                    delivered: false,
                });
                s.undelivered += 1;
                if first {
                    s.last_owner_check = self.services.clock.now_ns();
                }
            }
        });
        self.signal_owner(job.id.clone(), job.request.caller.activity.clone(), true);
    }
    fn fail(&self, job: &mut Job, error: ModelError) -> Result<bool, ModelError> {
        self.fail_with_usage(job, error, None, false)
    }
    fn fail_with_usage(
        &self,
        job: &mut Job,
        error: ModelError,
        usage: Option<Usage>,
        deadline_expired: bool,
    ) -> Result<bool, ModelError> {
        // Closing a partial HTTP upload records its final local byte count.
        drop(job.stream.take());
        let cleanup = self
            .rollback(job)
            .and_then(|_| self.close_output(job));
        // A local cleanup failure cannot make replaying a sent turn safe.
        let error = if error == ModelError::Transport && job.sent() {
            ModelError::OutcomeUnknown
        } else {
            cleanup.err().unwrap_or(error)
        };
        self.finish_result(job, Some(error.clone()), usage);
        let mut fields = job.failure_fields(&error, "failure_reason", deadline_expired);
        if let Some(usage) = usage {
            fields.extend([
                attr("input_tokens", usage.input_tokens),
                attr("cached_input_tokens", usage.cached_input_tokens),
                attr("output_tokens", usage.output_tokens),
            ]);
        }
        self.emit(job, MODEL_FAILED, Value::Text(format!("{error:?}")), fields);
        self.notify_owner(job);
        Ok(true)
    }
    fn retry(&self, mut job: Job, error: ModelError, now: u64) -> Result<bool, ModelError> {
        // A socket reset, timeout or premature EOF cannot revoke a complete
        // POST. Only standalone, unfinished text streams support speculative
        // restart. A 429 explicitly rejects the request and has its own cooldown.
        if error == ModelError::Transport && job.sent() {
            let partial_text = job.restart_text
                && matches!(job.chunks.last(), Some(Chunk::Text(_)))
                && job.stream.as_ref().is_some_and(|s| s.can_restart_text());
            if !partial_text {
                return self.fail(&mut job, error);
            }
        }
        job.stream = None;
        job.chunks.clear();
        let count = job.appended;
        let backoff = self
            .policy
            .backoff_ns
            .saturating_mul(1u64 << job.attempt.saturating_sub(1).min(31));
        let delay = match error {
            ModelError::RateLimited {
                retry_after_ns: Some(n),
            } => n,
            _ => backoff,
        };
        job.earliest = now.saturating_add(delay);
        if matches!(error, ModelError::RateLimited { .. }) {
            self.counters
                .cooldown
                .fetch_max(job.earliest, Ordering::Release);
            self.state
                .with(|s| s.next_start = s.next_start.max(job.earliest));
        }
        if let Err(e) = self.rollback(&mut job) {
            return self.fail(&mut job, e);
        }
        if job.attempt > self.policy.max_retries {
            return self.fail(&mut job, error);
        }
        let mut attributes = job.failure_fields(&error, "retry_reason", false);
        attributes.extend([
            attr("retry_at_ns", job.earliest),
            attr("retracted_chunks", count),
        ]);
        self.emit(
            &job,
            MODEL_RETRY,
            Value::Text(format!("{error:?}")),
            attributes,
        );
        self.change_work(|s| {
            s.release(&mut job);
            let i = s.queue.partition_point(|q| q.sequence < job.sequence);
            s.queue.insert(i, job.queued);
        });
        Ok(true)
    }
    fn complete(&self, job: &mut Job, end: Finished) -> Result<bool, ModelError> {
        let usage = end.usage;
        // The last poll can cross the absolute deadline while consuming the
        // HTTP terminator. Settle reported usage but never commit late tools.
        if self.services.clock.now_ns() >= job.deadline {
            return self.fail_with_usage(job, ModelError::Transport, Some(usage), true);
        }
        if let Err(error) = end.reason.check() {
            return self.fail_with_usage(job, error, Some(usage), false);
        }
        if let Err(error) = self.close_output(job) {
            return self.fail(job, error);
        }
        self.finish_result(job, None, Some(usage));
        let mut attributes = vec![
            attr("input_tokens", usage.input_tokens),
            attr("cached_input_tokens", usage.cached_input_tokens),
            attr("output_tokens", usage.output_tokens),
        ];
        if let Some(reason) = end.reason.wire() {
            attributes.push(iface_event::Attribute {
                name: "finish_reason".into(),
                value: Value::Text(reason.into()),
            });
        }
        self.emit(job, MODEL_COMPLETED, Value::Unit, attributes);
        self.notify_owner(job);
        Ok(true)
    }
    fn park_or_requeue(&self, mut job: Job) {
        let ticket = Arc::new(Ticket::new(job.id.clone(), self.ready.clone(), self.notify));
        let deadline = job
            .stream
            .as_mut()
            .and_then(|stream| {
                let ticket = ticket.clone();
                stream.arm_ready(Box::new(move || ticket.fired()))
            })
            .map(|at| at.min(job.deadline));
        self.change_work(|s| {
            if let Some(at) = deadline
                && !s.cancelled.contains(&job.id)
            {
                s.timers.insert((at, job.id.clone()));
                s.waiting.insert(job.id.clone(), (at, job));
            } else {
                s.active.push_back(job);
            }
        });
        ticket.published();
    }
    fn advance(&self, mut job: Job, cancelled: bool, now: u64) -> Result<bool, ModelError> {
        if cancelled {
            return self.fail(&mut job, ModelError::Cancelled);
        }
        if now >= job.deadline {
            return self.fail_with_usage(&mut job, ModelError::Transport, None, true);
        }
        // A single SSE read can contain the last tool call and [DONE]. Keep
        // their order and validate HTTP EOF without handing the stream back
        // to the global run queue between already-decoded chunks.
        let mut remaining = 3;
        // Starting the exchange counts as progress for the pump. If its first
        // read blocks, register readiness now just as on every later read.
        let mut progressed = job.stream.is_none();
        loop {
            match self.drive(&mut job) {
                Ok((_, Some(end))) => return self.complete(&mut job, end),
                Ok((false, None)) => {
                    self.park_or_requeue(job);
                    return Ok(progressed);
                }
                Ok((true, None)) => {
                    if remaining == 0
                        || !job.stream.as_ref().is_some_and(|s| s.has_buffered_output())
                    {
                        self.change_work(|s| s.active.push_back(job));
                        return Ok(true);
                    }
                    if self.state.with(|s| s.cancelled.contains(&job.id)) {
                        return self.fail(&mut job, ModelError::Cancelled);
                    }
                    if self.services.clock.now_ns() >= job.deadline {
                        return self.fail_with_usage(&mut job, ModelError::Transport, None, true);
                    }
                    progressed = true;
                    remaining -= 1;
                }
                Err(e @ (ModelError::RateLimited { .. } | ModelError::Transport)) => {
                    return self.retry(job, e, self.services.clock.now_ns());
                }
                Err(error) => return self.fail(&mut job, error),
            }
        }
    }
    fn tick(&self) -> Result<bool, ModelError> {
        let deadline = self.counters.next_expiry.load(Ordering::Acquire);
        if deadline != u64::MAX {
            let now = self.services.clock.now_ns();
            if now >= deadline
                && self
                    .counters
                    .next_expiry
                    .compare_exchange(deadline, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let observer: Arc<dyn ExchangeObserver> = self.counters.clone();
                if let Some(next) = self.services.provider.expire_idle(&observer, now) {
                    self.counters.idle_until(next);
                }
            }
        }
        // A concurrent enqueue publishes its own poll width. Take one snapshot
        // for this turn; the operations below still claim the work under lock.
        let (owner, events, turns) = self.state.with(|s| {
            (
                self.select_owner(s, false),
                !s.outbox.is_empty(),
                s.active.len().max(1),
            )
        });
        if let Some((id, owner)) = owner {
            self.signal_owner(id, owner, false);
        }
        if events && self.flush_event()? {
            return Ok(true);
        }
        // Parked streams never enter this rotation. Only runnable streams and
        // transports without a readiness callback need polling.
        for _ in 0..turns {
            let now = self.services.clock.now_ns();
            let Some((job, cancelled)) = self.select(now, false) else {
                break;
            };
            if self.advance(job, cancelled, now)? {
                // Refill a vacancy on this carrier before returning to its caller.
                let now = self.services.clock.now_ns();
                if let Some((next, cancelled)) = self.select(now, true) {
                    self.advance(next, cancelled, now)?;
                }
                return Ok(true);
            }
        }
        // Several device wakes can share one carrier dispatch. If a partial
        // read or stale ticket consumed this turn, service the next wake.
        Ok(self.ready.len() != 0)
    }

    fn enqueue(
        &self,
        restart_text: bool,
        request: Request,
        options: SubmitOptions,
    ) -> Result<ObjectId, ModelError> {
        let SubmitOptions { sources, interval } = options;
        let source_cpu = (self.services.current_cpu)();
        self.counters
            .timing("model.submit", request.caller.activity.random as u64, 0);
        let id = self.id("model-request")?;
        let deadline = self
            .services
            .clock
            .now_ns()
            .saturating_add(self.policy.timeout_ns);
        // Resolve the caller's type once. A retry on another CPU copies only inline IDs.
        let trace_activity = self.services.measurements.as_ref().map(|_| {
            let caller = &request.caller.activity;
            let kind = match caller.kind.as_str() {
                "activity" => "activity",
                other => iface_measure::names::register(other),
            };
            TraceId {
                kind,
                random: caller.random,
            }
        });
        let mut queued = Queued {
            restart_text,
            source_cpu,
            trace_activity,
            interval,
            sources: if sources.is_empty() {
                crate::prompt::pin_source(&*self.services.contexts, &request)?
            } else {
                sources
            },
            sequence: 0,
            id: id.clone(),
            request,
            attempt: 0,
            earliest: 0,
            deadline,
            output_open: false,
        };
        if self
            .state
            .with(|s| s.known.len() + s.results.len() >= self.policy.capacity)
        {
            let signals = self.state.with(|s| s.signals.len());
            for _ in 0..signals {
                if let Some((id, owner)) = self.state.with(|s| self.select_owner(s, true)) {
                    self.signal_owner(id, owner, false);
                }
                if self
                    .state
                    .with(|s| s.known.len() + s.results.len() < self.policy.capacity)
                {
                    break;
                }
            }
        }
        let prepare = self.policy.parallel() && self.services.provider.can_prepare_on_submit();
        let selected = self.change_work(|s| {
            if s.known.len() + s.results.len() >= self.policy.capacity {
                return Err(ModelError::QueueFull);
            }
            s.admit(&id)?;
            queued.sequence = s.next_sequence;
            s.next_sequence = s.next_sequence.wrapping_add(1);
            self.counters.timing("model.admitted", id.random as u64, 0);
            // Reserve under the same lock as ordinary FIFO selection. A
            // retry cooldown and earlier queued requests take precedence.
            if prepare && s.queue.is_empty() && s.in_flight < self.policy.in_flight.max(1) {
                let now = self.services.clock.now_ns();
                if now < deadline && now >= s.next_start {
                    let mut job = queued.dispatch();
                    job.permit = true;
                    s.in_flight += 1;
                    return Ok(Some(job));
                }
            }
            s.queue.push_back(queued);
            Ok(None)
        })?;
        if let Some(mut job) = selected {
            // Only preparation runs on the submitter. The poller opens
            // output, writes request bytes and handles retries or failures.
            job.prepare_error = self.start_stream(&mut job).err();
            self.change_work(|s| s.active.push_back(job));
        }
        if let Some(notify) = self.notify {
            notify();
        }
        Ok(id)
    }
}
impl<L: Locked<State> + Send + Sync> ModelIo for Scheduler<L> {
    fn counters(&self) -> ModelCounters {
        let c = &self.counters;
        let requests = c.requests.load(Ordering::Relaxed);
        let (model_io_requests, direct_requests) = if !self.reuse_connections {
            (0, requests)
        } else {
            (requests, 0)
        };
        ModelCounters {
            connections: c.connections.load(Ordering::Relaxed),
            request_connections: c.request_connections.load(Ordering::Relaxed),
            tls_handshakes: c.handshakes.load(Ordering::Relaxed),
            model_io_requests,
            direct_requests,
            prefix_cache_hits: c.cached.load(Ordering::Relaxed),
        }
    }
    fn submit_with(&self, request: Request, options: SubmitOptions) -> Result<ObjectId, ModelError> {
        self.enqueue(request.tools.is_empty(), request, options)
    }
    fn submit_turn(&self, request: Request, options: SubmitOptions) -> Result<ObjectId, ModelError> {
        self.enqueue(false, request, options)
    }
    fn take_result(&self, caller: &CallContext, request: &ObjectId) -> Option<Outcome> {
        let result = self.change_work(|s| {
            if &s.results.get(request)?.0 != caller {
                return None;
            }
            s.forget_signal(request);
            s.results.remove(request).map(|(_, result)| result)
        });
        if result.is_some() {
            self.counters.timing(
                "model.taken",
                request.random as u64,
                caller.activity.random as u64,
            );
        }
        result
    }
    fn cancel(&self, id: &ObjectId) -> Result<(), ModelError> {
        self.change_work(|s| {
            if !s.known.contains(id) {
                return Err(ModelError::UnknownRequest);
            }
            s.cancelled.insert(id.clone());
            s.resume(id);
            if let Some(i) = s.queue.iter().position(|job| &job.id == id) {
                let queued = s.queue.remove(i).unwrap();
                s.cancelled_queue.push_back(queued);
            }
            Ok(())
        })?;
        if let Some(notify) = self.notify {
            notify();
        }
        Ok(())
    }
}
impl<L: Locked<State> + Send + Sync> ModelControl for Scheduler<L> {
    fn next_poll_ns(&self) -> Option<u64> {
        let at = self.next_timer.load(Ordering::Acquire);
        (at != u64::MAX).then_some(at)
    }
    fn active(&self) -> bool {
        self.poll_width() != 0
            || self
                .state
                .with(|s| !s.known.is_empty() || !s.signals.is_empty())
    }
    fn poll_width(&self) -> usize {
        let expiry = self
            .counters
            .next_expiry
            .load(Ordering::Acquire)
            .min(self.next_timer.load(Ordering::Acquire));
        let expired = expiry != u64::MAX && self.services.clock.now_ns() >= expiry;
        self.work_width
            .load(Ordering::Acquire)
            .max(self.ready.len().min(self.policy.in_flight.max(1)))
            .max(usize::from(expired))
    }
    fn poll(&self) -> Result<bool, ModelError> {
        // Metered senders retain one dispatcher through response-header/cooldown transitions.
        // Each unmetered exchange has a unique owner from select until it is requeued.
        if self.policy.parallel() {
            return self.tick();
        }
        if self.polling.swap(true, Ordering::Acquire) {
            return Ok(false);
        }
        struct Release<'a>(&'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = Release(&self.polling);
        self.tick()
    }
    fn usage(&self, agent: &ObjectId) -> Usage {
        self.usage.get(agent)
    }
}
