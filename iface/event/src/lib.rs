#![no_std]
#![forbid(unsafe_code)]

//! Volatile events, indexed subscriptions and delivery.

extern crate alloc;

pub mod capacity;
pub mod direct;
pub mod semantic;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_kernel::Value;
use iface_object::ObjectId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cause {
    Activity(ObjectId),
    Event(ObjectId),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct Attribute {
    pub name: String,
    pub value: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub id: ObjectId,
    pub kind: String,
    pub source: ObjectId,
    pub related: Vec<ObjectId>,
    pub time_ns: u64,
    pub cause: Option<Cause>,
    pub attributes: Vec<Attribute>,
    pub content: Value,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub enum ObjectScope {
    Any,
    Source(ObjectId),
    Related(ObjectId),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Filter {
    pub kind: Option<String>,
    pub scope: ObjectScope,
    pub attributes: Vec<Attribute>,
    pub semantic: Option<String>,
}

#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum Delivery {
    Wake,
    Inbox,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Subscription {
    pub id: ObjectId,
    pub owner: ObjectId,
    pub filter: Filter,
    pub delivery: Delivery,
    pub coalesce: bool,
}

pub const MESSAGE_KIND: &str = "message";

pub const TIMER_EXPIRED: &str = "timer.expired";

/// Each source has one clock. Registering a new period replaces its deadline.
/// Expirations publish ordinary events, even when the subscriber is asleep.
pub trait PeriodicEvents: Send + Sync {
    fn arm(&self, source: &ObjectId, period_ns: core::num::NonZeroU64);
}

impl Subscription {
    /// Canonical data for the recipient's default message subscription.
    pub fn messages_to(id: ObjectId, owner: ObjectId) -> Self {
        Self {
            id,
            filter: Filter {
                kind: Some(MESSAGE_KIND.into()),
                scope: ObjectScope::Related(owner.clone()),
                attributes: Vec::new(),
                semantic: None,
            },
            owner,
            delivery: Delivery::Wake,
            coalesce: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub subscription: ObjectId,
    pub event: ObjectId,
    pub condition: String,
    /// Native providers attach a read-only receipt to each admitted ticket.
    pub receipt: Option<semantic::Receipt>,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.subscription == other.subscription
            && self.event == other.event
            && self.condition == other.condition
    }
}
impl Eq for Candidate {}

pub const SEMANTIC_BATCH: &str = "semantic.candidates";
pub const SEMANTIC_UNCHECKED: &str = "semantic.unchecked";
/// Shared elapsed-time budget of an installed semantic matcher request and its kernel ticket.
pub const SEMANTIC_MATCH_BUDGET_NS: u64 = 5_000_000_000;

#[derive(Clone, Debug)]
pub struct SemanticBatch {
    pub event: Arc<Event>,
    pub indexed: usize,
    pub candidates: Vec<Candidate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Match,
    Reject,
    Unchecked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventError {
    Storage,
    UnknownSubscription,
    Duplicate,
    UnknownCandidate,
    Exhausted,
}

/// Called after committing delivery and outside the event index lock.
pub type MatchListener = Arc<dyn Fn(&ObjectId) + Send + Sync>;

/// An exact event header that can resume a waiting activity.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EventSource {
    pub kind: String,
    pub source: ObjectId,
}

/// One volatile registration. The generation distinguishes successive waits
/// by the same activity, including two waits for identical sources.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SourceWait {
    pub generation: u64,
    pub activity: ObjectId,
    pub sources: Arc<[EventSource]>,
}

pub type SourceWaitListener = Arc<dyn Fn(&SourceWait) + Send + Sync>;
pub type MatchBatchListener = Arc<dyn Fn(&[ObjectId]) + Send + Sync>;
pub type DeliveryListener = Arc<dyn Fn(Vec<ObjectId>) + Send + Sync>;
/// One-shot hint that a blocked activity can retry its original publication.
/// The caller retains the callback while waiting. Dropping it cancels the watch.
pub type CapacityNotice = Arc<dyn Fn() + Send + Sync>;
pub type CandidateSink = Arc<dyn Fn(Vec<Candidate>) + Send + Sync>;

/// A program registration declares how its initial Harness step consumes wakes.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum WakeInputs {
    Single,
    Batch,
}

/// A blocked publisher's continuation uses the environment's interface replies.
pub trait ActivityPublicationWait: Send + Sync {
    /// Authoritative callee of a still-pending Agent call belonging to this activity.
    fn call_recipient(&self, _activity: &ObjectId, _request: &ObjectId) -> Option<ObjectId> {
        None
    }

    /// Snapshot outstanding (callee, caller Agent) pairs for the specified callees.
    /// The visitor runs under the request index lock so a consumer can capture a
    /// matching change-log watermark. Implementations must not reenter the index.
    fn with_call_subscribers(
        &self,
        _callees: &[u128],
        _visit: &mut dyn FnMut(&[(u128, u128)]),
    ) -> bool {
        false
    }

    fn wait_to_publish(
        &self,
        caller: &iface_kernel::CallContext,
        event: Event,
        candidates: Option<CandidateSink>,
    ) -> Result<iface_kernel::CallOutcome, iface_kernel::CallError>;
}

pub type BindPublicationWait =
    Arc<dyn Fn(alloc::sync::Weak<dyn ActivityPublicationWait>) + Send + Sync>;

#[derive(Debug, Eq, PartialEq)]
pub enum ActivityPublication {
    Published(Vec<Candidate>),
    AtCapacity,
}

/// Schedule the job that accepts pending wakes for a partition. The job returns
/// the number of accepted deliveries when it finishes.
pub type WakeSubmission = Arc<dyn Fn(usize, Box<dyn FnOnce() -> usize + Send>) + Send + Sync>;

/// Optional measurement of the normal admission workers. Returning a timestamp
/// requests claim timings for that worker's lifetime.
pub trait WakeObserver: Send + Sync {
    fn started(&self, cpu: u32) -> Option<u64>;
    fn admitted(&self, cpu: u32, id: &ObjectId, requested: u64, locked: u64);
    fn finished(&self, cpu: u32, start: u64);
}

/// A live worker observation. Dropping it ends the subscription.
pub trait WakeObservation: Send + Sync {}

/// Observe the installed admission workers without replacing an existing reader.
/// Dropping the returned lease detaches this observer. In-flight admissions may finish
/// reporting to the observer they acquired when their worker started.
pub trait WakeMeasurements: Send + Sync {
    fn subscribe(&self, observer: Arc<dyn WakeObserver>) -> Option<Box<dyn WakeObservation + '_>>;
}

/// Bits identify wake partitions which acquired work. Runs outside delivery locks.
pub type WakeReceiverNotice = Arc<dyn Fn(u16) + Send + Sync>;
/// Optional timing probe immediately before a wake becomes visible to consumers.
/// It runs inside the delivery partition and must never reenter an event service.
pub type WakeDeliveryProbe = Arc<dyn Fn(&Event, &ObjectId) + Send + Sync>;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeliveryCounts {
    pub index_lookups: u64,
    pub linear_tests: u64,
    pub merged: u64,
    pub delivered: u64,
    /// Accepted inbox deliveries evicted before their individual reader consumed them.
    pub dropped: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WakeBacklog {
    pub owner: ObjectId,
    pub pending: usize,
    pub max_pending: usize,
}

/// Independent consumer reservations use the same partition for every event of
/// one owner. Sequence numbers start at one; equal numbers share a publication.
pub const WAKE_PARTITIONS: usize = 16;

pub fn wake_partition(owner: &ObjectId) -> usize {
    (owner.random ^ (owner.random >> 64)) as usize & (WAKE_PARTITIONS - 1)
}

/// Provider callback for returning an exclusive recipient reservation.
pub trait ReleaseWakePermit: Send + Sync {
    fn release(&self, receiver: Option<&WakeReceiverNotice>, mask: u16);
}

/// The provider owns the gate. The handle returns the reservation once on drop.
pub struct WakePermit {
    gate: Arc<dyn ReleaseWakePermit>,
    receiver: Option<WakeReceiverNotice>,
    mask: u16,
    direct_committed: bool,
}

impl WakePermit {
    pub fn commit_direct(&mut self, gate: &dyn ReleaseWakePermit) -> bool {
        if self.direct_committed || !core::ptr::addr_eq(self.gate.as_ref(), gate) {
            return false;
        }
        self.direct_committed = true;
        true
    }

    pub fn new(
        gate: Arc<dyn ReleaseWakePermit>,
        receiver: Option<WakeReceiverNotice>,
        mask: u16,
    ) -> Self {
        Self {
            gate,
            receiver,
            mask,
            direct_committed: false,
        }
    }
}

impl Drop for WakePermit {
    fn drop(&mut self) {
        self.gate.release(self.receiver.as_ref(), self.mask);
    }
}

/// Event service used by the runtime to admit one owner at a time.
pub trait WakeEvents: Events + PartitionedWakes {}
impl<T: Events + PartitionedWakes> WakeEvents for T {}

pub trait PartitionedWakes: Send + Sync {
    /// Whether any queued owner in this partition can be reserved right now.
    /// A native gate notifies the receiver when releasing a blocked head.
    fn has_reservable_wake(&self, partition: usize) -> bool;

    /// Transfer one decided head if the receiver can commit it without waiting.
    /// A false result leaves this delivery eligible for ordinary reservation.
    fn try_transfer_head(
        &self,
        _partition: usize,
        _accept: &mut dyn FnMut(&ObjectId, &Arc<Event>) -> bool,
    ) -> bool {
        false
    }

    /// Claim an eligible owner while removing its oldest wake. All queues in
    /// the provider use a stable gate for that owner until retirement.
    fn reserve_shared_wake(
        &self,
        partition: usize,
        excluded: &alloc::collections::BTreeSet<ObjectId>,
    ) -> Option<(Arc<ObjectId>, Arc<Event>, WakePermit)>;

    /// Oldest pending publication in this partition. A competing consumer may take it.
    fn first_sequence(&self, partition: usize) -> Option<u64>;
    /// Choose the oldest eligible publication, scanning cyclically from `start`
    /// to break ties. Reservation rechecks availability under the partition lock.
    fn oldest_partition(&self, start: usize, excluded: u16) -> Option<usize> {
        (0..WAKE_PARTITIONS)
            .map(|offset| start.wrapping_add(offset) % WAKE_PARTITIONS)
            .filter(|i| excluded & (1 << i) == 0)
            .filter_map(|i| self.first_sequence(i).map(|seq| (i, seq)))
            .min_by_key(|&(_, seq)| seq)
            .map(|(i, _)| i)
    }
}

/// Updates the kernel's Agent graph at route and call lifetime boundaries.
/// Parallel subscriptions to the same publisher/subscriber pair are independent.
pub trait AgentSubscriptions: Send + Sync {
    fn route(&self, publisher: &ObjectId, subscriber: &ObjectId, added: bool);
    fn change(&self, callee: u128, caller: u128, added: bool);
    fn register_owner(&self, _owner: u128, _live: bool) {}
    fn set_call_index(&self, _index: alloc::sync::Weak<dyn ActivityPublicationWait>) {}
    /// Overflow episodes and successful authoritative resynchronizations.
    fn call_recoveries(&self) -> (u64, u64) {
        (0, 0)
    }
}

/// A handle for frequent publications of one kind. A successful count commits
/// exactly these unobserved events without invoking listeners.
pub trait UnobservedPublications: Send + Sync {
    /// Sample interest without committing a publication. Each commit checks it again.
    fn is_unobserved(&self) -> bool;
    /// Commit one unobserved batch. Its event numbers are derived lazily, in
    /// publication order, only when a production trace needs their identities.
    fn count_events(
        &self,
        count: usize,
        activity: &ObjectId,
        events: &mut dyn Iterator<Item = u128>,
    ) -> bool;
    /// Whether a counted activity notification needs a causal production sample.
    fn traces_activity_events(&self) -> bool {
        false
    }
    fn count_activity_notices_on(&self, cpu: u32, count: usize) -> bool;
    fn trace_activity_event(&self, _number: u128, _activity: &ObjectId, _cause: Option<&ObjectId>) {
    }
    /// An object change has no cause. Derive its notification ID only if a
    /// trace needs it, after the index has committed the publication.
    fn count_object_event(&self, source: &ObjectId, number: &mut dyn FnMut() -> u128) -> bool;
}
/// Notifications for deliveries that have already committed. Run these after
/// releasing the publisher's source turn. A listener may publish recursively.
pub type PublicationNotices<'a> = Vec<alloc::boxed::Box<dyn FnOnce() + 'a>>;

pub trait DeferredEvents: Events {
    fn publish_deferred<'a>(
        &'a self,
        event: Event,
        notices: &mut PublicationNotices<'a>,
    ) -> Result<Vec<Candidate>, EventError>;
}

pub trait Events: Send + Sync {
    fn set_direct_calls(&self, _calls: alloc::sync::Weak<dyn direct::DirectAgentCalls>) {}
    fn direct_calls(&self) -> Option<Arc<dyn direct::DirectAgentCalls>> {
        None
    }

    /// Exclude other receivers for this owner before validating the executable.
    fn reserve_direct(&self, _owner: &ObjectId) -> Result<WakePermit, direct::DirectFallback> {
        Err(direct::DirectFallback::WouldWait)
    }
    /// Commit the already reserved recipient's delivery and the normal observer
    /// deliveries together. A decline leaves the original envelope unpublished.
    fn deliver_direct(
        &self,
        _owner: &ObjectId,
        _event: &Arc<Event>,
        _permit: &mut WakePermit,
    ) -> Result<(), direct::DirectFallback> {
        Err(direct::DirectFallback::WouldWait)
    }

    /// Bind the graph during assembly and account for any pre-existing routes.
    fn set_agent_subscriptions(&self, _graph: Option<Arc<dyn AgentSubscriptions>>) {}

    /// Register the consumer of accepted wakes, including work queued at registration.
    fn set_wake_receiver(&self, _receiver: WakeReceiverNotice) {}

    fn observe_wake_deliveries(&self, _probe: Option<WakeDeliveryProbe>) -> bool {
        false
    }

    fn unobserved_publications(
        &self,
        _kind: &'static str,
    ) -> Option<Arc<dyn UnobservedPublications>> {
        None
    }

    /// Register a frequent publication source. The handle is refreshed when
    /// subscriptions or source waits change, so publishers can test interest
    /// without entering the event-state lock.
    fn unobserved_publications_for(
        &self,
        _kind: &'static str,
        _source: &ObjectId,
        _related: &[ObjectId],
    ) -> Option<Arc<dyn UnobservedPublications>> {
        None
    }

    fn semantic_counts(&self) -> semantic::Counts {
        semantic::Counts::default()
    }
    fn delivery_counts(&self) -> DeliveryCounts {
        DeliveryCounts::default()
    }
    fn wake_backlog(&self) -> Vec<WakeBacklog> {
        Vec::new()
    }
    /// Transfer future candidate batches to this Agent's wake queue.
    fn bind_matcher(&self, _owner: &ObjectId) -> Result<(), EventError> {
        Err(EventError::Storage)
    }
    /// Reviewing the matcher's own steps or private model writes would recursively
    /// create the same type of work. Deliver those candidates as unchecked.
    fn bind_matcher_with_scratch(
        &self,
        owner: &ObjectId,
        _scratch_kind: &'static str,
    ) -> Result<(), EventError> {
        self.bind_matcher(owner)
    }
    fn take_batch(&self, _ticket: u64) -> Option<SemanticBatch> {
        None
    }
    /// Interrupt-side hint. Implementations with kernel deadlines read an atomic only.
    fn semantic_deadline_due(&self, _now_ns: u64) -> bool {
        false
    }
    /// Release elapsed semantic tickets on a carrier, including an abandoned matcher batch.
    fn expire_semantics(&self, _now_ns: u64) {}
    /// The original event stays available until this candidate is decided or retired.
    fn pending_event(&self, _candidate: &Candidate) -> Option<Arc<Event>> {
        None
    }
    fn decide(&self, candidate: Candidate, decision: Decision) -> Result<(), EventError> {
        match decision {
            Decision::Match => self.resolve(candidate, true),
            Decision::Reject => self.resolve(candidate, false),
            Decision::Unchecked => Err(EventError::UnknownCandidate),
        }
    }
    /// Owned subscription records and index entries attributable to this owner.
    /// Shared buckets and allocator slack are excluded.
    fn subscription_bytes(&self, _owner: &ObjectId) -> usize {
        0
    }
    /// Queued wake event identities in delivery order, without consuming them.
    fn pending_wakes(&self, _owner: &ObjectId) -> Vec<ObjectId> {
        Vec::new()
    }
    /// True for either a queued wake or an unread inbox delivery.
    fn has_pending_delivery(&self, owner: &ObjectId) -> bool {
        !self.pending_wakes(owner).is_empty()
    }
    /// Receive one notice per watched owner outside the delivery locks.
    fn set_delivery_listener(&self, _listener: DeliveryListener) {}
    /// Release idle recipient state after its runtime identity is paged out.
    /// A reservation already in use must still exclude a second admission.
    fn park_wake_owner(&self, _owner: &ObjectId) {}
    /// Notify on the next accepted delivery, including one already queued.
    /// This hint neither consumes the delivery nor reserves its wake permit.
    fn watch_next_delivery(&self, _owner: &ObjectId) {}
    fn cancel_delivery_watch(&self, _owner: &ObjectId) {}
    fn subscriptions(&self, _owner: &ObjectId) -> Vec<Subscription> {
        Vec::new()
    }
    fn retire_owner(&self, owner: &ObjectId) -> Result<(), EventError> {
        self.remove_owner(owner);
        Ok(())
    }
    /// Install the activity dispatcher's subscription-wait notification sink.
    fn set_match_listener(&self, _listener: MatchListener) {}
    /// Install the dispatcher's ready notification. Called outside the event
    /// lock once per registration, even when several source headers match.
    fn set_source_wait_listener(&self, _listener: SourceWaitListener) {}
    /// Register a running activity's volatile interest in any listed header.
    /// The dispatcher serializes registration with the transition to Waiting.
    /// Applications use Activities::wait_for_events and recheck their predicate.
    /// Recovery registers anew. These interests never enter the object store.
    fn register_source_wait(
        &self,
        _activity: &ObjectId,
        _sources: &[EventSource],
    ) -> Result<SourceWait, EventError> {
        Err(EventError::Storage)
    }
    /// Withdraw all headers of this generation. Safe after a match or a retry.
    fn remove_source_wait(&self, _wait: &SourceWait) {}
    /// Receive accepted subscriptions in delivery order outside the event lock.
    fn set_match_batch_listener(&self, listener: MatchBatchListener) {
        self.set_match_listener(Arc::new(move |id| listener(core::slice::from_ref(id))));
    }
    /// Install a match sink with optional interest shared by its consumer.
    /// Setting the flag affects match notifications only. Delivery proceeds independently.
    fn set_match_batch_interest(
        &self,
        interest: Option<Arc<core::sync::atomic::AtomicBool>>,
        listener: MatchBatchListener,
    ) {
        if let Some(interest) = interest {
            self.set_match_batch_listener(Arc::new(move |ids| {
                if interest.load(core::sync::atomic::Ordering::Acquire) {
                    listener(ids);
                }
            }));
        } else {
            self.set_match_batch_listener(listener);
        }
    }
    fn subscribe(&self, subscription: Subscription) -> Result<(), EventError>;
    fn unsubscribe(&self, subscription: &ObjectId) -> Result<(), EventError>;
    /// Reentrant kernel notifications always enqueue required wakes losslessly.
    fn publish(&self, event: Event) -> Result<Vec<Candidate>, EventError>;
    /// Admit all recipients together, including outstanding semantic work.
    /// AtCapacity leaves the event unpublished. A supplied callback is armed
    /// atomically with that decision and runs outside the event locks. Callers
    /// can first try without a callback, then install a wait and try again.
    /// Providers with unbounded wake queues can always accept the publication.
    fn publish_activity(
        &self,
        event: &Event,
        _capacity: Option<&CapacityNotice>,
    ) -> Result<ActivityPublication, EventError> {
        self.publish(event.clone())
            .map(ActivityPublication::Published)
    }
    /// Admit the same immutable envelope across recipients and capacity retries.
    fn publish_shared_activity(
        &self,
        event: &Arc<Event>,
        capacity: Option<&CapacityNotice>,
    ) -> Result<ActivityPublication, EventError> {
        self.publish_activity(event, capacity)
    }
    /// Publish a complete header. Build related objects, attributes and content
    /// only if a subscription can observe this kind. The callback is pure.
    fn publish_with(
        &self,
        mut event: Event,
        detail: &dyn Fn(&mut Event),
    ) -> Result<Vec<Candidate>, EventError> {
        detail(&mut event);
        self.publish(event)
    }
    fn resolve(&self, candidate: Candidate, matches: bool) -> Result<(), EventError>;
    fn drain(&self, agent: &ObjectId, delivery: Delivery, limit: usize) -> Vec<Event> {
        self.drain_with_overflow(agent, delivery, limit).0
    }
    /// Reports and clears inbox loss on a nonempty drain request.
    fn drain_with_overflow(&self, agent: &ObjectId, delivery: Delivery, limit: usize)
        -> (Vec<Event>, bool);
    fn partitioned_wakes(&self) -> Option<&dyn PartitionedWakes> {
        None
    }

    fn remove_owner(&self, owner: &ObjectId) {
        for sub in self.subscriptions(owner) {
            let _ = self.unsubscribe(&sub.id);
        }
    }

    fn set_capacity_wait_targets(&self, _targets: alloc::sync::Weak<dyn capacity::WaitTargets>) {}

    fn capacity_cycle_counts(&self) -> capacity::CycleCounts {
        Default::default()
    }

    /// Retry a previously refused publication using the caller's actual interface receipt.
    fn retry_activity_publication(
        &self,
        event: &Arc<Event>,
        _activity: &ObjectId,
        _request: &ObjectId,
        watch: &CapacityNotice,
    ) -> Result<ActivityPublication, EventError> {
        self.publish_shared_activity(event, Some(watch))
    }

    /// An installed Join can close a refused publisher's wait chain.
    fn recheck_joined_publisher(&self, _child: &ObjectId) {}
}
