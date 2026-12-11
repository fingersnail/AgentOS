#![no_std]
#![feature(vec_push_within_capacity)]
#![forbid(unsafe_code)]

//! Publishers call publish in source order. The injected lock serializes publication and registration.
//! Related objects identify recipients. Object references carry large payloads without loading the agent during routing.

extern crate alloc;
#[cfg(test)]
extern crate std;
#[cfg(test)]
mod tests;

mod broadcast;
mod capacity;
mod expiry;
mod footprint;
mod index;
pub mod persistent;

use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_event::{
    ActivityPublication, Attribute, Candidate, CapacityNotice, Cause, Decision, Delivery, Event,
    EventError, Events, MatchListener, SEMANTIC_BATCH, SEMANTIC_UNCHECKED, SemanticBatch,
    Subscription,
};
use iface_kernel::Value;
use iface_measure::{FixedRecord, Measurements, TraceId};
use iface_object::ObjectId;
use iface_object::{ChangeKind, ChangeSink, ObjectChange, ObjectVersion};
use iface_platform::{Clock, CpuId, Locked};
use index::Index;
use smallvec::SmallVec;
mod counter;
mod member;
use member::{Member, Predicates};
mod publication;
mod source_waits;
mod wakes;
pub use wakes::DeliveryPartition;

enum Envelope<'a> {
    Owned(Event),
    Borrowed(&'a Event),
    Shared(&'a Arc<Event>),
}

impl core::ops::Deref for Envelope<'_> {
    type Target = Event;
    fn deref(&self) -> &Event {
        match self {
            Self::Owned(e) => e,
            Self::Borrowed(e) => e,
            Self::Shared(e) => e,
        }
    }
}

impl Envelope<'_> {
    fn into_shared(self) -> Arc<Event> {
        match self {
            Self::Owned(e) => Arc::new(e),
            Self::Borrowed(e) => Arc::new(e.clone()),
            Self::Shared(e) => e.clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum Publisher<'a> {
    Kernel,
    Activity(Option<&'a CapacityNotice>),
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Destination {
    owner: Arc<ObjectId>,
    mode: Delivery,
}

// A pending decision blocks later deliveries to this recipient only for the same mode and source.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Lane {
    destination: Destination,
    source: ObjectId,
}

struct Ticket {
    issuer: iface_event::semantic::Issuer,
    event: Arc<Event>,
    lane: Lane,
    sequence: u64,
    deadline: Option<u64>,
}

// Durable subscriptions share a type name. Keep the full typed ID (including
// custom in-memory kinds) without allocating that name on every delivery.
#[derive(Clone, Eq, PartialEq, Hash)]
struct SubscriptionId {
    custom_kind: Option<alloc::boxed::Box<str>>,
    random: u128,
}

impl From<&ObjectId> for SubscriptionId {
    fn from(id: &ObjectId) -> Self {
        Self {
            custom_kind: (id.kind != "subscription").then(|| id.kind.as_str().into()),
            random: id.random,
        }
    }
}

impl SubscriptionId {
    fn kind(&self) -> &str {
        self.custom_kind.as_deref().unwrap_or("subscription")
    }

    fn object_id(&self) -> ObjectId {
        ObjectId {
            kind: self.kind().into(),
            random: self.random,
        }
    }

    fn trace_id(&self) -> TraceId {
        TraceId {
            kind: self.custom_kind.as_deref().map_or("subscription", |name| {
                iface_measure::names::registered(name).expect("registered subscription type")
            }),
            random: self.random,
        }
    }
}

impl Ord for SubscriptionId {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        (self.kind(), self.random).cmp(&(other.kind(), other.random))
    }
}

impl PartialOrd for SubscriptionId {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct Pending {
    event: Arc<Event>,
    accepted: SmallVec<[SubscriptionId; 1]>,
    undecided: usize,
    coalesce: bool,
    unchecked_only: bool,
}

impl Pending {
    fn new(event: Arc<Event>) -> Self {
        Self {
            event,
            accepted: SmallVec::new(),
            undecided: 0,
            coalesce: true,
            unchecked_only: true,
        }
    }

    fn into_delivery(mut self) -> Arc<Event> {
        if self.unchecked_only {
            Arc::make_mut(&mut self.event).attributes.push(Attribute {
                name: SEMANTIC_UNCHECKED.into(),
                value: Value::Bool(true),
            });
        }
        self.event
    }

    fn accept(&mut self, id: &SubscriptionId, coalesce: bool, decision: Decision) {
        if let Err(pos) = self.accepted.binary_search(id) {
            self.accepted.insert(pos, id.clone());
        }
        self.unchecked_only &= decision == Decision::Unchecked;
        self.coalesce &= coalesce;
    }

    // Overlapping subscriptions deliver once. One confirmed match can wake the recipient.
    fn decided(&self) -> bool {
        !self.accepted.is_empty() || self.undecided == 0
    }

    fn can_merge(&self, newer: &Self) -> bool {
        self.coalesce
            && newer.coalesce
            && self.undecided == 0
            && newer.undecided == 0
            && self.accepted == newer.accepted
            && self.unchecked_only == newer.unchecked_only
            && self.event.kind == newer.event.kind
            && self.event.source == newer.event.source
            && self.event.related == newer.event.related
    }
}

pub struct EventState {
    coalescing: bool,
    counts: iface_event::DeliveryCounts,
    semantic: iface_event::semantic::Counts,
    trace: Option<Arc<EventTrace>>,
    wake_probe: Option<iface_event::WakeDeliveryProbe>,
    samples: Vec<FixedRecord>,
    collect_subscriptions: Option<bool>,
    previous: BTreeMap<SubscriptionId, persistent::History>,
    changes: Option<alloc::sync::Weak<dyn ChangeSink>>,
    committed: VecDeque<(ObjectChange, ObjectId)>,
    reporting: bool,
    inbox_limit: usize,
    capacity_ready: Vec<wakes::CapacityWatch>,
    sequence: u64,
    subscriptions: index::Members,
    agent_subscriptions: Option<Arc<dyn iface_event::AgentSubscriptions>>,
    broadcast: Option<broadcast::Broadcast>,
    owners: BTreeMap<Arc<ObjectId>, SmallVec<[Member; 2]>>,
    predicates: Predicates,
    index: Option<Arc<Index>>,
    linear: Arc<index::Linear>,
    source_waits: source_waits::SourceWaits,
    source_listener: Option<iface_event::SourceWaitListener>,
    // Index by subscription and then event so unsubscribing can withdraw all undecided candidates.
    candidates: BTreeMap<SubscriptionId, BTreeMap<ObjectId, Ticket>>,
    deadlines: Option<expiry::Deadlines>,
    matcher: Option<ObjectId>,
    matcher_scratch: Option<&'static str>,
    automatic: bool,
    batches: BTreeMap<u64, SemanticBatch>,
    waiting: BTreeMap<Lane, BTreeMap<u64, Pending>>,
    counters: BTreeMap<&'static str, Arc<counter::Counter>>,
    source_counters: Arc<ThreadLock<SourceCounters>>,
    object_kinds: Vec<Arc<str>>,
    object_kind_indices: BTreeMap<String, u32>,
    wakes: wakes::Wakes,
    wake_receiver: Option<iface_event::WakeReceiverNotice>,
    new_wakes: u16,
    delivery_listener: Option<iface_event::DeliveryListener>,
    delivered_owners: Vec<ObjectId>,
    listener: Option<iface_event::MatchBatchListener>,
    match_interest: Option<Arc<AtomicBool>>,
    matches: VecDeque<ObjectId>,
    notifying: bool,
}

type SourceCounters = BTreeMap<(&'static str, CompactObjectId, Related), Weak<counter::Counter>>;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct CompactObjectId {
    kind: u32,
    random: u128,
}

#[derive(Clone, Default, Eq, Ord, PartialEq, PartialOrd)]
enum Related {
    #[default]
    None,
    One(CompactObjectId),
    Many(Vec<CompactObjectId>),
}

impl EventState {
    fn intern_object_id(&mut self, id: &ObjectId) -> CompactObjectId {
        let kind = if let Some(kind) = self.object_kind_indices.get(id.kind.as_str()) {
            *kind
        } else {
            let kind = self.object_kinds.len() as u32;
            self.object_kinds.push(Arc::from(id.kind.as_str()));
            self.object_kind_indices.insert(id.kind.as_str().into(), kind);
            kind
        };
        CompactObjectId {
            kind,
            random: id.random,
        }
    }

    fn known_object_id(&self, id: &ObjectId) -> Option<CompactObjectId> {
        Some(CompactObjectId {
            kind: *self.object_kind_indices.get(id.kind.as_str())?,
            random: id.random,
        })
    }

    fn expand_object_id(&self, id: CompactObjectId) -> ObjectId {
        ObjectId {
            kind: self.object_kinds[id.kind as usize].as_ref().into(),
            random: id.random,
        }
    }

    fn observes_compact_source(
        &self,
        kind: &str,
        source: CompactObjectId,
        related: &Related,
    ) -> bool {
        // Expand only while refreshing observations; the steady-state source index stays compact.
        let source = self.expand_object_id(source);
        match related {
            Related::None => self.observes_source(kind, &source, &[]),
            Related::One(id) => {
                let id = self.expand_object_id(*id);
                self.observes_source(kind, &source, core::slice::from_ref(&id))
            }
            Related::Many(ids) => {
                let related: Vec<_> = ids.iter().map(|id| self.expand_object_id(*id)).collect();
                self.observes_source(kind, &source, &related)
            }
        }
    }

    fn observes_matches(&self) -> bool {
        self.listener.is_some()
            && self
                .match_interest
                .as_ref()
                .is_none_or(|flag| flag.load(Ordering::Acquire))
    }

    fn observes_kind(&self, kind: &str) -> bool {
        self.index
            .as_ref()
            .is_none_or(|index| index.observes_kind(kind))
            || self.source_waits.observes_kind(kind)
    }

    fn observes_source(&self, kind: &str, source: &ObjectId, related: &[ObjectId]) -> bool {
        self.index.as_ref().map_or_else(
            || {
                self.subscriptions.iter().any(|subscription| {
                    let filter = &subscription.filter;
                    filter.kind.as_deref().is_none_or(|value| value == kind)
                        && match &filter.scope {
                            iface_event::ObjectScope::Any => true,
                            iface_event::ObjectScope::Source(id) => id == source,
                            iface_event::ObjectScope::Related(id) => related.contains(id),
                        }
                })
            },
            |index| index.observes_source(kind, source, related),
        ) || self.source_waits.observes(kind, source)
    }

    fn refresh_source_counters(&self, wait: &iface_event::SourceWait, registered: bool) {
        for key in wait.sources.iter() {
            if let Some(counter) = self.counters.get(key.kind.as_str()) {
                counter.update(registered || self.observes_kind(&key.kind));
            }
            if let Some(source) = self.known_object_id(&key.source) {
                let kind = key.kind.as_str();
                let updates: Vec<_> = self.source_counters.with(|counters| {
                    counters.range((kind, source, Related::None)..)
                        .take_while(|((k, id, _), _)| *k == kind && *id == source)
                        .filter_map(|((_, _, related), weak)| {
                            weak.upgrade().map(|counter| (counter,
                                registered || self.observes_compact_source(kind, source, related)))
                        }).collect()
                });
                // Dropping a last handle removes its key using the same registry lock.
                for (counter, observed) in updates {
                    counter.update(observed);
                }
            }
        }
    }

    fn refresh_counters(&mut self) {
        for (kind, counter) in &self.counters {
            counter.update(self.observes_kind(kind));
        }
        let updates: Vec<_> = self.source_counters.with(|source_counters| {
            source_counters.retain(|_, counter| counter.strong_count() != 0);
            source_counters
                .iter()
                .filter_map(|((kind, source, related), weak)| {
                    weak.upgrade().map(|counter| {
                        (
                            counter,
                            self.observes_compact_source(kind, *source, related),
                        )
                    })
                })
                .collect()
        });
        for (counter, observed) in updates {
            counter.update(observed);
        }
    }
    fn bind_matcher(
        &mut self,
        owner: &ObjectId,
        scratch: Option<&'static str>,
    ) -> Result<(), EventError> {
        if self
            .matcher
            .as_ref()
            .is_some_and(|current| current != owner)
        {
            return Err(EventError::Duplicate);
        }
        self.matcher = Some(owner.clone());
        self.matcher_scratch = scratch;
        Ok(())
    }
    pub fn new(inbox_limit: usize) -> Self {
        Self {
            inbox_limit,
            capacity_ready: Vec::new(),
            coalescing: true,
            counts: Default::default(),
            semantic: Default::default(),
            trace: None,
            wake_probe: None,
            samples: Vec::new(),
            collect_subscriptions: None,
            previous: BTreeMap::new(),
            changes: None,
            committed: VecDeque::new(),
            reporting: false,
            sequence: 0,
            subscriptions: BTreeSet::new(),
            agent_subscriptions: None,
            broadcast: None,
            predicates: Predicates::new(),
            owners: BTreeMap::new(),
            index: Some(Arc::default()),
            linear: Arc::default(),
            source_waits: Default::default(),
            source_listener: None,
            candidates: BTreeMap::new(),
            deadlines: None,
            matcher: None,
            matcher_scratch: None,
            automatic: false,
            batches: BTreeMap::new(),
            waiting: BTreeMap::new(),
            counters: BTreeMap::new(),
            source_counters: Arc::new(ThreadLock::new(BTreeMap::new())),
            object_kinds: Vec::new(),
            object_kind_indices: BTreeMap::new(),
            wakes: wakes::Wakes::default(),
            listener: None,
            match_interest: None,
            delivery_listener: None,
            wake_receiver: None,
            new_wakes: 0,
            delivered_owners: Vec::new(),
            matches: VecDeque::new(),
            notifying: false,
        }
    }

    pub fn with_delivery(mut self, indexed: bool, coalescing: bool) -> Self {
        self.finish_broadcast();
        if indexed && self.index.is_none() {
            let mut index = Index::default();
            for sub in self.subscriptions.iter() {
                index.insert(sub);
            }
            self.index = Some(Arc::new(index));
            self.linear = Arc::default();
        } else if !indexed && self.index.take().is_some() {
            for sub in self.subscriptions.iter() {
                Arc::make_mut(&mut self.linear).insert(sub);
            }
        }
        self.coalescing = coalescing;
        self
    }

    pub fn with_measurements(
        mut self,
        clock: Arc<dyn Clock>,
        current_cpu: fn() -> CpuId,
        sink: Arc<dyn Measurements>,
    ) -> Self {
        self.trace = Some(Arc::new(EventTrace {
            clock,
            current_cpu,
            sink,
        }));
        self
    }

    /// Boot assembly owns candidate routing even before the system matcher is available.
    pub fn with_automatic_semantics(mut self) -> Self {
        self.automatic = true;
        self
    }

    fn committed(&mut self, kind: ChangeKind, id: &ObjectId, version: u64, owner: &ObjectId) {
        if self.changes.is_some() {
            self.committed.push_back((
                ObjectChange {
                    kind,
                    revision: ObjectVersion {
                        id: id.clone(),
                        version,
                    },
                },
                owner.clone(),
            ));
        }
    }
    fn index_subscription(&mut self, sub: Subscription) {
        self.finish_broadcast();
        let owner = self
            .owners
            .get_key_value(&sub.owner)
            .map(|(id, _)| id.clone());
        let sub = Member::new(sub, owner, &mut self.predicates);
        sub.update_graph(self.agent_subscriptions.as_deref(), true);
        if let Some(index) = &mut self.index {
            Arc::make_mut(index).insert(&sub);
        } else {
            Arc::make_mut(&mut self.linear).insert(&sub);
        }
        let owned = self.owners.entry(sub.owner.clone()).or_default();
        let pos = owned.binary_search(&sub).expect_err("new subscription");
        owned.insert(pos, sub.clone());
        self.subscriptions.insert(sub);
    }

    fn forget_subscription(&mut self, id: &ObjectId) -> Result<(), EventError> {
        self.finish_broadcast();
        let sub = self
            .subscriptions
            .take(&SubscriptionId::from(id))
            .ok_or(EventError::UnknownSubscription)?;
        sub.update_graph(self.agent_subscriptions.as_deref(), false);
        if let Some(index) = &mut self.index {
            Arc::make_mut(index).remove(&sub);
        } else {
            Arc::make_mut(&mut self.linear).remove(&sub.id);
        }
        let ids = self.owners.get_mut(&sub.owner).expect("indexed owner");
        let pos = ids.binary_search(&sub).expect("indexed owner subscription");
        ids.remove(pos);
        sub.release_predicate(&mut self.predicates);
        if ids.is_empty() {
            self.owners.remove(&sub.owner);
        }
        if let Some(tickets) = self.candidates.remove(&sub.id) {
            for ticket in tickets.into_values() {
                self.apply_decision(ticket, sub.id.clone(), Decision::Reject, iface_event::semantic::Terminal::Revoked);
            }
        }
        if sub.delivery == Delivery::Wake {
            self.capacity_changed(&sub.owner);
        }
        Ok(())
    }

    fn publish(
        &mut self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
        prepared: Option<index::Matches<'_>>,
    ) -> Result<ActivityPublication, EventError> {
        if let Some(matched) = prepared {
            return self.publish_matches(event, publisher, false, matched);
        }
        let broadcast = self.prepare_broadcast(&event);
        let regular = self.broadcast.as_ref().filter(|_| broadcast).map(|b| b.regular.clone());
        let index = self.index.clone();
        let linear = self.linear.clone();
        let matched = index::matching(index.as_deref(), &linear, &mut self.counts, &event, regular.as_deref());
        self.publish_matches(event, publisher, broadcast, matched)
    }

    fn publish_matches(
        &mut self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
        broadcast: bool,
        mut matched: index::Matches<'_>,
    ) -> Result<ActivityPublication, EventError> {
        let match_listener = self.observes_matches();
        let group = self.broadcast.as_ref().filter(|_| broadcast);
        let trace = self.trace.as_ref().filter(|t| t.sink.enabled());
        let indexed = matched.len() + group.map_or(0, broadcast::Broadcast::len);
        // Reject candidate handles reused across publications before modifying any queue.
        if !self.candidates.is_empty()
            && matched.iter().any(|sub| {
                self.candidates
                    .get(&sub.id)
                    .is_some_and(|events| events.contains_key(&event.id))
            })
        {
            return Err(EventError::Duplicate);
        }
        let sequence = if indexed == 0 {
            self.sequence
        } else {
            self.sequence.checked_add(1).ok_or(EventError::Exhausted)?
        };
        if indexed == 0 {
            if let Some(trace) = trace {
                trace.write(&mut self.samples, trace.produced(&event));
            }
            if self
                .match_interest
                .as_ref()
                .is_some_and(|interest| interest.load(Ordering::Acquire))
            {
                // No subscription matched, so there is no activity update to
                // signal. Keep this zero-valued diagnostic sample to measure
                // the avoided update without invoking the activity listener.
                agent_base::timing::mark(agent_base::timing::tracepoint::event::UNRELATED_EVENT_UPDATES, 0, 0);
            }
            return Ok(ActivityPublication::Published(Vec::new()));
        }
        // One structural recipient needs neither a destination sort nor a staging
        // queue. The same partition lock checks a publishing activity's credit
        // and installs its delivery, including the normal wake and watch probes.
        if let [sub] = matched.as_slice()
            && sub.filter.semantic.is_none()
            && !self.waiting_for_route(sub, &event.source, publisher)
            && !match_listener
        {
            let dest = Destination {
                owner: sub.owner.clone(),
                mode: sub.delivery,
            };
            let event = event.into_shared();
            let mut pending = Pending::new(event.clone());
            pending.accept(&sub.id, sub.coalesce, Decision::Match);
            let observed = trace.map(|_| (sub.id.trace_id(), sub.owner.clone(), sub.delivery));
            drop(matched);
            if !self.insert_delivery(dest, sequence, pending, publisher) {
                return Ok(ActivityPublication::AtCapacity);
            }
            self.sequence = sequence;
            let shared = self.broadcast.as_ref().filter(|_| broadcast);
            if let Some(group) = shared {
                self.counts.dropped += group.publish(sequence, event.clone(), self.inbox_limit);
            }
            if let Some((id, owner, mode)) = observed {
                let trace = self.trace.as_ref().unwrap();
                trace.publication(&mut self.samples, &event, core::iter::once(id), shared);
                let mut owners = shared.into_iter().flat_map(|b| b.owners.iter()).peekable();
                while let Some(prior) = owners.next_if(|o| (*o, Delivery::Inbox) < (&owner, mode)) {
                    trace.delivery(&mut self.samples, &event, prior);
                }
                if mode == Delivery::Wake || self.inbox_limit != 0 {
                    trace.delivery(&mut self.samples, &event, &owner);
                }
                for remaining in owners {
                    trace.delivery(&mut self.samples, &event, remaining);
                }
            }
            return Ok(ActivityPublication::Published(Vec::new()));
        }
        // The publisher has already identified every recipient. Queue a large
        // structural wake fanout once per partition. Peers can consume other
        // partitions concurrently. Keep ordered observer paths on normal delivery.
        if matches!(publisher, Publisher::Kernel)
            && !broadcast
            && matched.len() >= iface_event::WAKE_PARTITIONS
            && !match_listener
            && self.wake_probe.is_none()
            && matched
                .iter()
                .all(|sub| sub.delivery == Delivery::Wake && sub.filter.semantic.is_none()
                    && !self.waiting_for_route(sub, &event.source, publisher))
        {
            let event = event.into_shared();
            if let Some(t) = trace {
                t.publication(&mut self.samples, &event, matched.iter().map(|r| r.id.trace_id()), None);
            }
            let partition = |sub: &member::Route| iface_event::wake_partition(&sub.owner);
            matched
                .sort_unstable_by(|a, b| (partition(a), &a.owner).cmp(&(partition(b), &b.owner)));
            let first_notice = self.delivered_owners.len();
            for lane in matched.chunk_by(|a, b| partition(a) == partition(b)) {
                let i = partition(lane[0]);
                self.wakes.with(i, |queue| {
                    if self.wake_receiver.is_some() && queue.first().is_none() {
                        self.new_wakes |= 1 << i;
                    }
                    for routes in lane.chunk_by(|a, b| a.owner == b.owner) {
                        let owner = &routes[0].owner;
                        if let Some(watched) = queue.watched.take(owner.as_ref()) {
                            self.delivered_owners.push(watched);
                        }
                        let mut group = Pending::new(event.clone());
                        for sub in routes {
                            group.accept(&sub.id, sub.coalesce, Decision::Match);
                        }
                        let dest = Destination {
                            owner: owner.clone(),
                            mode: Delivery::Wake,
                        };
                        self.counts.merged += u64::from(queue.insert(
                            dest,
                            sequence,
                            group,
                            self.coalescing,
                            self.inbox_limit,
                        ));
                    }
                });
            }
            self.delivered_owners[first_notice..].sort_unstable();
            self.sequence = sequence;
            if let Some(t) = trace {
                // The partition order is private. Export the same owner order as normal delivery.
                matched.sort_unstable_by(|a, b| a.owner.cmp(&b.owner));
                for same in matched.chunk_by(|a, b| a.owner == b.owner) {
                    t.delivery(&mut self.samples, &event, &same[0].owner);
                }
            }
            return Ok(ActivityPublication::Published(Vec::new()));
        }
        let recursive = self.matcher_scratch == Some(event.source.kind.as_str())
            || (event.source.kind == "subscription"
                && event
                    .related
                    .iter()
                    .any(|r| self.matcher_scratch == Some(r.kind.as_str())))
            || self.matcher.as_ref().is_some_and(|owner| {
                (event.kind == "activity.state" || event.kind.starts_with("model."))
                    && event.related.contains(owner)
            });
        let matcher = self
            .matcher
            .clone()
            .filter(|_| !recursive && matched.iter().any(|sub| sub.filter.semantic.is_some()));
        let final_sequence = sequence
            .checked_add(u64::from(matcher.is_some()))
            .ok_or(EventError::Exhausted)?;
        let event = event.into_shared();
        let mut candidates = Vec::new();
        let check_semantics = !recursive && !(self.automatic && self.matcher.is_none());
        if check_semantics {
            for sub in &matched {
                if let Some(condition) = &sub.filter.semantic {
                    candidates.push(Candidate {
                        subscription: sub.id.object_id(),
                        event: event.id.clone(),
                        condition: condition.clone(),
                        receipt: None,
                    });
                }
            }
        }
        // Preserve index order for externally visible matching and semantic
        // requests. Only the private staging order follows the destination.
        matched.sort_unstable_by(|a, b| (&a.owner, a.delivery).cmp(&(&b.owner, b.delivery)));
        let mut groups = SmallVec::<[(Destination, Pending); 1]>::new();
        for same in matched.chunk_by(|a, b| a.owner == b.owner && a.delivery == b.delivery) {
            let mut group = Pending::new(event.clone());
            for sub in same {
                if sub.filter.semantic.is_some() && check_semantics {
                    group.undecided += 1;
                } else {
                    let decision = if sub.filter.semantic.is_some() {
                        Decision::Unchecked
                    } else {
                        Decision::Match
                    };
                    group.accept(&sub.id, sub.coalesce, decision);
                }
            }
            groups.push((
                Destination {
                    owner: same[0].owner.clone(),
                    mode: same[0].delivery,
                },
                group,
            ));
        }
        if let Publisher::Activity(watch) = publisher {
            let mut matcher_checked = false;
            let limit = self.inbox_limit.max(1);
            let mut admits = |dest: &Destination, group: Option<&Pending>, matcher_slot: bool| {
                let (reserved, same_source_waiting) = Self::destination_waits(&self.waiting, dest)
                    .fold((0, false), |(slots, same), (lane, pending)| {
                        (slots + pending.len(), same || lane.source == event.source)
                    });
                let slots = usize::from(group.is_some()) + usize::from(matcher_slot);
                self.wakes
                    .with(iface_event::wake_partition(&dest.owner), |q| {
                        q.admits(
                            &dest.owner,
                            group.filter(|_| self.coalescing && !same_source_waiting),
                            reserved,
                            slots,
                            limit,
                            watch,
                        )
                    })
            };
            for (dest, group) in &groups {
                if dest.mode == Delivery::Wake {
                    let matcher_slot = matcher.as_ref() == Some(dest.owner.as_ref());
                    matcher_checked |= matcher_slot;
                    if !admits(dest, Some(group), matcher_slot) {
                        return Ok(ActivityPublication::AtCapacity);
                    }
                }
            }
            if !matcher_checked
                && let Some(owner) = &matcher
                && !admits(
                    &Destination {
                        owner: Arc::new(owner.clone()),
                        mode: Delivery::Wake,
                    },
                    None,
                    true,
                )
            {
                return Ok(ActivityPublication::AtCapacity);
            }
        }
        self.sequence = final_sequence;
        if let Some(shared) = group {
            self.counts.dropped += shared.publish(sequence, event.clone(), self.inbox_limit);
        }
        if let Some(trace) = trace {
            matched.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            trace.publication(
                &mut self.samples,
                &event,
                matched.iter().map(|r| r.id.trace_id()),
                group,
            );
        }
        let shared_owners = trace.and_then(|_| group.map(|b| b.owners.clone()));
        let mut shared_owners = shared_owners.as_deref().unwrap_or(&[]).iter().peekable();
        drop(matched);
        let deadline = if candidates.is_empty() {
            None
        } else {
            self.deadlines.as_mut().map(|d| d.register(
                sequence, &event.id, &candidates, matcher.as_ref().map(|_| final_sequence),
            ))
        };
        for candidate in &mut candidates {
            let (issuer, receipt) = iface_event::semantic::Issuer::issue();
            candidate.receipt = Some(receipt);
            let sub = self
                .subscriptions
                .get(&SubscriptionId::from(&candidate.subscription))
                .expect("indexed candidate");
            self.candidates.entry(sub.id.clone()).or_default().insert(
                event.id.clone(),
                Ticket {
                    issuer,
                    event: event.clone(),
                    lane: Lane {
                        destination: Destination {
                            owner: sub.owner.clone(),
                            mode: sub.delivery,
                        },
                        source: event.source.clone(),
                    },
                    sequence,
                    deadline,
                },
            );
        }
        for (destination, group) in groups {
            while let Some(owner) = shared_owners.next_if(|o| {
                (*o, Delivery::Inbox) < (&destination.owner, destination.mode)
            }) {
                self.trace.as_ref().unwrap().delivery(&mut self.samples, &event, owner);
            }
            if self.waiting.is_empty() && group.decided() {
                self.deliver(destination, sequence, group);
                continue;
            }
            let lane = Lane {
                destination,
                source: event.source.clone(),
            };
            if group.decided() && !self.waiting.contains_key(&lane) {
                self.deliver(lane.destination, sequence, group);
            } else {
                self.waiting
                    .entry(lane)
                    .or_default()
                    .insert(sequence, group);
            }
        }
        for owner in shared_owners {
            self.trace
                .as_ref()
                .unwrap()
                .delivery(&mut self.samples, &event, owner);
        }
        if let Some(owner) = matcher {
            let ticket = self.sequence;
            let notice = Event {
                id: ObjectId {
                    kind: "semantic-batch".into(),
                    random: event.id.random,
                },
                kind: SEMANTIC_BATCH.into(),
                source: event.id.clone(),
                related: alloc::vec![owner.clone()],
                cause: Some(Cause::Event(event.id.clone())),
                time_ns: event.time_ns,
                attributes: Vec::new(),
                content: Value::U64(ticket),
            };
            self.batches.insert(
                ticket,
                SemanticBatch {
                    event,
                    indexed,
                    candidates,
                },
            );
            if let Some(t) = self.trace.as_ref().filter(|t| t.sink.enabled()) {
                t.write(&mut self.samples, t.produced(&notice));
            }
            let mut work = Pending::new(Arc::new(notice));
            work.coalesce = false;
            work.unchecked_only = false;
            self.enqueue(
                Destination {
                    owner: Arc::new(owner),
                    mode: Delivery::Wake,
                },
                ticket,
                work,
                Publisher::Kernel,
            );
            Ok(ActivityPublication::Published(Vec::new()))
        } else {
            Ok(ActivityPublication::Published(candidates))
        }
    }

    fn destination_waits<'a>(
        waiting: &'a BTreeMap<Lane, BTreeMap<u64, Pending>>,
        destination: &'a Destination,
    ) -> impl Iterator<Item = (&'a Lane, &'a BTreeMap<u64, Pending>)> {
        // Destination sorts first. The empty kind and zero ID are the lower
        // bound for every source, including custom object types.
        let first = Lane {
            destination: destination.clone(),
            source: ObjectId { kind: Default::default(), random: 0 },
        };
        waiting.range(first..).take_while(move |(lane, _)| &lane.destination == destination)
    }

    fn waiting_for_route(&self, route: &member::Route, source: &ObjectId, publisher: Publisher<'_>) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        let destination = Destination { owner: route.owner.clone(), mode: route.delivery };
        // Activity publishers also reserve wake credit for other sources of
        // this same recipient. A pending semantic decision elsewhere is independent.
        if route.delivery == Delivery::Wake && matches!(publisher, Publisher::Activity(_)) {
            Self::destination_waits(&self.waiting, &destination).next().is_some()
        } else {
            self.waiting.contains_key(&Lane { destination, source: source.clone() })
        }
    }

    fn capacity_changed(&mut self, owner: &ObjectId) {
        self.wakes.with(iface_event::wake_partition(owner), |q| {
            q.capacity_changed(owner);
            self.capacity_ready.append(&mut q.capacity_ready);
        });
    }

    fn resolve(&mut self, candidate: Candidate, decision: Decision) -> Result<(), EventError> {
        use iface_event::semantic::Terminal;
        let id = SubscriptionId::from(&candidate.subscription);
        if let Some(end) = candidate.receipt.as_ref().and_then(|r| r.terminal()) {
            match end {
                Terminal::Decided => self.semantic.duplicate += 1,
                Terminal::Expired => self.semantic.late_expired += 1,
                Terminal::Revoked if self.subscriptions.contains(&id) => {
                    self.semantic.recreated += 1
                }
                Terminal::Revoked => self.semantic.revoked += 1,
            }
            return Err(EventError::UnknownCandidate);
        }
        let sub = self
            .subscriptions
            .get(&id)
            .ok_or(EventError::UnknownCandidate)?;
        if sub.filter.semantic.as_ref() != Some(&candidate.condition)
            || candidate.receipt.as_ref().is_some_and(|receipt| {
                !self
                    .candidates
                    .get(&id)
                    .and_then(|c| c.get(&candidate.event))
                    .is_some_and(|ticket| ticket.issuer.issued(receipt))
            })
        {
            return Err(EventError::UnknownCandidate);
        }
        let ticket = self.take_ticket(&id, &candidate.event).ok_or(EventError::UnknownCandidate)?;
        self.apply_decision(ticket, id, decision, Terminal::Decided);
        Ok(())
    }

    fn take_ticket(&mut self, id: &SubscriptionId, event: &ObjectId) -> Option<Ticket> {
        let entries = self.candidates.get_mut(id)?;
        let ticket = entries.remove(event)?;
        if entries.is_empty() {
            self.candidates.remove(id);
        }
        Some(ticket)
    }

    fn expire_semantics(&mut self, now: u64) {
        while let Some(batch) = self.deadlines.as_mut().and_then(|d| d.pop_due(now)) {
            if let Some(notice) = batch.notice {
                self.batches.remove(&notice);
            }
            for id in batch.subscriptions {
                if let Some(ticket) = self.take_ticket(&id, &batch.event) {
                    self.apply_decision(ticket, id, Decision::Unchecked, iface_event::semantic::Terminal::Expired);
                }
            }
        }
    }

    fn expire_due_now(&mut self) {
        if let Some(deadlines) = &self.deadlines {
            let next = deadlines.earliest.load(Ordering::Relaxed);
            if next != u64::MAX {
                let now = deadlines.clock.now_ns();
                if now >= next {
                    self.expire_semantics(now);
                }
            }
        }
    }

    fn apply_decision(
        &mut self,
        ticket: Ticket,
        id: SubscriptionId,
        decision: Decision,
        end: iface_event::semantic::Terminal,
    ) {
        if let Some(notice) = self.deadlines.as_mut().and_then(|d| d.retired(&ticket, &id)) {
            self.batches.remove(&notice);
        }
        ticket.issuer.finish(end);
        let accepted = (decision != Decision::Reject).then_some(id);
        let lane = ticket.lane;
        let Some(group) = self
            .waiting
            .get_mut(&lane)
            .and_then(|entries| entries.get_mut(&ticket.sequence))
        else {
            // Overlapping subscriptions deliver once. A late match must still wake activities waiting on that subscription.
            if self.observes_matches()
                && let Some(id) = accepted
            {
                self.matches.push_back(id.object_id());
            }
            return;
        };
        group.undecided -= 1;
        if let Some(id) = accepted {
            let coalesce = self
                .subscriptions
                .get(&id)
                .expect("accepted subscription")
                .coalesce;
            group.accept(&id, coalesce, decision);
        }
        while let Some((sequence, group)) = self.waiting.get_mut(&lane).and_then(|entries| {
            if entries.first_key_value()?.1.decided() {
                entries.pop_first()
            } else {
                None
            }
        }) {
            self.deliver(lane.destination.clone(), sequence, group);
        }
        if self.waiting[&lane].is_empty() {
            self.waiting.remove(&lane);
        }
        if lane.destination.mode == Delivery::Wake {
            self.capacity_changed(&lane.destination.owner);
        }
    }

    fn deliver(&mut self, dest: Destination, sequence: u64, group: Pending) {
        if self.observes_matches() {
            self.matches.extend(
                group
                    .accepted
                    .iter()
                    .filter(|id| self.subscriptions.contains(*id))
                    .map(SubscriptionId::object_id),
            );
        }
        if group.accepted.is_empty() {
            return;
        }
        self.enqueue(dest, sequence, group, Publisher::Kernel);
    }

    fn enqueue(
        &mut self,
        dest: Destination,
        sequence: u64,
        group: Pending,
        publisher: Publisher<'_>,
    ) -> bool {
        let sample = self
            .trace
            .as_ref()
            .filter(|t| t.sink.enabled() && (dest.mode == Delivery::Wake || self.inbox_limit != 0))
            .map(|t| {
                t.associated(
                    "event.delivered",
                    &group.event,
                    TraceId::from_object(&dest.owner),
                )
            });
        let committed = self.insert_delivery(dest, sequence, group, publisher);
        if committed && let Some(sample) = sample {
            self.trace
                .as_ref()
                .unwrap()
                .write(&mut self.samples, sample);
        }
        committed
    }

    fn insert_delivery(
        &mut self,
        dest: Destination,
        sequence: u64,
        group: Pending,
        publisher: Publisher<'_>,
    ) -> bool {
        if dest.mode == Delivery::Inbox && self.inbox_limit == 0 {
            self.wakes.with(iface_event::wake_partition(&dest.owner), |q| q.discard_inbox(dest.owner));
            return true;
        }
        let unchecked = group.unchecked_only;
        let sample = self
            .trace
            .as_ref()
            .filter(|t| unchecked && t.sink.enabled())
            .map(|t| {
                let mut sample = t.record(
                    SEMANTIC_UNCHECKED,
                    &group.event,
                    TraceId::from_object(&group.event.id),
                    Some(&dest.owner),
                );
                sample.value = 1;
                sample
            });
        let i = iface_event::wake_partition(&dest.owner);
        let merged = self.wakes.with(i, |q| {
            if dest.mode == Delivery::Wake
                && let Publisher::Activity(watch) = publisher
                && !q.admits(
                    &dest.owner,
                    self.coalescing.then_some(&group),
                    0,
                    1,
                    self.inbox_limit.max(1),
                    watch,
                )
            {
                return None;
            }
            if dest.mode == Delivery::Wake && self.wake_receiver.is_some() && q.first().is_none() {
                self.new_wakes |= 1 << i;
            }
            if let Some(owner) = q.watched.take(dest.owner.as_ref()) {
                self.delivered_owners.push(owner);
            }
            if dest.mode == Delivery::Wake
                && let Some(probe) = &self.wake_probe
            {
                probe(&group.event, &dest.owner);
            }
            Some(q.insert(dest, sequence, group, self.coalescing, self.inbox_limit))
        });
        if let Some(merged) = merged {
            if unchecked && !merged {
                self.semantic.unchecked_deliveries += 1;
                if let Some(sample) = sample {
                    self.trace.as_ref().unwrap().write(&mut self.samples, sample);
                }
            }
            self.counts.merged += u64::from(merged);
            true
        } else {
            false
        }
    }

    fn remove_owner(&mut self, owner: &ObjectId) {
        self.finish_broadcast();
        if self.matcher.as_ref() == Some(owner) {
            self.matcher = None;
            self.matcher_scratch = None;
            self.batches.clear();
            for (id, tickets) in core::mem::take(&mut self.candidates) {
                for ticket in tickets.into_values() {
                    self.apply_decision(ticket, id.clone(), Decision::Unchecked, iface_event::semantic::Terminal::Decided);
                }
            }
        }
        // Discard accepted deliveries even when the last subscription has been revoked.
        self.waiting
            .retain(|lane, _| lane.destination.owner.as_ref() != owner);
        if let Some(members) = self.owners.remove(owner) {
            for sub in members {
                sub.update_graph(self.agent_subscriptions.as_deref(), false);
                if let Some(tickets) = self.candidates.remove(&sub.id) {
                    for ticket in tickets.into_values() {
                        if let Some(notice) = self.deadlines.as_mut().and_then(|d| d.retired(&ticket, &sub.id)) {
                            self.batches.remove(&notice);
                        }
                        ticket.issuer.finish(iface_event::semantic::Terminal::Revoked);
                    }
                }
                self.subscriptions.remove(&sub.id);
                self.previous.remove(&sub.id);
                sub.release_predicate(&mut self.predicates);
                if let Some(index) = &mut self.index {
                    Arc::make_mut(index).remove(&sub);
                } else {
                    Arc::make_mut(&mut self.linear).remove(&sub.id);
                }
            }
        }
        self.wakes.retire(owner);
        self.capacity_changed(owner);
    }
}

#[derive(Clone)]
struct EventTrace {
    clock: Arc<dyn Clock>,
    current_cpu: fn() -> CpuId,
    sink: Arc<dyn Measurements>,
}
impl EventTrace {
    // A standalone publisher may supply typed IDs without an object registry.
    // Intern those names at admission, before matching, delivery or recording.
    fn admit_names(event: &Event) {
        iface_measure::names::register(&event.id.kind);
        if let Some(Cause::Activity(cause) | Cause::Event(cause)) = &event.cause {
            iface_measure::names::register(&cause.kind);
        }
    }
    fn record(
        &self,
        kind: &'static str,
        event: &Event,
        object: TraceId,
        cause: Option<&ObjectId>,
    ) -> FixedRecord {
        let activity = match &event.cause {
            Some(Cause::Activity(id)) => Some(TraceId::from_object(id)),
            _ if event.source.kind == "activity" => Some(TraceId::from_object(&event.source)),
            _ => None,
        };
        FixedRecord {
            time_ns: self.clock.now_ns(),
            cpu: (self.current_cpu)(),
            kind,
            object: Some(object),
            activity,
            cause: cause.map(TraceId::from_object),
            value: 0,
        }
    }
    fn produced(&self, event: &Event) -> FixedRecord {
        let cause = event.cause.as_ref().map(|c| match c {
            Cause::Activity(id) | Cause::Event(id) => id,
        });
        self.record(
            "event.produced",
            event,
            TraceId::from_object(&event.id),
            cause,
        )
    }
    fn associated(&self, kind: &'static str, event: &Event, object: TraceId) -> FixedRecord {
        self.record(kind, event, object, Some(&event.id))
    }

    fn write(&self, deferred: &mut Vec<FixedRecord>, row: FixedRecord) {
        if !self.sink.try_record_inline(row) {
            deferred.push(row);
        }
    }

    fn publication(
        &self,
        deferred: &mut Vec<FixedRecord>,
        event: &Event,
        matches: impl Iterator<Item = TraceId>,
        shared: Option<&broadcast::Broadcast>,
    ) {
        self.write(deferred, self.produced(event));
        let mut shared = shared.into_iter().flat_map(|b| b.routes.iter()).peekable();
        let mut matched = |id| self.write(deferred, self.associated("event.matched", event, id));
        for id in matches {
            while let Some(route) =
                shared.next_if(|m| (m.id.kind(), m.id.random) < (id.kind, id.random))
            {
                matched(route.id.trace_id());
            }
            matched(id);
        }
        for route in shared {
            matched(route.id.trace_id());
        }
    }

    fn delivery(&self, deferred: &mut Vec<FixedRecord>, event: &Event, owner: &ObjectId) {
        self.write(
            deferred,
            self.associated("event.delivered", event, TraceId::from_object(owner)),
        );
    }
}

#[derive(Default)]
struct PostCommit {
    listener: Option<iface_event::MatchBatchListener>,
    samples: Option<(Arc<dyn Measurements>, Vec<FixedRecord>)>,
    staged_changes: Option<(Arc<dyn ChangeSink>, VecDeque<(ObjectChange, ObjectId)>)>,
    changes: Option<Arc<dyn ChangeSink>>,
    deliveries: Option<(iface_event::DeliveryListener, Vec<ObjectId>)>,
    wakes: Option<(iface_event::WakeReceiverNotice, u16)>,
    capacity: Vec<wakes::CapacityWatch>,
}
impl PostCommit {
    fn is_empty(&self) -> bool {
        self.listener.is_none() && self.samples.is_none() && self.staged_changes.is_none()
            && self.changes.is_none() && self.deliveries.is_none() && self.wakes.is_none()
            && self.capacity.is_empty()
    }
}

pub struct EventBus<L> {
    publication: Option<publication::Sources>,
    direct_calls: ThreadLock<Option<Weak<dyn iface_event::direct::DirectAgentCalls>>>,
    subscription_order: operation_order::OperationQueue,
    waiter: Option<Arc<dyn iface_object::CompletionWait>>,
    turns: Option<Arc<dyn iface_object::TurnProbe>>,
    state: L,
    heads: Arc<wakes::Heads>,
    semantic_deadline: Option<Arc<AtomicU64>>,
    partitions: Option<Arc<wakes::Partitions>>,
}

impl<L: Locked<EventState>> EventBus<L> {
    pub fn new(state: L) -> Self {
        let heads = state.with(|s| s.wakes.heads.clone());
        Self {
            publication: None,
            direct_calls: ThreadLock::new(None),
            subscription_order: Default::default(),
            waiter: None,
            state,
            heads,
            semantic_deadline: None,
            partitions: None,
            turns: None,
        }
    }

    pub fn with_turn_probe(mut self, probe: Option<Arc<dyn iface_object::TurnProbe>>) -> Self {
        self.turns = probe;
        self
    }

    pub fn with_semantic_deadlines(mut self, clock: Arc<dyn Clock>, budget_ns: u64) -> Self {
        let next = Arc::new(AtomicU64::new(u64::MAX));
        self.state.with(|s| s.deadlines = Some(expiry::Deadlines::new(clock, budget_ns, next.clone())));
        self.semantic_deadline = Some(next);
        self
    }

    pub fn with_delivery_partitions<Q: Locked<DeliveryPartition> + Send + Sync + 'static>(
        mut self,
        lock: impl Fn(DeliveryPartition) -> Q,
    ) -> Self {
        self.partitions = Some(self.state.with(|s| s.wakes.install(lock)));
        self.publication = Some(publication::Sources::new());
        self
    }

    fn partition<R>(&self, i: usize, f: impl FnOnce(&mut DeliveryPartition) -> R) -> R {
        let visit = |q: &mut DeliveryPartition| (f(q), core::mem::take(&mut q.capacity_ready));
        let (result, ready) = match &self.partitions {
            Some(p) => p.with(i, visit),
            None => self.state.with(|s| s.wakes.with(i, visit)),
        };
        wakes::notify_capacity(ready);
        result
    }

    pub fn attach_changes(&self, sink: &Arc<dyn ChangeSink>) {
        self.state.with(|s| s.changes = Some(Arc::downgrade(sink)));
    }

    /// Measure first-stage matching without delivering events.
    pub fn matching(&self, event: &Event) -> Vec<ObjectId> {
        self.state.with(|s| {
            index::matching(s.index.as_deref(), &s.linear, &mut s.counts, event, None)
                .into_iter()
                .map(|sub| sub.id.object_id())
                .collect()
        })
    }

    pub fn with_completion_wait(mut self, wait: Arc<dyn iface_object::CompletionWait>) -> Self {
        self.waiter = Some(wait);
        self
    }

    fn subscription_turn(&self) -> operation_order::OperationTurn<'_> {
        self.subscription_order.enter(self.waiter.as_deref())
    }

    // The subscription object was updated. Switch the routing index atomically
    // and release admission before update invokes any listener.
    fn install_subscription<R>(
        &self,
        turn: operation_order::OperationTurn<'_>,
        apply: impl FnOnce(&mut EventState) -> R,
    ) -> R {
        self.update(|state| {
            let result = apply(state);
            state.refresh_counters();
            drop(turn);
            result
        })
    }

    fn add_subscription(&self, sub: Subscription) -> Result<u64, EventError> {
        let turn = self.subscription_turn();
        self.install_subscription(turn, |s| {
            if s.collect_subscriptions.is_some() && sub.id.kind != "subscription" {
                return Err(EventError::Storage);
            }
            if s.subscriptions.contains(&SubscriptionId::from(&sub.id)) {
                return Err(EventError::Duplicate);
            }
            s.committed(ChangeKind::Created, &sub.id, 1, &sub.owner);
            s.index_subscription(sub);
            Ok(1)
        })
    }

    fn delete_subscription(&self, id: &ObjectId) -> Result<(), EventError> {
        let key = SubscriptionId::from(id);
        let turn = self.subscription_turn();
        self.install_subscription(turn, |s| {
            let owner = s
                .subscriptions
                .get(&key)
                .ok_or(EventError::UnknownSubscription)?
                .owner
                .clone();
            let version = s.version(&key);
            s.committed(ChangeKind::Deleted, id, version, &owner);
            s.previous.remove(&key);
            s.forget_subscription(id)
        })
    }

    fn commit_subscription<R>(&self, result: Result<R, EventError>) -> Result<R, EventError> {
        result
    }

    fn publish_event(
        &self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
    ) -> Result<ActivityPublication, EventError> {
        self.publish_notices(event, publisher, None)
    }

    fn publish_notices<'a>(
        &'a self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
        notices: Option<&mut iface_event::PublicationNotices<'a>>,
    ) -> Result<ActivityPublication, EventError> {
        EventTrace::admit_names(&event);
        let trace = self.turns.as_ref().map(|p| {
            let parent = event.cause.as_ref().map(|c| match c {
                Cause::Activity(id) | Cause::Event(id) => id.clone(),
            });
            (p.now_ns(), event.id.clone(), parent, event.time_ns)
        });
        let ((result, wake), effects) = self.commit_publication(event, publisher);
        let span = trace.filter(|_| matches!(result, Ok(ActivityPublication::Published(_))));
        if !effects.is_empty() || wake.is_some() || span.is_some() {
            let notify = move || {
                self.finish_update(effects);
                if let Some((notify, matched)) = wake {
                    for wait in &matched { notify(wait); }
                }
                if let (Some(probe), Some((begin, id, parent, sent))) = (&self.turns, span) {
                    probe.span("publish", &id, parent.as_ref(), begin, probe.now_ns(), sent);
                }
            };
            if let Some(notices) = notices {
                // A deferred callback normally fits in the caller's existing buffer.
                if let Err(notice) = notices.push_within_capacity(alloc::boxed::Box::new(notify)) {
                    core::hint::cold_path();
                    notices.push(notice);
                }
            } else {
                notify();
            }
        }
        result
    }

    fn update<R>(&self, op: impl FnOnce(&mut EventState) -> R) -> R {
        let (result, effects) = self.commit_update(op);
        self.finish_update(effects);
        result
    }

    fn commit_update<R>(&self, op: impl FnOnce(&mut EventState) -> R) -> (R, PostCommit) {
        self.state.with(|state| {
                let result = op(state);
                let listener = if !state.notifying && !state.matches.is_empty() {
                    state.notifying = true;
                    state.listener.clone()
                } else {
                    None
                };
                let samples = if state.samples.is_empty() {
                    None
                } else {
                    Some((
                        state.trace.as_ref().unwrap().sink.clone(),
                        core::mem::take(&mut state.samples),
                    ))
                };
                let staged_changes = if !state.committed.is_empty() {
                    state
                        .changes
                        .as_ref()
                        .and_then(|sink| sink.upgrade())
                        .filter(|sink| sink.staged().is_some())
                        .map(|sink| (sink, core::mem::take(&mut state.committed)))
                } else {
                    None
                };
                let changes = if staged_changes.is_none()
                    && !state.reporting
                    && !state.committed.is_empty()
                {
                    let sink = state.changes.as_ref().and_then(|s| s.upgrade());
                    state.reporting = sink.is_some();
                    sink
                } else {
                    None
                };
                let deliveries = if state.delivered_owners.is_empty() {
                    None
                } else {
                    let owners = core::mem::take(&mut state.delivered_owners);
                    state
                        .delivery_listener
                        .clone()
                        .map(|notify| (notify, owners))
                };
                let mask = core::mem::take(&mut state.new_wakes);
                let wakes = (mask != 0).then(|| (state.wake_receiver.clone().unwrap(), mask));
                (result, PostCommit {
                    listener, samples, staged_changes, changes, deliveries, wakes,
                    capacity: core::mem::take(&mut state.capacity_ready),
                })
        })
    }

    fn finish_update(&self, effects: PostCommit) {
        let PostCommit { listener, samples, staged_changes, changes, deliveries, wakes, capacity } = effects;
        if let Some((sink, pending)) = staged_changes {
            if let Some(staged) = sink.staged() {
                for (change, owner) in pending {
                    staged.stage(change, alloc::vec![owner]);
                }
            } else {
                for (change, owner) in pending {
                    sink.changed_with_related(change, alloc::vec![owner]);
                }
            }
        }
        if let Some(sink) = changes {
            while let Some((change, owner)) = self.state.with(|s| {
                let next = s.committed.pop_front();
                if next.is_none() {
                    s.reporting = false;
                }
                next
            }) {
                sink.changed_with_related(change, alloc::vec![owner]);
            }
        }
        if let Some((sink, records)) = samples {
            for record in records {
                sink.record_fixed(record);
            }
        }
        if let Some(listener) = listener {
            loop {
                let mut batch = self.state.with(|s| {
                    if s.matches.is_empty() {
                        s.notifying = false;
                    }
                    core::mem::take(&mut s.matches)
                });
                if batch.is_empty() {
                    break;
                }
                listener(batch.make_contiguous());
            }
        }
        if let Some((notify, owners)) = deliveries {
            notify(owners);
        }
        if let Some((receive, mask)) = wakes {
            receive(mask);
        }
        wakes::notify_capacity(capacity);
    }
}

impl<L: Locked<EventState> + Send + Sync> iface_event::PartitionedWakes for EventBus<L> {
    fn has_reservable_wake(&self, partition: usize) -> bool {
        // The publisher installs the head before notifying the receiver. An
        // enqueue racing an empty observation supplies its own notification.
        self.first_sequence(partition).is_some()
            && self.partition(partition, |q| q.has_reservable_wake())
    }

    fn try_transfer_head(
        &self,
        partition: usize,
        accept: &mut dyn FnMut(&ObjectId, &Arc<Event>) -> bool,
    ) -> bool {
        self.partitions
            .as_ref()
            .is_some_and(|p| p.try_transfer(partition, accept))
    }

    fn reserve_shared_wake(
        &self,
        partition: usize,
        excluded: &BTreeSet<ObjectId>,
    ) -> Option<(Arc<ObjectId>, Arc<Event>, iface_event::WakePermit)> {
        if partition >= iface_event::WAKE_PARTITIONS {
            return None;
        }
        self.partition(partition, |q| {
            let (owner, permit) = q.reserve(excluded, 1 << partition)?;
            let p = q.take_wake(&owner)?;
            if q.has_pending_wake(&owner) {
                q.mark_wake_pending(&owner);
            }
            Some((owner, p, permit))
        })
        .map(|(owner, p, permit)| (owner, p.into_delivery(), permit))
    }

    fn first_sequence(&self, partition: usize) -> Option<u64> {
        let seq = self
            .heads
            .get(partition)?
            .load(core::sync::atomic::Ordering::Acquire);
        (seq != 0).then_some(seq)
    }


}

impl<L: Locked<EventState> + Send + Sync> iface_event::DeferredEvents for EventBus<L> {
    fn publish_deferred<'a>(
        &'a self,
        event: Event,
        notices: &mut iface_event::PublicationNotices<'a>,
    ) -> Result<Vec<Candidate>, EventError> {
        match self.publish_notices(Envelope::Owned(event), Publisher::Kernel, Some(notices))? {
            ActivityPublication::Published(candidates) => Ok(candidates),
            ActivityPublication::AtCapacity => unreachable!("kernel wakes are lossless"),
        }
    }
}

impl<L: Locked<EventState> + Send + Sync> Events for EventBus<L> {
    fn set_capacity_wait_targets(&self, targets: Weak<dyn iface_event::capacity::WaitTargets>) {
        self.heads.capacity.install(targets);
    }

    fn capacity_cycle_counts(&self) -> iface_event::capacity::CycleCounts {
        self.heads.capacity.counts()
    }

    fn retry_activity_publication(
        &self,
        event: &Arc<Event>,
        activity: &ObjectId,
        request: &ObjectId,
        watch: &CapacityNotice,
    ) -> Result<ActivityPublication, EventError> {
        self.heads.capacity.retry(
            self, self.turns.as_deref(), event, activity, request, watch,
        )
    }

    #[cold]
    #[inline(never)]
    fn recheck_joined_publisher(&self, child: &ObjectId) {
        self.heads.capacity.recheck_join(child);
    }

    fn partitioned_wakes(&self) -> Option<&dyn iface_event::PartitionedWakes> {
        Some(self)
    }

    fn semantic_counts(&self) -> iface_event::semantic::Counts {
        self.state.with(|s| s.semantic)
    }

    fn delivery_counts(&self) -> iface_event::DeliveryCounts {
        let mut counts = self.state.with(|s| {
            let mut counts = s.counts;
            counts.index_lookups += s.counters.values().map(|c| c.total()).sum::<u64>();
            counts
        });
        for i in 0..iface_event::WAKE_PARTITIONS {
            let (delivered, dropped, merged) = self.partition(i, |q| (q.delivered, q.dropped, q.structural_merges));
            counts.merged += merged;
            counts.delivered += delivered;
            counts.dropped += dropped;
        }
        if let Some(sources) = &self.publication {
            sources.add_counts(&mut counts);
        }
        counts
    }
    fn wake_backlog(&self) -> Vec<iface_event::WakeBacklog> {
        let mut backlog: Vec<_> = (0..iface_event::WAKE_PARTITIONS)
            .flat_map(|i| self.partition(i, |partition| partition.wake_backlog()))
            .collect();
        backlog.sort_unstable_by(|a, b| a.owner.cmp(&b.owner));
        backlog
    }
    fn observe_wake_deliveries(&self, probe: Option<iface_event::WakeDeliveryProbe>) -> bool {
        self.state.with(|s| s.wake_probe = probe);
        true
    }
    fn set_wake_receiver(&self, receiver: iface_event::WakeReceiverNotice) {
        let pending = self.state.with(|s| {
            s.wakes.set_wake_receiver(receiver.clone());
            s.wake_receiver = Some(receiver.clone());
            s.wakes.heads.iter().enumerate().fold(0, |mask, (i, seq)| {
                mask | (u16::from(seq.load(Ordering::Acquire) != 0) << i)
            })
        });
        if pending != 0 {
            receiver(pending);
        }
    }
    fn unobserved_publications(
        &self,
        kind: &'static str,
    ) -> Option<Arc<dyn iface_event::UnobservedPublications>> {
        Some(self.state.with(|s| {
            let interest = s.observes_kind(kind);
            s.counters
                .entry(kind)
                .or_insert_with(|| Arc::new(counter::Counter::new(interest, s.trace.clone())))
                .clone()
        }))
    }
    fn unobserved_publications_for(
        &self,
        kind: &'static str,
        source: &ObjectId,
        related: &[ObjectId],
    ) -> Option<Arc<dyn iface_event::UnobservedPublications>> {
        self.state.with(
            |s| -> Option<Arc<dyn iface_event::UnobservedPublications>> {
                // Source handles rely on indexed refresh. In linear delivery mode
                // each publication instead matches the current subscription list.
                s.index.as_ref()?;
                let observed = s.observes_source(kind, source, related);
                let source = s.intern_object_id(source);
                let related = match related {
                    [] => Related::None,
                    [id] => Related::One(s.intern_object_id(id)),
                    ids => Related::Many(ids.iter().map(|id| s.intern_object_id(id)).collect()),
                };
                let key = (kind, source, related);
                Some(s.source_counters.with(|counters| {
                    if let Some(counter) = counters.get(&key).and_then(Weak::upgrade) {
                        return counter;
                    }
                    let registry = Arc::downgrade(&s.source_counters);
                    let cleanup_key = key.clone();
                    let counter = Arc::new(counter::Counter::new_source(
                        observed, s.trace.clone(), move || {
                            if let Some(registry) = registry.upgrade() {
                                registry.with(|counters| {
                                    if counters.get(&cleanup_key).is_some_and(|c| c.strong_count() == 0) {
                                        counters.remove(&cleanup_key);
                                    }
                                });
                            }
                        },
                    ));
                    counters.insert(key, Arc::downgrade(&counter));
                    counter
                }))
            },
        )
    }
    fn pending_event(&self, candidate: &Candidate) -> Option<Arc<Event>> {
        self.state.with(|s| {
            Some(
                s.candidates
                    .get(&SubscriptionId::from(&candidate.subscription))?
                    .get(&candidate.event)?
                    .event
                    .clone(),
            )
        })
    }
    fn bind_matcher(&self, owner: &ObjectId) -> Result<(), EventError> {
        self.state.with(|s| s.bind_matcher(owner, None))
    }
    fn bind_matcher_with_scratch(
        &self,
        owner: &ObjectId,
        scratch_kind: &'static str,
    ) -> Result<(), EventError> {
        self.state
            .with(|s| s.bind_matcher(owner, Some(scratch_kind)))
    }
    fn take_batch(&self, ticket: u64) -> Option<SemanticBatch> {
        self.update(|s| {
            s.expire_due_now();
            s.batches.remove(&ticket)
        })
    }
    fn semantic_deadline_due(&self, now_ns: u64) -> bool {
        self.semantic_deadline.as_ref().is_some_and(|at| at.load(Ordering::Acquire) <= now_ns)
    }
    fn expire_semantics(&self, now_ns: u64) {
        self.update(|s| s.expire_semantics(now_ns));
    }
    fn decide(&self, candidate: Candidate, decision: Decision) -> Result<(), EventError> {
        self.update(|s| {
            s.expire_due_now();
            s.resolve(candidate, decision)
        })
    }
    fn subscription_bytes(&self, owner: &ObjectId) -> usize {
        let subscribed = self.state.with(|s| footprint::subscriptions(s, owner));
        subscribed
            + self.partition(iface_event::wake_partition(owner), |q| {
                q.watched.bytes(owner)
            })
    }
    fn pending_wakes(&self, owner: &ObjectId) -> Vec<ObjectId> {
        self.partition(iface_event::wake_partition(owner), |q| q.pending(owner))
    }
    fn has_pending_delivery(&self, owner: &ObjectId) -> bool {
        self.partition(iface_event::wake_partition(owner), |q| q.has_pending(owner))
    }
    fn set_delivery_listener(&self, listener: iface_event::DeliveryListener) {
        self.state.with(|s| s.delivery_listener = Some(listener));
    }
    fn park_wake_owner(&self, owner: &ObjectId) {
        self.partition(iface_event::wake_partition(owner), |p| p.park_owner(owner));
    }
    fn watch_next_delivery(&self, owner: &ObjectId) {
        let i = iface_event::wake_partition(owner);
        let pending = self
            .partition(i, |q| {
                (!q.has_reader(owner)).then(|| q.watch_delivery(owner))
            })
            .unwrap_or_else(|| {
                self.state.with(|s| {
                    // A watched reader must receive its one-shot callback in publication order.
                    s.finish_broadcast();
                    s.wakes.with(i, |q| q.watch_delivery(owner))
                })
            });
        if pending && let Some(notify) = self.state.with(|s| s.delivery_listener.clone()) {
            notify(alloc::vec![owner.clone()]);
        }
    }
    fn cancel_delivery_watch(&self, owner: &ObjectId) {
        self.partition(iface_event::wake_partition(owner), |q| {
            q.watched.remove(owner)
        });
    }
    fn subscriptions(&self, owner: &ObjectId) -> Vec<Subscription> {
        self.state.with(|s| {
            s.owners
                .get(owner)
                .into_iter()
                .flatten()
                .map(Member::subscription)
                .collect()
        })
    }
    fn retire_owner(&self, owner: &ObjectId) -> Result<(), EventError> {
        let turn = self.subscription_turn();
        self.install_subscription(turn, |s| {
            if s.changes.is_some() {
                let revisions: Vec<_> = s
                    .owners
                    .get(owner)
                    .into_iter()
                    .flatten()
                    .map(|sub| (sub.id.object_id(), s.version(&sub.id)))
                    .collect();
                for (id, version) in revisions {
                    s.committed(ChangeKind::Deleted, &id, version, owner);
                }
            }
            s.remove_owner(owner);
            Ok(())
        })
    }
    fn set_match_listener(&self, listener: MatchListener) {
        self.set_match_batch_listener(Arc::new(move |ids| ids.iter().for_each(|id| listener(id))));
    }
    fn set_source_wait_listener(&self, listener: iface_event::SourceWaitListener) {
        self.state.with(|s| s.source_listener = Some(listener));
    }
    fn register_source_wait(
        &self,
        activity: &ObjectId,
        sources: &[iface_event::EventSource],
    ) -> Result<iface_event::SourceWait, EventError> {
        if sources.is_empty() {
            return Err(EventError::Storage);
        }
        let sources = source_waits::unique_sources(sources);
        let activity = activity.clone();
        self.state.with(|s| {
            if s.source_listener.is_none() {
                return Err(EventError::Storage);
            }
            let wait = s.source_waits.register(activity, sources)?;
            s.refresh_source_counters(&wait, true);
            Ok(wait)
        })
    }
    fn remove_source_wait(&self, wait: &iface_event::SourceWait) {
        self.state.with(|s| {
            // Publication consumes the whole registration before notifying the
            // dispatcher. Its subsequent withdrawal cannot change any counter.
            if s.source_waits.remove(wait) {
                s.refresh_source_counters(wait, false);
            }
        });
    }
    fn set_match_batch_listener(&self, listener: iface_event::MatchBatchListener) {
        self.set_match_batch_interest(None, listener);
    }

    fn set_match_batch_interest(
        &self,
        interest: Option<Arc<AtomicBool>>,
        listener: iface_event::MatchBatchListener,
    ) {
        self.state.with(|s| {
            s.match_interest = interest;
            s.listener = Some(listener);
        });
    }
    fn set_agent_subscriptions(&self, graph: Option<Arc<dyn iface_event::AgentSubscriptions>>) {
        let turn = self.subscription_turn();
        self.install_subscription(turn, |s| {
            for sub in s.owners.values().flatten() {
                sub.update_graph(s.agent_subscriptions.as_deref(), false);
                sub.update_graph(graph.as_deref(), true);
            }
            s.agent_subscriptions = graph;
        });
    }
    fn subscribe(&self, sub: Subscription) -> Result<(), EventError> {
        self.commit_subscription(self.add_subscription(sub).map(|_| ()))
    }
    fn unsubscribe(&self, id: &ObjectId) -> Result<(), EventError> {
        self.commit_subscription(self.delete_subscription(id))
    }
    fn set_direct_calls(&self, calls: Weak<dyn iface_event::direct::DirectAgentCalls>) {
        self.direct_calls.with(|slot| *slot = Some(calls));
    }

    fn direct_calls(&self) -> Option<Arc<dyn iface_event::direct::DirectAgentCalls>> {
        self.direct_calls.with(|slot| slot.as_ref()?.upgrade())
    }

    fn reserve_direct(
        &self,
        owner: &ObjectId,
    ) -> Result<iface_event::WakePermit, iface_event::direct::DirectFallback> {
        let lane = iface_event::wake_partition(owner);
        self.partition(lane, |p| p.reserve_direct(owner, 1 << lane))
    }

    fn deliver_direct(
        &self,
        owner: &ObjectId,
        event: &Arc<Event>,
        permit: &mut iface_event::WakePermit,
    ) -> Result<(), iface_event::direct::DirectFallback> {
        use iface_event::direct::DirectFallback::*;
        // Causal tracing includes the receiver's complete activity lifecycle.
        // Keep the ordinary route whenever a consumer needs those records.
        if self.turns.is_some() {
            return Err(Observed);
        }
        self.state.with(|s| {
            if s.wake_probe.is_some()
                || s.trace.as_ref().is_some_and(|t| t.sink.enabled())
                || s.observes_matches()
                || s.observes_kind("activity.state")
                || s.source_waits.observes(&event.kind, &event.source)
            {
                return Err(Observed);
            }
            let broadcast = s.prepare_broadcast(event);
            let group = s.broadcast.as_ref().filter(|_| broadcast);
            let mut counts = s.counts;
            let matched = index::matching(
                s.index.as_deref(),
                &s.linear,
                &mut counts,
                event,
                group.map(|b| b.regular.as_ref()),
            );
            let [sub] = matched.as_slice() else {
                return Err(Observed);
            };
            if sub.owner.as_ref() != owner
                || sub.delivery != Delivery::Wake
                || sub.filter.semantic.is_some()
            {
                return Err(Observed);
            }
            if s.waiting_for_route(sub, &event.source, Publisher::Activity(None)) {
                return Err(Queued);
            }
            let sequence = s.sequence.checked_add(1).ok_or(WouldWait)?;
            let part = iface_event::wake_partition(owner);
            s.wakes.with(part, |p| p.commit_direct(owner, permit))?;
            s.sequence = sequence;
            s.counts = counts;
            if let Some(group) = group {
                s.counts.dropped += group.publish(sequence, event.clone(), s.inbox_limit);
            }
            Ok(())
        })
    }

    fn publish(&self, event: Event) -> Result<Vec<Candidate>, EventError> {
        match self.publish_event(Envelope::Owned(event), Publisher::Kernel)? {
            ActivityPublication::Published(candidates) => Ok(candidates),
            ActivityPublication::AtCapacity => unreachable!("kernel wakes are lossless"),
        }
    }

    fn publish_activity(
        &self,
        event: &Event,
        capacity: Option<&CapacityNotice>,
    ) -> Result<ActivityPublication, EventError> {
        self.publish_event(Envelope::Borrowed(event), Publisher::Activity(capacity))
    }
    fn publish_shared_activity(
        &self,
        event: &Arc<Event>,
        capacity: Option<&CapacityNotice>,
    ) -> Result<ActivityPublication, EventError> {
        self.publish_event(Envelope::Shared(event), Publisher::Activity(capacity))
    }
    fn publish_with(
        &self,
        mut event: Event,
        detail: &dyn Fn(&mut Event),
    ) -> Result<Vec<Candidate>, EventError> {
        EventTrace::admit_names(&event);
        let unobserved = self.update(|s| {
            if s.observes_kind(&event.kind) {
                return false;
            }
            s.counts.index_lookups += 1;
            if let Some(trace) = s.trace.as_ref().filter(|t| t.sink.enabled()) {
                trace.write(&mut s.samples, trace.produced(&event));
            }
            true
        });
        if unobserved {
            Ok(Vec::new())
        } else {
            detail(&mut event);
            self.publish(event)
        }
    }
    fn resolve(&self, candidate: Candidate, matches: bool) -> Result<(), EventError> {
        self.decide(
            candidate,
            if matches {
                Decision::Match
            } else {
                Decision::Reject
            },
        )
    }
    fn drain_with_overflow(&self, owner: &ObjectId, mode: Delivery, limit: usize)
        -> (Vec<Event>, bool)
    {
        let begin = self.turns.as_ref().map_or(0, |p| p.now_ns());
        let (pending, lost) = self.partition(iface_event::wake_partition(owner), |q| {
            let pending = core::iter::from_fn(|| q.take(owner, mode)).take(limit).collect::<Vec<_>>();
            let lost = mode == Delivery::Inbox && limit != 0 && q.take_overflow(owner);
            (pending, lost)
        });
        let result: Vec<_> = pending.into_iter()
            .map(|pending| Arc::unwrap_or_clone(pending.into_delivery()))
            .collect();
        if let (Some(p), Some(first)) = (&self.turns, result.first()) {
            p.span(
                "inbox",
                &first.id,
                Some(owner),
                begin,
                p.now_ns(),
                result.len() as u64,
            );
        }
        (result, lost)
    }
    fn remove_owner(&self, owner: &ObjectId) {
        let _ = self.retire_owner(owner);
    }
}
