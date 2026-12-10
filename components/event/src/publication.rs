//! Preparation is ordered by source. Subscription edits copy a live routing
//! snapshot only while another carrier is using it. Structural publishers hold
//! the affected delivery partitions in numeric order through credit and insertion.
use super::*;

type Published = Result<ActivityPublication, EventError>;
pub(super) type SourceNotice = (
    iface_event::SourceWaitListener,
    Vec<iface_event::SourceWait>,
);
type Commit = ((Published, Option<SourceNotice>), PostCommit);

#[repr(align(64))]
struct Source(ThreadLock<SourceState>);

#[derive(Default)]
struct SourceState {
    counts: iface_event::DeliveryCounts,
    single: Option<SingleMatch>,
    // Weak snapshots let writers edit a uniquely owned index without cloning it.
    // Admission still checks its identity under EventState before committing.
    routing: Option<(alloc::sync::Weak<Index>, alloc::sync::Weak<index::Linear>)>,
}

// One bounded entry per source partition. Only structural fields affect matching.
// A weak index identity is sufficient while holding EventState: an indexed edit
// must dissociate the weak reference or publish a different Arc.
struct SingleMatch {
    index: alloc::sync::Weak<Index>,
    kind: String,
    source: ObjectId,
    related: Option<ObjectId>,
    route: member::Route,
}

impl SingleMatch {
    fn new(index: &Arc<Index>, event: &Event, route: &member::Route) -> Option<Self> {
        // The cache must not retain large caller-supplied labels after unsubscribe.
        const MAX_LABEL_BYTES: usize = 64;
        if !event.attributes.is_empty() || event.related.len() > 1
            || event.kind.len() > MAX_LABEL_BYTES || event.source.kind.len() > MAX_LABEL_BYTES
            || route.owner.kind.len() > MAX_LABEL_BYTES
            || route.id.custom_kind.as_deref().is_some_and(|kind| kind.len() > MAX_LABEL_BYTES)
            || event.related.first().is_some_and(|id| id.kind.len() > MAX_LABEL_BYTES)
        {
            return None;
        }
        Some(Self {
            index: Arc::downgrade(index),
            kind: event.kind.clone(),
            source: event.source.clone(),
            related: event.related.first().cloned(),
            route: route.clone(),
        })
    }

    fn matches(&self, event: &Event) -> bool {
        event.attributes.is_empty() && self.kind == event.kind && self.source == event.source
            && self.related.as_slice() == event.related.as_slice()
    }

    fn current(&self, state: &EventState) -> bool {
        state.index.as_ref().is_some_and(|index| Arc::as_ptr(index) == self.index.as_ptr())
    }
}

pub(super) struct Sources(alloc::boxed::Box<[Source]>);

impl Sources {
    pub fn new() -> Self {
        Self(
            (0..iface_event::WAKE_PARTITIONS)
                .map(|_| Source(ThreadLock::new(Default::default())))
                .collect(),
        )
    }

    pub fn with_source<R>(&self, owner: &ObjectId, f: impl FnOnce() -> R) -> R {
        self.0[iface_event::wake_partition(owner)].0.with(|_| f())
    }

    pub fn add_counts(&self, total: &mut iface_event::DeliveryCounts) {
        for source in &self.0 {
            source.0.with(|c| {
                total.index_lookups += c.counts.index_lookups;
                total.linear_tests += c.counts.linear_tests;
            });
        }
    }
}

struct Routing {
    index: Option<Arc<Index>>,
    linear: Arc<index::Linear>,
}

impl Routing {
    fn current(&self, state: &EventState) -> bool {
        match (&self.index, &state.index) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => Arc::ptr_eq(&self.linear, &state.linear),
            _ => false,
        }
    }
}

struct Insertion {
    sequence: u64,
    group: Pending,
    coalesce: bool,
    limit: usize,
    trace: Option<Arc<EventTrace>>,
    probe: Option<iface_event::WakeDeliveryProbe>,
    effects: PostCommit,
}

struct FanoutOptions {
    sequence: u64,
    coalesce: bool,
    limit: usize,
    probe: Option<iface_event::WakeDeliveryProbe>,
    trace: Option<Arc<EventTrace>>,
    listener: Option<iface_event::DeliveryListener>,
    receiver: Option<iface_event::WakeReceiverNotice>,
}

enum FanoutAdmission {
    Returned(Published),
    Insert(FanoutOptions),
}

enum Admission {
    Returned(Published),
    Insert(Insertion),
}

impl<L: Locked<EventState>> EventBus<L> {
    pub(super) fn commit_publication(
        &self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
    ) -> Commit {
        let Some(sources) = &self.publication else {
            return self.commit_update(|s| s.publish_and_wake(event, publisher, None));
        };
        let source = &sources.0[iface_event::wake_partition(&event.source)];
        source.0.with(|source| {
            let mut envelope = Some(event);
            if let Some(single) = source.single.as_ref()
                && single.matches(envelope.as_ref().unwrap())
                && let Some((result, effects)) = self.single_delivery(
                    &mut envelope, publisher, |s| single.current(s), &single.route,
                )
            {
                source.counts.index_lookups += 1;
                return ((result, None), effects);
            }
            let event = envelope.expect("uncommitted structural publication");
            let cached = source.routing.as_ref().and_then(|(index, linear)| {
                Some(Routing { index: Some(index.upgrade()?), linear: linear.upgrade()? })
            });
            let routing = cached.unwrap_or_else(|| self.state.with(|s| {
                source.routing = s.index.as_ref().map(|i| {
                    (Arc::downgrade(i), Arc::downgrade(&s.linear))
                });
                Routing { index: s.index.clone(), linear: s.linear.clone() }
            }));
            let total = &mut source.counts;
            if routing
                .index
                .as_ref()
                .is_some_and(|i| broadcast::may_share(i, &event))
            {
                // Installing shared inbox history also attaches the individual readers.
                return self.commit_update(|s| s.publish_and_wake(event, publisher, None));
            }
            let mut cost = Default::default();
            let matched = index::matching(
                routing.index.as_deref(),
                &routing.linear,
                &mut cost,
                &event,
                None,
            );
            let shared;
            let event = if matched.len() > 1 && matched.iter().all(|r| r.filter.semantic.is_none())
            {
                shared = event.into_shared();
                if let Some(result) = self.structural_fanout(&shared, publisher, &routing, &matched)
                {
                    total.index_lookups += cost.index_lookups;
                    total.linear_tests += cost.linear_tests;
                    return result;
                }
                Envelope::Shared(&shared)
            } else {
                event
            };
            let mut event = Some(event);
            if let [route] = matched.as_slice() && route.filter.semantic.is_none() {
                if let Some(index) = &routing.index {
                    source.single = SingleMatch::new(index, event.as_ref().unwrap(), route);
                }
                if let Some((result, effects)) =
                    self.single_delivery(&mut event, publisher, |s| routing.current(s), route)
                {
                    total.index_lookups += cost.index_lookups;
                    total.linear_tests += cost.linear_tests;
                    return ((result, None), effects);
                }
            }
            let event = event.expect("uncommitted publication");
            self.commit_update(|s| {
                let current = routing.current(s);
                if !current {
                    source.routing = None;
                }
                let matches = current.then(|| {
                    total.index_lookups += cost.index_lookups;
                    total.linear_tests += cost.linear_tests;
                    matched
                });
                s.publish_and_wake(event, publisher, matches)
            })
        })
    }

    fn structural_fanout(
        &self,
        event: &Arc<Event>,
        publisher: Publisher<'_>,
        routing: &Routing,
        routes: &index::Matches<'_>,
    ) -> Option<Commit> {
        let partitions = self.partitions.as_ref()?;
        let mut sorted = routes.clone();
        sorted.sort_unstable_by(|a, b| {
            (&a.owner, a.delivery, &a.id).cmp(&(&b.owner, b.delivery, &b.id))
        });
        let mut groups = SmallVec::<[(usize, Destination, Pending); 2]>::new();
        let mut mask = 0;
        for same in sorted.chunk_by(|a, b| a.owner == b.owner && a.delivery == b.delivery) {
            let route = same[0];
            let part = iface_event::wake_partition(&route.owner);
            mask |= 1 << part;
            let mut pending = Pending::new(event.clone());
            for sub in same {
                pending.accept(&sub.id, sub.coalesce, Decision::Match);
            }
            groups.push((
                part,
                Destination {
                    owner: route.owner.clone(),
                    mode: route.delivery,
                },
                pending,
            ));
        }
        partitions.with_destinations(mask, |queues| {
            // The opposite edge (subscription edits -> delivery partition)
            // already exists. A failed try releases every partition first.
            let options = self.state.try_with(|s| {
                if !routing.current(s)
                    || s.observes_matches()
                    || s.source_waits.observes(&event.kind, &event.source)
                    || routes
                        .iter()
                        .any(|r| s.waiting_for_route(r, &event.source, publisher))
                {
                    return None;
                }
                let Some(sequence) = s.sequence.checked_add(1) else {
                    return Some(FanoutAdmission::Returned(Err(EventError::Exhausted)));
                };
                if let Publisher::Activity(watch) = publisher {
                    for (part, dest, group) in &groups {
                        if dest.mode == Delivery::Wake
                            && !queues.at(*part).admits(
                                &dest.owner,
                                s.coalescing.then_some(group),
                                0,
                                1,
                                s.inbox_limit.max(1),
                                watch,
                            )
                        {
                            return Some(FanoutAdmission::Returned(Ok(
                                ActivityPublication::AtCapacity,
                            )));
                        }
                    }
                }
                s.sequence = sequence;
                Some(FanoutAdmission::Insert(FanoutOptions {
                    sequence,
                    coalesce: s.coalescing,
                    limit: s.inbox_limit,
                    probe: s.wake_probe.clone(),
                    trace: s.trace.clone(),
                    listener: s.delivery_listener.clone(),
                    receiver: s.wake_receiver.clone(),
                }))
            })??;
            let FanoutOptions {
                sequence,
                coalesce,
                limit,
                probe,
                trace,
                listener,
                receiver,
            } = match options {
                FanoutAdmission::Insert(options) => options,
                FanoutAdmission::Returned(result) => {
                    return Some(((result, None), PostCommit::default()));
                }
            };
            let mut owners = Vec::new();
            let mut wakes = 0;
            let mut samples = Vec::new();
            let trace = trace.filter(|t| t.sink.enabled());
            if let Some(t) = &trace {
                t.publication(
                    &mut samples,
                    event,
                    routes.iter().map(|r| r.id.trace_id()),
                    None,
                );
            }
            for (part, dest, group) in groups {
                let queue = queues.at(part);
                if dest.mode == Delivery::Inbox && limit == 0 {
                    queue.discard_inbox(dest.owner);
                    continue;
                }
                if let Some(owner) = queue.watched.take(dest.owner.as_ref()) {
                    owners.push(owner);
                }
                if dest.mode == Delivery::Wake {
                    if receiver.is_some() && queue.first().is_none() {
                        wakes |= 1 << part;
                    }
                    if let Some(probe) = &probe {
                        probe(event, &dest.owner);
                    }
                }
                if let Some(t) = &trace {
                    t.delivery(&mut samples, event, &dest.owner);
                }
                let merged = queue.insert(dest, sequence, group, coalesce, limit);
                queue.structural_merges += u64::from(merged);
            }
            let effects = PostCommit {
                deliveries: listener.filter(|_| !owners.is_empty()).map(|f| (f, owners)),
                wakes: receiver.filter(|_| wakes != 0).map(|f| (f, wakes)),
                samples: trace
                    .filter(|_| !samples.is_empty())
                    .map(|t| (t.sink.clone(), samples)),
                ..PostCommit::default()
            };
            Some((
                (Ok(ActivityPublication::Published(Vec::new())), None),
                effects,
            ))
        })
    }

    fn single_delivery(
        &self,
        envelope: &mut Option<Envelope<'_>>,
        publisher: Publisher<'_>,
        current: impl FnOnce(&EventState) -> bool,
        route: &member::Route,
    ) -> Option<(Published, PostCommit)> {
        let part = iface_event::wake_partition(&route.owner);
        self.partitions.as_ref()?.with(part, |queue| {
            // Writers can hold EventState while acquiring a partition. Never
            // wait for them with this partition held. Revalidate everything
            // before consuming credit, the sequence, or the caller's event.
            let admitted = self.state.try_with(|s| {
                let event = envelope.as_ref().unwrap();
                if !current(s)
                    || s.observes_matches()
                    || s.source_waits.observes(&event.kind, &event.source)
                    || s.waiting_for_route(route, &event.source, publisher)
                {
                    return None;
                }
                let Some(sequence) = s.sequence.checked_add(1) else {
                    return Some(Admission::Returned(Err(EventError::Exhausted)));
                };
                let event = envelope.take().unwrap().into_shared();
                let mut group = Pending::new(event);
                group.accept(&route.id, route.coalesce, Decision::Match);
                if route.delivery == Delivery::Wake
                    && let Publisher::Activity(watch) = publisher
                    && !queue.admits(
                        &route.owner,
                        s.coalescing.then_some(&group),
                        0,
                        1,
                        s.inbox_limit.max(1),
                        watch,
                    )
                {
                    return Some(Admission::Returned(Ok(ActivityPublication::AtCapacity)));
                }
                s.sequence = sequence;
                let mut effects = PostCommit::default();
                if route.delivery == Delivery::Wake && queue.first().is_none() {
                    effects.wakes = s.wake_receiver.clone().map(|receive| (receive, 1 << part));
                }
                if (route.delivery == Delivery::Wake || s.inbox_limit != 0)
                    && let Some(owner) = queue.watched.take(&route.owner)
                {
                    effects.deliveries = s
                        .delivery_listener
                        .clone()
                        .map(|notify| (notify, alloc::vec![owner]));
                }
                Some(Admission::Insert(Insertion {
                    sequence,
                    group,
                    coalesce: s.coalescing,
                    limit: s.inbox_limit,
                    trace: s.trace.clone(),
                    probe: s.wake_probe.clone(),
                    effects,
                }))
            })??;
            let insertion = match admitted {
                Admission::Returned(result) => return Some((result, PostCommit::default())),
                Admission::Insert(insertion) => insertion,
            };
            let Insertion {
                sequence,
                group,
                coalesce,
                limit,
                trace,
                probe,
                mut effects,
            } = insertion;
            let traced = trace
                .filter(|t| t.sink.enabled())
                .map(|t| (t, group.event.clone()));
            if route.delivery == Delivery::Inbox && limit == 0 {
                queue.discard_inbox(route.owner.clone());
            } else {
                if route.delivery == Delivery::Wake
                    && let Some(probe) = probe
                {
                    probe(&group.event, &route.owner);
                }
                let dest = Destination {
                    owner: route.owner.clone(),
                    mode: route.delivery,
                };
                let merged = queue.insert(dest, sequence, group, coalesce, limit);
                queue.structural_merges += u64::from(merged);
            }
            if let Some((trace, event)) = traced {
                let mut samples = Vec::new();
                trace.publication(
                    &mut samples,
                    &event,
                    core::iter::once(route.id.trace_id()),
                    None,
                );
                if route.delivery == Delivery::Wake || limit != 0 {
                    trace.delivery(&mut samples, &event, &route.owner);
                }
                if !samples.is_empty() {
                    effects.samples = Some((trace.sink.clone(), samples));
                }
            }
            Some((Ok(ActivityPublication::Published(Vec::new())), effects))
        })
    }
}

impl EventState {
    pub(super) fn publish_and_wake(
        &mut self,
        event: Envelope<'_>,
        publisher: Publisher<'_>,
        matches: Option<index::Matches<'_>>,
    ) -> (Published, Option<SourceNotice>) {
        let key = self
            .source_waits
            .observes(&event.kind, &event.source)
            .then(|| (event.kind.clone(), event.source.clone()));
        let result = self.publish(event, publisher, matches);
        let wake = key
            .filter(|_| matches!(result, Ok(ActivityPublication::Published(_))))
            .and_then(|(kind, source)| {
                let waits = self.source_waits.take(&kind, &source);
                if waits.is_empty() {
                    return None;
                }
                for wait in &waits {
                    self.refresh_source_counters(wait, false);
                }
                Some((self.source_listener.clone()?, waits))
            });
        (result, wake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::support::{bus, event, id, sub};

    #[test]
    fn repeated_structural_publication_rechecks_attributes_related_and_rebinding() {
        use iface_event::{Attribute, ObjectScope};
        use iface_kernel::Value;
        let bus = bus(16);
        let source = id("source", 2);
        let related = id("object", 3);
        let owner = id("agent", 4);
        let other = id("agent", 5);
        let mut sole = sub(1, &owner, Delivery::Inbox);
        sole.filter.scope = ObjectScope::Related(related.clone());
        bus.subscribe(sole.clone()).unwrap();
        let sample = |n| {
            let mut e = event(n, "change", &source);
            e.related.push(related.clone());
            e
        };
        bus.publish(sample(40)).unwrap();
        bus.publish(sample(41)).unwrap();
        let part = iface_event::wake_partition(&source);
        assert!(bus.publication.as_ref().unwrap().0[part].0.with(|s| s.single.is_some()));
        assert_eq!(bus.drain(&owner, Delivery::Inbox, 8).len(), 2);
        let mut extra = sub(2, &other, Delivery::Inbox);
        let filter = Attribute { name: "load".into(), value: Value::U64(7) };
        extra.filter.attributes.push(filter.clone());
        bus.subscribe(extra).unwrap();
        bus.publish(sample(42)).unwrap();
        let mut changed = sample(43);
        changed.attributes.push(filter);
        bus.publish(changed).unwrap();
        assert_eq!(bus.drain(&other, Delivery::Inbox, 8).len(), 1);
        let mut changed = sample(44);
        changed.related.clear();
        bus.publish(changed).unwrap();
        assert_eq!(bus.drain(&owner, Delivery::Inbox, 8).len(), 2);
        bus.unsubscribe(&sole.id).unwrap();
        sole.owner = other.clone();
        bus.subscribe(sole).unwrap();
        bus.publish(sample(45)).unwrap();
        assert!(bus.drain(&owner, Delivery::Inbox, 8).is_empty());
        assert_eq!(bus.drain(&other, Delivery::Inbox, 8)[0].id, id("event",45));
    }

    #[test]
    fn revoked_snapshot_cannot_deliver_or_keep_its_predicate_registered() {
        let bus = bus(2);
        let source = id("source", 2);
        let prior = id("agent", 4);
        let next = id("agent", 5);
        let first = sub(1, &prior, Delivery::Inbox);
        let second = sub(2, &prior, Delivery::Inbox);
        bus.subscribe(first.clone()).unwrap();
        bus.subscribe(second.clone()).unwrap();
        bus.publish(event(40, "change", &source)).unwrap();
        assert_eq!(bus.drain(&prior, Delivery::Inbox, 2).len(), 1);
        let routing = bus.state.with(|s| Routing {
            index: s.index.clone(),
            linear: s.linear.clone(),
        });
        let mut row = Some(Envelope::Owned(event(41, "change", &source)));
        let routes = index::matching(
            routing.index.as_deref(),
            &routing.linear,
            &mut Default::default(),
            row.as_ref().unwrap(),
            None,
        );
        bus.unsubscribe(&first.id).unwrap();
        bus.unsubscribe(&second.id).unwrap();
        assert!(bus.state.with(|s| s.predicates.is_empty()));
        bus.subscribe(sub(1, &next, Delivery::Inbox)).unwrap();
        assert!(
            bus.single_delivery(&mut row, Publisher::Kernel, |s| routing.current(s), routes[0])
                .is_none()
        );
        bus.publish_event(row.unwrap(), Publisher::Kernel).unwrap();
        assert!(bus.drain(&prior, Delivery::Inbox, 2).is_empty());
        assert_eq!(bus.drain(&next, Delivery::Inbox, 2)[0].id, id("event", 41));
    }
}
