use crate::{EventBus, EventState};
use std::{vec, vec::Vec};
#[path = "../test_support/mod.rs"]
pub(super) mod support;

use iface_event::{
    Attribute, Cause, Delivery, EventError, Events, Filter, MESSAGE_KIND, ObjectScope, Subscription,
};
use iface_event::{Decision, SEMANTIC_UNCHECKED};
use iface_kernel::Value;
use support::*;

use iface_event::PartitionedWakes;
use iface_object::ObjectId;
use std::sync::Arc;

trait ReadWake: PartitionedWakes {
    fn take_partition(&self, partition: usize) -> Option<(ObjectId, Arc<iface_event::Event>)> {
        let (owner, event, _permit) = self.reserve_shared_wake(partition, &Default::default())?;
        Some((Arc::unwrap_or_clone(owner), event))
    }

    fn take_shared(&self) -> Option<(ObjectId, Arc<iface_event::Event>)> {
        self.take_partition(self.oldest_partition(0, 0)?)
    }

    fn take_wake(&self) -> Option<(ObjectId, iface_event::Event)> {
        self.take_shared().map(|(owner, event)| (owner, Arc::unwrap_or_clone(event)))
    }
}
impl<T: PartitionedWakes + ?Sized> ReadWake for T {}

#[test]
fn independent_sources_progress_while_single_and_fanout_deliveries_are_held() {
    for receivers in [1, 2, 64] {
        independent_delivery(receivers);
    }
}

fn independent_delivery(receivers: usize) {
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::Duration;

    let bus = Arc::new(bus(8));
    let sources = [id("object", 1), id("object", 2)];
    let owners = [id("agent", 5), id("agent", 6)];
    // Keep the blocked source on one partition, including above the shared
    // inbox threshold, so the second source has a disjoint destination.
    let extras: Vec<_> = (1..receivers)
        .map(|i| id("agent", 5 + (i * iface_event::WAKE_PARTITIONS) as u128))
        .collect();
    for (i, (source, owner)) in sources.iter().zip(&owners).enumerate() {
        let mut route = sub(i as u128 + 10, owner, Delivery::Wake);
        route.filter.scope = ObjectScope::Source(source.clone());
        bus.subscribe(route).unwrap();
    }
    for (i, extra) in extras.iter().enumerate() {
        let mut route = sub(12 + i as u128, extra, Delivery::Wake);
        route.filter.scope = ObjectScope::Source(sources[0].clone());
        bus.subscribe(route).unwrap();
    }
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, entered_rx) = mpsc::channel();
    let held = release.clone();
    bus.observe_wake_deliveries(Some(Arc::new(move |event, owner| {
        if event.id.random == 1 && owner.random == 5 {
            entered.send(()).unwrap();
            let (flag, notify) = &*held;
            drop(notify.wait_while(flag.lock().unwrap(), |ready| !*ready).unwrap());
        }
    })));
    let (finished, finished_rx) = mpsc::channel();
    let wait = Duration::from_secs(5);
    let progressed = std::thread::scope(|scope| {
        scope.spawn(|| bus.publish(event(1, "change", &sources[0])).unwrap());
        let started = entered_rx.recv_timeout(wait);
        scope.spawn(|| {
            bus.publish(event(2, "change", &sources[1])).unwrap();
            finished.send(()).unwrap();
        });
        let progressed = finished_rx.recv_timeout(wait);
        let (flag, notify) = &*release;
        *flag.lock().unwrap() = true;
        notify.notify_all();
        (started, progressed)
    });
    assert_eq!(progressed, (Ok(()), Ok(())));
    for extra in extras {
        assert_eq!(bus.drain(&extra, Delivery::Wake, 8)[0].source, sources[0]);
    }
    for (i, owner) in owners.iter().enumerate() {
        assert_eq!(bus.drain(owner, Delivery::Wake, 8)[0].source, sources[i]);
    }
}

#[test]
fn fanout_credit_failure_leaves_every_other_partition_unchanged() {
    let bus = bus(1);
    let owners = [id("agent", 1), id("agent", 2)];
    for (n, owner) in owners.iter().enumerate() {
        bus.subscribe(sub(n as u128, owner, Delivery::Wake)).unwrap();
    }
    let source = id("object", 1);
    let first = event(1, "change", &source);
    let next = event(2, "change", &source);
    bus.publish(first.clone()).unwrap();
    assert_eq!(bus.drain(&owners[0], Delivery::Wake, 1), [first.clone()]);
    assert!(matches!(bus.publish_activity(&next, None).unwrap(), iface_event::ActivityPublication::AtCapacity));
    assert!(bus.drain(&owners[0], Delivery::Wake, 1).is_empty());
    assert_eq!(bus.drain(&owners[1], Delivery::Wake, 1), [first]);
    assert!(matches!(bus.publish_activity(&next, None).unwrap(), iface_event::ActivityPublication::Published(_)));
    for owner in &owners {
        assert_eq!(bus.drain(owner, Delivery::Wake, 1), [next.clone()]);
    }
}

fn attr(name: &str, value: Value) -> Attribute {
    Attribute {
        name: name.into(),
        value,
    }
}

#[derive(Default)]
struct Window {
    enabled: core::sync::atomic::AtomicBool,
    samples: std::sync::Mutex<Vec<iface_measure::Record>>,
}
impl iface_platform::Clock for Window {
    fn now_ns(&self) -> u64 {
        77
    }
}
impl iface_measure::Measurements for Window {
    fn enable(&self, enabled: bool) {
        self.enabled
            .store(enabled, core::sync::atomic::Ordering::Release);
    }
    fn enabled(&self) -> bool {
        self.enabled.load(core::sync::atomic::Ordering::Acquire)
    }
    fn record(&self, row: iface_measure::Record) {
        self.samples.lock().unwrap().push(row);
    }
    fn drain(&self, _: u32, limit: usize) -> iface_measure::Batch {
        let mut all = self.samples.lock().unwrap();
        let n = limit.min(all.len());
        iface_measure::Batch {
            records: all.drain(..n).collect(),
            lost: 0,
        }
    }
}

fn measured_bus(limit: usize) -> (EventBus<HostLock>, std::sync::Arc<Window>) {
    use iface_platform::Locked;
    let bus = bus(limit);
    let window = std::sync::Arc::new(Window::default());
    bus.state.with(|s| {
        s.trace = Some(std::sync::Arc::new(crate::EventTrace {
            clock: window.clone(),
            current_cpu: || 2,
            sink: window.clone(),
        }))
    });
    (bus, window)
}

#[test]
fn counted_batch_traces_match_individual_publications_and_disabled_windows_never_visit_ids() {
    use iface_measure::Measurements;
    use iface_platform::Locked;
    let (bus, window) = measured_bus(1);
    let source = id("request", 19);
    let activity = id("model-caller-with-an-arbitrary-registered-type", u128::MAX);
    let counter = bus
        .unobserved_publications_for("model.progress", &source, &[])
        .unwrap();
    let numbers = [1, 2 << 71, u128::MAX];
    let unexpected =
        || std::iter::from_fn(|| panic!("unobserved batch derived a disabled or refused ID"));
    assert!(counter.count_events(3, &activity, &mut unexpected()));
    window.enable(true);
    assert!(counter.count_events(3, &activity, &mut numbers.into_iter()));
    let batch = window.drain(2, 4).records;
    assert_eq!(batch.len(), numbers.len());
    for number in numbers {
        let mut token = event(number, "model.progress", &source);
        token.cause = Some(Cause::Activity(activity.clone()));
        bus.publish(token).unwrap();
    }
    assert_eq!(window.drain(2, 4).records, batch);
    let mut observer = sub(7, &id("agent", 5), Delivery::Inbox);
    observer.filter.kind = Some("model.progress".into());
    bus.subscribe(observer).unwrap();
    assert!(!counter.count_events(3, &activity, &mut unexpected()));
    assert_eq!(
        bus.state.with(|s| s.source_counters.with(|sources| {
            sources
                .values()
                .filter_map(|s| s.upgrade())
                .map(|c| c.total())
                .sum::<u64>()
        })),
        6
    );
}

#[test]
fn measured_shared_and_single_delivery_preserve_order_and_never_record_refused_credit() {
    use iface_measure::Measurements;
    use iface_platform::Locked;
    let (bus, window) = measured_bus(1);
    window.enable(true);
    let source = id("source", 0);
    for n in 0..41 {
        let owner = id("agent", 40 - n);
        let mut route = sub(
            n,
            &owner,
            if n == 17 {
                Delivery::Wake
            } else {
                Delivery::Inbox
            },
        );
        route.filter.scope = ObjectScope::Source(source.clone());
        bus.subscribe(route).unwrap();
    }
    let sample = event(800, "change", &source);
    assert!(matches!(
        bus.publish_activity(&sample, None).unwrap(),
        iface_event::ActivityPublication::Published(_)
    ));
    assert!(bus.state.with(|s| s.broadcast.is_some()));
    let rows = window.drain(2, usize::MAX).records;
    assert_eq!(rows.len(), 83);
    assert_eq!(rows[0].kind, "event.produced");
    for (n, row) in rows[1..42].iter().enumerate() {
        assert_eq!(
            (row.kind, &row.object, &row.cause),
            (
                "event.matched",
                &Some(id("subscription", n as u128)),
                &Some(sample.id.clone())
            )
        );
    }
    for (n, row) in rows[42..].iter().enumerate() {
        assert_eq!(
            (row.kind, &row.object, &row.cause),
            (
                "event.delivered",
                &Some(id("agent", n as u128)),
                &Some(sample.id.clone())
            )
        );
    }
    assert!(matches!(
        bus.publish_activity(&event(801, "change", &source), None)
            .unwrap(),
        iface_event::ActivityPublication::AtCapacity
    ));
    assert!(window.drain(2, usize::MAX).records.is_empty());
    assert_eq!(bus.drain(&id("agent", 0), Delivery::Inbox, 3), [sample]);
}

#[test]
fn equal_filters_share_storage_until_the_last_owner_retires() {
    let mut state = EventState::new(8);
    let one = id("agent", 1);
    let two = id("agent", 2);
    let first = sub(3, &one, Delivery::Wake);
    let mut second = sub(4, &two, Delivery::Inbox);
    second.id.kind = "local-subscription".into();
    state.index_subscription(first.clone());
    state.index_subscription(second.clone());
    assert_eq!(state.predicates.len(), 1);
    assert_eq!(
        state
            .subscriptions
            .get(&crate::SubscriptionId::from(&second.id))
            .unwrap()
            .subscription(),
        second
    );
    state.remove_owner(&one);
    assert_eq!(state.predicates.len(), 1);
    state.forget_subscription(&second.id).unwrap();
    assert!(state.predicates.is_empty());
    assert!(state.owners.is_empty());
}

#[test]
fn typed_subscription_reads_project_the_route_and_keep_only_superseded_versions() {
    use crate::persistent::encode;
    use iface_object::{ObjectError, ObjectVersion};
    use iface_platform::Locked;
    use std::sync::Arc;

    let bus = Arc::new(bus(4));
    bus.state.with(|s| s.collect_subscriptions = Some(false));
    let provider = bus.provider().unwrap();
    let other = sub(1, &id("agent", 9), Delivery::Inbox);
    let original = Subscription::messages_to(other.id.clone(), id("agent", 8));
    let id = original.id.clone();
    let v1 = ObjectVersion {
        id: id.clone(),
        version: 1,
    };
    bus.subscribe(original.clone()).unwrap();
    assert!(bus.state.with(|s| s.previous.is_empty()));
    assert_eq!(provider.list().unwrap(), [v1.clone()]);
    assert_eq!(provider.update(&id, encode(&other).unwrap()).unwrap(), 2);
    assert_eq!(provider.update(&id, encode(&original).unwrap()).unwrap(), 3);
    assert_eq!(
        provider.read(&id, Some(1)).unwrap().data,
        encode(&original).unwrap()
    );
    let v2 = ObjectVersion {
        id: id.clone(),
        version: 2,
    };
    let pinned = provider.retain_version(&v2).unwrap();
    assert_eq!(pinned.read().unwrap().data, encode(&other).unwrap());
    assert_eq!(provider.current_version(&id).unwrap(), 3);
    assert_eq!(
        provider.read(&id, None).unwrap().data,
        encode(&original).unwrap()
    );
    assert_eq!(provider.read(&id, Some(0)), Err(ObjectError::NotFound));
    bus.retire_owner(&original.owner).unwrap();
    assert!(provider.list().unwrap().is_empty());
    assert!(bus.state.with(|s| s.previous.is_empty()));
    bus.subscribe(other.clone()).unwrap();
    assert_eq!(provider.current_version(&id).unwrap(), 1);
    assert_eq!(pinned.read().unwrap().data, encode(&other).unwrap());
}

#[test]
fn collecting_subscription_history_retains_two_revisions_and_external_handles() {
    use crate::persistent::encode;
    use iface_object::{ObjectError, ObjectVersion};
    use iface_platform::Locked;
    use std::sync::Arc;

    let bus = Arc::new(bus(4));
    bus.state.with(|s| s.collect_subscriptions = Some(true));
    let provider = bus.provider().unwrap();
    let sub = sub(1, &id("agent", 9), Delivery::Inbox);
    let data = encode(&sub).unwrap();
    bus.subscribe(sub.clone()).unwrap();
    let pin = provider
        .retain_version(&ObjectVersion {
            id: sub.id.clone(),
            version: 1,
        })
        .unwrap();
    for version in 2..=12 {
        assert_eq!(provider.update(&sub.id, data.clone()).unwrap(), version);
        assert_eq!(
            provider.read(&sub.id, Some(version - 1)).unwrap().data,
            data
        );
        assert_eq!(
            provider.read(&sub.id, Some(version - 2)),
            Err(ObjectError::NotFound)
        );
    }
    assert_eq!(pin.read().unwrap().data, data);
}

#[test]
fn publication_and_source_waits_do_not_acquire_a_subscription_mutation_turn() {
    use std::{sync::Arc, thread};
    let bus = bus(4);
    let subscription = sub(1, &id("agent", 2), Delivery::Inbox);
    let message = event(1, "change", &id("object", 7));
    thread::scope(|scope| {
        let turn = bus.subscription_turn();
        let write = scope.spawn(|| bus.subscribe(subscription.clone()));
        assert!(bus.matching(&message).is_empty());
        // A subscription mutation already owns the writer turn. All in-memory
        // registration, both delivery paths, and withdrawal must finish here.
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = wakes.clone();
        bus.set_source_wait_listener(Arc::new(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        let source = iface_event::EventSource {
            kind: message.kind.clone(),
            source: message.source.clone(),
        };
        let counter = bus.unobserved_publications("change").unwrap();
        let first = bus
            .register_source_wait(&id("activity", 3), core::slice::from_ref(&source))
            .unwrap();
        assert!(!counter.is_unobserved());
        let wrong = event(2, "change", &id("object", 22));
        bus.publish(wrong).unwrap();
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Relaxed), 0);
        bus.publish_with(message.clone(), &|_| {}).unwrap();
        assert!(counter.is_unobserved());
        let second = bus
            .register_source_wait(&first.activity, &[source])
            .unwrap();
        bus.remove_source_wait(&first);
        assert!(!counter.is_unobserved());
        bus.remove_source_wait(&second);
        bus.publish(message.clone()).unwrap();
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Relaxed), 1);
        drop(turn);
        write.join().unwrap().unwrap();
        let turn = bus.subscription_turn();
        let delete = scope.spawn(|| bus.unsubscribe(&subscription.id));
        assert_eq!(bus.matching(&message), [subscription.id.clone()]);
        drop(turn);
        delete.join().unwrap().unwrap();
    });
    assert!(bus.matching(&message).is_empty());
}

#[test]
fn structural_wakes_share_one_payload_and_unobserved_batches_respect_the_index() {
    let events = bus(4);
    let counter = events.unobserved_publications("change").unwrap();
    assert!(counter.is_unobserved());
    for n in 1..=2 {
        let mut receiver = sub(n, &id("agent", n), Delivery::Wake);
        receiver.filter.kind = Some("change".into());
        events.subscribe(receiver).unwrap();
    }
    assert!(!counter.is_unobserved());
    events
        .publish(event(3, "change", &id("object", 4)))
        .unwrap();
    let first = events.take_shared().unwrap().1;
    let second = events.take_shared().unwrap().1;
    assert!(alloc::sync::Arc::ptr_eq(&first, &second));
    assert!(events.take_wake().is_none());
}

#[test]
fn partition_reservations_and_owner_drains_consume_the_same_deliveries() {
    let bus = bus(8);
    let a = id("agent", 1);
    let b = id("agent", 2);
    let collision = id("agent", 17);
    for owner in [&a, &b, &collision] {
        bus.subscribe(sub(owner.random, owner, Delivery::Wake))
            .unwrap();
    }
    let index = bus.partitioned_wakes().unwrap();
    let i = iface_event::wake_partition(&a);
    let j = iface_event::wake_partition(&b);
    assert_eq!(i, iface_event::wake_partition(&collision));
    assert_ne!(i, j);
    let first = event(91, "change", &a);
    let second = event(72, "change", &a);
    bus.publish(first.clone()).unwrap();
    bus.publish(second.clone()).unwrap();
    let oldest = index.first_sequence(i).unwrap();
    assert_eq!(index.first_sequence(j), Some(oldest));
    assert_eq!(index.take_partition(j).unwrap().1.as_ref(), &first);
    assert!(index.first_sequence(j).unwrap() > oldest);
    assert_eq!(bus.drain(&a, Delivery::Wake, 1), vec![first.clone()]);
    assert_eq!(index.first_sequence(i), Some(oldest));
    assert_eq!(bus.take_wake(), Some((collision.clone(), first)));
    bus.remove_owner(&collision);
    assert_eq!(index.first_sequence(i), index.first_sequence(j));
    let (owner, shared) = index.take_partition(i).unwrap();
    assert_eq!((owner, shared.as_ref()), (a, &second));
    assert_eq!(bus.take_wake(), Some((b, second)));
    for partition in [i, j, iface_event::WAKE_PARTITIONS] {
        assert!(index.first_sequence(partition).is_none());
        assert!(index.take_partition(partition).is_none());
    }
}

#[test]
fn automatic_routing_without_a_matcher_releases_wakes_in_order() {
    let bus = automatic_bus(4);
    let owner = id("agent", 7);
    let mut s = sub(1, &owner, Delivery::Wake);
    s.filter.semantic = Some("relevant".into());
    bus.subscribe(s).unwrap();
    for n in 1..=2 {
        let e = event(n, "change", &owner);
        bus.publish(e.clone()).unwrap();
        let (_, copy) = bus.take_wake().unwrap();
        assert_eq!(copy.id, e.id);
        assert!(
            copy.attributes
                .contains(&attr(SEMANTIC_UNCHECKED, Value::Bool(true)))
        );
    }
}

#[test]
fn matcher_gets_one_batch_and_unchecked_delivery_is_recipient_specific() {
    let bus = bus(4);
    let matcher = id("agent", 101);
    bus.bind_matcher(&matcher).unwrap();
    let a = id("agent", 1);
    let b = id("agent", 2);
    let c = id("agent", 3);
    bus.subscribe(sub(1, &a, Delivery::Inbox)).unwrap();
    for (n, owner) in [(2, &b), (3, &c)] {
        let mut s = sub(n, owner, Delivery::Wake);
        s.filter.semantic = Some("relevant".into());
        bus.subscribe(s).unwrap();
    }
    for n in 1..=2 {
        let original = event(n, "change", &a);
        assert!(bus.publish(original.clone()).unwrap().is_empty());
        let (recipient, notice) = bus.take_wake().unwrap();
        assert_eq!(recipient, matcher);
        assert!(bus.take_wake().is_none());
        let Value::U64(ticket) = notice.content else {
            panic!("batch ticket")
        };
        let batch = bus.take_batch(ticket).unwrap();
        assert!(bus.take_batch(ticket).is_none());
        assert_eq!(batch.indexed, 3);
        assert_eq!(batch.candidates.len(), 2);
        assert_eq!(*batch.event, original);
        assert_eq!(
            bus.pending_event(&batch.candidates[0]).as_deref(),
            Some(&original)
        );
        let reviewed = batch.candidates[0].clone();
        let mut candidates = batch.candidates.into_iter();
        bus.decide(
            candidates.next().unwrap(),
            if n == 1 {
                Decision::Match
            } else {
                Decision::Unchecked
            },
        )
        .unwrap();
        bus.decide(candidates.next().unwrap(), Decision::Reject)
            .unwrap();
        assert!(bus.pending_event(&reviewed).is_none());
        let (woken, mut delivered) = bus.take_wake().unwrap();
        assert_eq!(woken, b);
        if n == 2 {
            assert_eq!(
                delivered.attributes.pop(),
                Some(attr(SEMANTIC_UNCHECKED, Value::Bool(true)))
            );
        }
        assert_eq!(delivered, original);
        assert!(bus.take_wake().is_none());
        assert_eq!(bus.drain(&a, Delivery::Inbox, 1), [original]);
    }
}

#[test]
fn wildcard_judgment_does_not_request_another_judgment_about_its_own_activity() {
    let bus = bus(8);
    let owner = id("agent", 1);
    let matcher = id("agent", 2);
    bus.bind_matcher_with_scratch(&matcher, "context-scratch")
        .unwrap();
    let mut s = sub(1, &owner, Delivery::Inbox);
    s.filter.kind = None;
    s.filter.semantic = Some("interesting".into());
    bus.subscribe(s).unwrap();
    for (n, kind, source) in [
        (1, "activity.state", id("activity", 3)),
        (2, "model.progress", id("request", 4)),
        (3, "object.created", id("context-scratch", 5)),
    ] {
        let mut e = event(n, kind, &source);
        if n != 3 {
            e.related.push(matcher.clone());
        }
        bus.publish(e.clone()).unwrap();
        let delivery = bus.drain(&owner, Delivery::Inbox, 1).pop().unwrap();
        assert_eq!(delivery.id, e.id);
        assert!(
            delivery
                .attributes
                .contains(&attr(SEMANTIC_UNCHECKED, Value::Bool(true)))
        );
        assert!(bus.take_wake().is_none());
    }
    let mut external = event(4, "activity.state", &id("activity", 6));
    external.related.push(owner);
    bus.publish(external).unwrap();
    assert_eq!(bus.take_wake().unwrap().0, matcher);
}

#[test]
fn first_level_match_is_measured_even_when_semantic_resolution_rejects_delivery() {
    use iface_measure::{Batch, Measurements, Record};
    use iface_platform::{Clock, CpuId, Locked};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Probe(Mutex<Vec<Record>>);
    impl Clock for Probe {
        fn now_ns(&self) -> u64 {
            42
        }
    }
    impl Measurements for Probe {
        fn enable(&self, _: bool) {}
        fn record(&self, record: Record) {
            self.0.lock().unwrap().push(record);
        }
        fn drain(&self, _: CpuId, limit: usize) -> Batch {
            let mut all = self.0.lock().unwrap();
            let n = limit.min(all.len());
            Batch {
                records: all.drain(..n).collect(),
                lost: 0,
            }
        }
    }
    let probe = Arc::new(Probe::default());
    let bus = bus(1);
    bus.state
        .with(|s| *s = EventState::new(1).with_measurements(probe.clone(), || 2, probe.clone()));
    let mut traced = event(70, "change", &id("object", 2));
    traced.cause = Some(Cause::Activity(id("activity", 8)));
    assert!(bus.publish_with(traced.clone(), &|_| panic!("unobserved")).unwrap().is_empty());
    let record = probe.drain(2, 1).records.pop().unwrap();
    assert_eq!(record.object, Some(traced.id));
    assert_eq!(record.activity, Some(id("activity", 8)));
    assert_eq!(record.cause, record.activity);
    assert_eq!(record.kind, "event.produced");
    let mut subscription = sub(1, &id("agent", 2), Delivery::Wake);
    subscription.filter.semantic = Some("interesting".into());
    bus.subscribe(subscription.clone()).unwrap();
    let change = event(3, "change", &id("object", 4));
    let candidate = bus.publish_with(change.clone(), &|_| {}).unwrap().pop().unwrap();
    let samples = probe.drain(2, usize::MAX).records;
    assert_eq!(
        samples.iter().map(|r| r.kind).collect::<Vec<_>>(),
        ["event.produced", "event.matched"]
    );
    assert_eq!(samples[0].object.as_ref(), Some(&change.id));
    assert_eq!(samples[1].object, Some(subscription.id));
    assert_eq!(samples[1].cause, Some(change.id));
    assert_eq!(samples[1].cpu, 2);
    bus.resolve(candidate, false).unwrap();
    assert!(probe.drain(2, usize::MAX).records.is_empty());
    assert!(bus.take_wake().is_none());
}

#[test]
fn cached_unobserved_publications_track_subscription_changes_and_counts() {
    let bus = bus(8);
    let count = bus.unobserved_publications("change").unwrap();
    let activity = id("activity", 4);
    assert!(count.count_events(4, &activity, &mut (0..4)));
    let a = id("agent", 4);
    let spec = sub(8, &a, Delivery::Wake);
    let subscription = spec.id.clone();
    bus.subscribe(spec).unwrap();
    assert!(!count.count_events(9, &activity, &mut (4..13)));
    bus.unsubscribe(&subscription).unwrap();
    assert!(count.count_events(3, &activity, &mut (4..7)));
    assert_eq!(bus.delivery_counts().index_lookups, 7);
}

#[test]
fn source_scoped_publication_counters_ignore_other_sources() {
    let bus = bus(8);
    let owner = id("agent", 4);
    let first = id("activity", 10);
    let second = id("activity", 11);
    let first_counter = bus
        .unobserved_publications_for("change", &first, &[])
        .unwrap();
    let second_counter = bus
        .unobserved_publications_for("change", &second, &[])
        .unwrap();
    assert!(first_counter.is_unobserved());
    assert!(second_counter.is_unobserved());

    let source_subscription = Subscription {
        id: id("subscription", 20),
        owner: owner.clone(),
        filter: Filter {
            kind: Some("change".into()),
            scope: ObjectScope::Source(first.clone()),
            attributes: vec![attr("to", Value::Text("running".into()))],
            semantic: None,
        },
        delivery: Delivery::Wake,
        coalesce: false,
    };
    let source_id = source_subscription.id.clone();
    bus.subscribe(source_subscription).unwrap();
    assert!(!first_counter.is_unobserved());
    assert!(second_counter.is_unobserved());
    bus.unsubscribe(&source_id).unwrap();
    assert!(first_counter.is_unobserved());

    let wildcard = Subscription {
        id: id("subscription", 21),
        owner,
        filter: Filter {
            kind: None,
            scope: ObjectScope::Any,
            attributes: vec![attr("to", Value::Text("ready".into()))],
            semantic: None,
        },
        delivery: Delivery::Wake,
        coalesce: false,
    };
    let wildcard_id = wildcard.id.clone();
    bus.subscribe(wildcard).unwrap();
    assert!(!first_counter.is_unobserved());
    assert!(!second_counter.is_unobserved());
    bus.unsubscribe(&wildcard_id).unwrap();
    assert!(first_counter.is_unobserved());
    assert!(second_counter.is_unobserved());
}

use iface_platform::Locked;

#[test]
fn related_observations_remain_distinct_for_one_source() {
    let bus = bus(4);
    let source = id("context", 9);
    let relative = id("agent", 23);
    let owner = id("agent", 4);
    let mut subscription = sub(7, &owner, Delivery::Inbox);
    subscription.filter.kind = Some("change".into());
    subscription.filter.scope = ObjectScope::Related(relative.clone());
    let sub_id = subscription.id.clone();
    let observed = bus.unobserved_publications_for("change", &source, core::slice::from_ref(&relative)).unwrap();
    let others: Vec<_> = (0..300).map(|n| bus.unobserved_publications_for("change", &source, &[id("other", n)]).unwrap()).collect();
    bus.subscribe(subscription).unwrap();
    let empty = bus.unobserved_publications_for("change", &source, &[]).unwrap();
    assert!(empty.is_unobserved());
    assert!(others.iter().all(|c| c.is_unobserved()));
    assert!(!observed.is_unobserved());
    drop(others);
    let mut change = event(17, "change", &source);
    change.related.push(relative);
    bus.publish(change).unwrap();
    assert_eq!(bus.drain(&owner, Delivery::Inbox, 8).len(), 1);
    bus.unsubscribe(&sub_id).unwrap();
    assert!(observed.is_unobserved());
    assert!(empty.is_unobserved());
}

#[test]
fn source_counter_entry_is_removed_as_soon_as_its_last_handle_drops() {
    let bus = bus(4);
    let source = id("activity", 42);
    let counter = bus
        .unobserved_publications_for("change", &source, &[])
        .unwrap();
    assert_eq!(
        bus.state
            .with(|s| s.source_counters.with(|counters| counters.len())),
        1
    );

    drop(counter);

    assert!(
        bus.state
            .with(|s| s.source_counters.with(|counters| counters.is_empty()))
    );
}

#[test]
fn wake_backlog_diagnostics_track_current_and_max_per_owner() {
    let bus = bus(8);
    let owner = id("agent", 40);
    bus.subscribe(sub(40, &owner, Delivery::Wake)).unwrap();
    bus.publish(event(40, "change", &owner)).unwrap();
    let backlog = bus.wake_backlog();
    assert_eq!(backlog.len(), 1);
    assert_eq!(backlog[0].owner, owner);
    assert_eq!((backlog[0].pending, backlog[0].max_pending), (1, 1));

    bus.take_wake().unwrap();
    let backlog = bus.wake_backlog();
    assert_eq!((backlog[0].pending, backlog[0].max_pending), (0, 1));
}

#[test]
fn retiring_owner_discards_wake_backlog_diagnostics() {
    let bus = bus(4);
    let owner = id("agent", 41);
    bus.subscribe(sub(41, &owner, Delivery::Wake)).unwrap();
    bus.publish(event(41, "change", &owner)).unwrap();
    assert_eq!(bus.wake_backlog().len(), 1);

    bus.remove_owner(&owner);

    assert!(bus.wake_backlog().is_empty());
    assert!(bus.take_wake().is_none());
}

#[test]
fn matching_waiters_are_signaled_before_speculative_image_reads() {
    let bus = bus(4);
    let owner = id("agent", 10);
    bus.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    let calls = alloc::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let matches = calls.clone();
    bus.set_match_listener(alloc::sync::Arc::new(move |_| {
        matches.lock().unwrap().push("wake")
    }));
    let reads = calls.clone();
    bus.set_delivery_listener(alloc::sync::Arc::new(move |_| {
        reads.lock().unwrap().push("read")
    }));
    bus.watch_next_delivery(&owner);
    bus.publish(event(2, "change", &owner)).unwrap();
    assert_eq!(*calls.lock().unwrap(), ["wake", "read"]);
}

#[test]
fn delivery_watch_is_one_shot_for_both_lanes_and_can_reenter() {
    use alloc::sync::Arc;
    use std::sync::Mutex;
    for mode in [Delivery::Wake, Delivery::Inbox] {
        let events = Arc::new(bus(4));
        let owner = id("agent", 1);
        events.subscribe(sub(3, &owner, mode)).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let out = recorded.clone();
        let weak = Arc::downgrade(&events);
        events.set_delivery_listener(Arc::new(move |owners| {
            let bus = weak.upgrade().unwrap();
            assert!(owners.iter().all(|id| bus.has_pending_delivery(id)));
            out.lock().unwrap().extend(owners);
        }));
        events.watch_next_delivery(&owner);
        events.watch_next_delivery(&owner);
        for n in 10..12 {
            events.publish(event(n, "change", &owner)).unwrap();
        }
        assert_eq!(recorded.lock().unwrap().as_slice(), [owner.clone()]);
        events.watch_next_delivery(&owner);
        assert_eq!(recorded.lock().unwrap().len(), 2);
        assert_eq!(events.drain(&owner, mode, 2).len(), 2);
        assert!(!events.has_pending_delivery(&owner));
        events.watch_next_delivery(&owner);
        events.cancel_delivery_watch(&owner);
        events.publish(event(14, "change", &owner)).unwrap();
        assert_eq!(recorded.lock().unwrap().len(), 2);
    }
}

#[test]
fn accepted_wake_receiver_sees_existing_and_new_partition_edges_outside_locks() {
    use std::sync::{Arc, Mutex};
    let events = Arc::new(bus(8));
    let owner = id("agent", 3);
    let part = iface_event::wake_partition(&owner);
    events.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    events.publish(event(10, "change", &owner)).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let weak = Arc::downgrade(&events);
    events.set_wake_receiver(Arc::new(move |mask| {
        assert!(
            weak.upgrade()
                .unwrap()
                .partitioned_wakes()
                .unwrap()
                .first_sequence(part)
                .is_some()
        );
        observed.lock().unwrap().push(mask);
    }));
    events.publish(event(11, "change", &owner)).unwrap();
    assert_eq!(*calls.lock().unwrap(), [1 << part]);
    events.drain(&owner, Delivery::Wake, 8);
    events.publish(event(12, "change", &owner)).unwrap();
    assert_eq!(*calls.lock().unwrap(), [1 << part, 1 << part]);
    events.unsubscribe(&id("subscription", 1)).unwrap();
    events.drain(&owner, Delivery::Wake, 8);
    events.subscribe(sub(2, &owner, Delivery::Inbox)).unwrap();
    events.publish(event(13, "change", &owner)).unwrap();
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn wake_timing_follows_the_delivered_owner_and_can_be_detached() {
    use alloc::sync::Arc;
    let bus = bus(8);
    let owner = id("agent", 1);
    bus.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    let calls = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    assert!(bus.observe_wake_deliveries(Some(Arc::new(move |e, o| {
        assert_eq!((e.id.random, o.random), (12, 1));
        observed.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }))));
    bus.publish(event(12, "change", &owner)).unwrap();
    assert!(bus.observe_wake_deliveries(None));
    bus.publish(event(13, "change", &owner)).unwrap();
    assert_eq!(calls.load(core::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn empty_wake_partitions_need_no_queue_lock_and_reopen_on_publication() {
    use std::sync::{Mutex, atomic::{AtomicUsize, Ordering}};

    struct Counted<T>(Mutex<T>, Arc<AtomicUsize>);
    impl<T> iface_platform::Locked<T> for Counted<T> {
        fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
            self.1.fetch_add(1, Ordering::Relaxed);
            f(&mut self.0.lock().unwrap())
        }
    }
    let locks = Arc::new(AtomicUsize::new(0));
    let bus = EventBus::new(agent_base::sync::ThreadLock::new(EventState::new(4)))
        .with_delivery_partitions(|p| Counted(Mutex::new(p), locks.clone()));
    let owner = id("agent", 9);
    let lane = iface_event::wake_partition(&owner);
    bus.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    let empty = || {
        let before = locks.load(Ordering::Relaxed);
        for i in 0..=iface_event::WAKE_PARTITIONS {
            assert!(!bus.has_reservable_wake(i));
        }
        assert_eq!(locks.load(Ordering::Relaxed), before);
    };
    empty();
    bus.publish(event(20, "change", &owner)).unwrap();
    let (_, first, permit) = bus.reserve_shared_wake(lane, &Default::default()).unwrap();
    assert_eq!(first.id.random, 20);
    empty();
    bus.publish(event(21, "change", &owner)).unwrap();
    assert!(!bus.has_reservable_wake(lane));
    drop(permit);
    assert!(bus.has_reservable_wake(lane));
    assert_eq!(bus.take_partition(lane).unwrap().1.id.random, 21);
    empty();
}

#[test]
fn reservation_skips_a_busy_recipient_in_the_same_partition() {
    let bus = bus(8);
    let a = id("agent", 1);
    let b = id("agent", 17);
    for o in [&a, &b] {
        bus.subscribe(sub(o.random, o, Delivery::Wake)).unwrap();
    }
    for n in [12, 13] {
        bus.publish(event(n, "change", &a)).unwrap();
    }
    let i = iface_event::wake_partition(&a);
    let index = bus.partitioned_wakes().unwrap();
    let empty = Default::default();
    assert!(index.has_reservable_wake(i));
    let (first, e, held) = index.reserve_shared_wake(i, &empty).unwrap();
    assert_eq!((first.as_ref(), e.id.random), (&a, 12));
    let (other, e, second) = index.reserve_shared_wake(i, &empty).unwrap();
    assert_eq!((other.as_ref(), e.id.random), (&b, 12));
    assert!(index.reserve_shared_wake(i, &empty).is_none());
    assert!(!index.has_reservable_wake(i));
    drop(held);
    assert!(index.has_reservable_wake(i));
    assert_eq!(index.reserve_shared_wake(i, &empty).unwrap().1.id.random, 13);
    drop(second);
}

#[test]
fn releasing_a_wake_permit_notifies_the_receiver_for_its_partition() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU16, Ordering};

    let bus = bus(8);
    let owner = id("agent", 29);
    bus.subscribe(sub(29, &owner, Delivery::Wake)).unwrap();
    let notices = Arc::new(AtomicU16::new(0));
    let observed = notices.clone();
    bus.set_wake_receiver(Arc::new(move |mask| {
        observed.fetch_or(mask, Ordering::Release);
    }));

    bus.publish(event(30, "change", &owner)).unwrap();
    let partition = iface_event::wake_partition(&owner);
    let bit = 1 << partition;
    let index = bus.partitioned_wakes().unwrap();
    let (_, _, permit) = index.reserve_shared_wake(partition, &Default::default()).unwrap();
    bus.publish(event(31, "change", &owner)).unwrap();
    notices.store(0, Ordering::Release);

    drop(permit);

    assert_eq!(notices.load(Ordering::Acquire), bit);
}

#[test]
fn releasing_a_wake_permit_notifies_only_if_work_is_blocked() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU16, Ordering};

    let bus = bus(8);
    let owner = id("agent", 40);
    bus.subscribe(sub(40, &owner, Delivery::Wake)).unwrap();
    let notices = Arc::new(AtomicU16::new(0));
    let observed = notices.clone();
    bus.set_wake_receiver(Arc::new(move |mask| {
        observed.fetch_or(mask, Ordering::Release);
    }));

    let partition = iface_event::wake_partition(&owner);
    let bit = 1 << partition;
    bus.publish(event(40, "change", &owner)).unwrap();
    let index = bus.partitioned_wakes().unwrap();
    let (_, _, permit) = index.reserve_shared_wake(partition, &Default::default()).unwrap();
    notices.store(0, Ordering::Release);
    drop(permit);
    assert_eq!(notices.load(Ordering::Acquire), 0);

    bus.publish(event(41, "change", &owner)).unwrap();
    bus.publish(event(42, "change", &owner)).unwrap();
    let (_, _, permit) = index.reserve_shared_wake(partition, &Default::default()).unwrap();
    notices.store(0, Ordering::Release);
    drop(permit);
    assert_eq!(notices.load(Ordering::Acquire), bit);
}

#[test]
fn indexed_matches_equal_full_predicate_for_every_combination() {
    let bus = bus(2);
    let linear = configured_bus(2, false, false);
    let owner = id("agent", 1);
    let source = id("object", 2);
    let related = id("object", 3);
    let x = attr("a", Value::Text("x".into()));
    let y = attr("b", Value::U64(9));
    let z = attr("b", Value::I64(9));
    let mut subs = Vec::new();
    for kind in [None, Some("change".into()), Some("create".into())] {
        for scope in [
            ObjectScope::Any,
            ObjectScope::Source(source.clone()),
            ObjectScope::Related(related.clone()),
        ] {
            for attributes in [
                vec![],
                vec![x.clone()],
                vec![x.clone(), y.clone()],
                vec![z.clone()],
            ] {
                let s = Subscription {
                    filter: Filter {
                        kind: kind.clone(),
                        scope: scope.clone(),
                        attributes,
                        semantic: None,
                    },
                    ..sub(subs.len() as u128, &owner, Delivery::Wake)
                };
                bus.subscribe(s.clone()).unwrap();
                linear.subscribe(s.clone()).unwrap();
                subs.push(s);
            }
        }
    }
    for kind in ["change", "create", "other"] {
        for src in [&source, &related] {
            for links in [
                vec![],
                vec![related.clone(), related.clone()],
                vec![source.clone()],
            ] {
                for attrs in [
                    vec![],
                    vec![x.clone()],
                    vec![x.clone(), z.clone()],
                    vec![x.clone(), y.clone(), x.clone()],
                ] {
                    let mut e = event(1, kind, src);
                    e.related = links.clone();
                    e.attributes = attrs;
                    let expected: Vec<_> = subs
                        .iter()
                        .filter(|s| {
                            s.filter.kind.as_deref().is_none_or(|k| k == kind)
                                && match &s.filter.scope {
                                    ObjectScope::Any => true,
                                    ObjectScope::Source(id) => id == src,
                                    ObjectScope::Related(id) => e.related.contains(id),
                                }
                                && s.filter
                                    .attributes
                                    .iter()
                                    .all(|attr| e.attributes.contains(attr))
                        })
                        .map(|s| s.id.clone())
                        .collect();
                    assert_eq!(bus.matching(&e), expected);
                    assert_eq!(linear.matching(&e), expected);
                }
            }
        }
    }
}

#[test]
fn overlapping_default_messages_wake_only_target_once_with_original_content() {
    let bus = bus(0);
    let a = id("agent", 1);
    let b = id("agent", 2);
    let events: &dyn iface_event::WakeEvents = &bus;
    for (n, owner) in [(1, &a), (2, &b), (3, &a)] {
        events
            .subscribe(Subscription::messages_to(
                id("subscription", n),
                owner.clone(),
            ))
            .unwrap();
    }
    let mut msg = event(2, MESSAGE_KIND, &b);
    msg.related.push(a.clone());
    msg.content = Value::Bytes(b"echo".to_vec());
    msg.cause = Some(Cause::Activity(id("activity", 5)));
    assert!(events.publish(msg.clone()).unwrap().is_empty());
    assert_eq!(events.take_wake(), Some((a.clone(), msg)));
    assert_eq!(events.take_wake(), None);
    assert!(events.drain(&a, Delivery::Inbox, 3).is_empty());
    assert!(events.drain(&b, Delivery::Wake, 3).is_empty());
}

#[test]
fn recipient_staging_preserves_index_order_for_semantic_candidates() {
    let bus = bus(4);
    let source = id("object", 1);
    for (number, owner) in [(1, 9), (2, 3), (3, 9)] {
        let mut subscription = sub(number, &id("agent", owner), Delivery::Wake);
        subscription.filter.semantic = Some("selected".into());
        bus.subscribe(subscription).unwrap();
    }
    let message = event(10, "change", &source);
    let candidates = bus.publish(message.clone()).unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|c| c.subscription.random)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    for candidate in candidates.into_iter().rev() {
        bus.resolve(candidate, true).unwrap();
    }
    for owner in [3, 9] {
        assert_eq!(
            bus.drain(&id("agent", owner), Delivery::Wake, 4),
            vec![message.clone()]
        );
    }
}

#[test]
fn recipient_staging_distinguishes_subscription_types_when_coalescing() {
    let bus = bus(4);
    let owner = id("agent", 3);
    let source = id("object", 7);
    for (kind, selected) in [("subscription", false), ("custom", true)] {
        let mut subscription = sub(1, &owner, Delivery::Wake);
        subscription.id.kind = kind.into();
        subscription.filter.attributes = vec![attr("selected", Value::Bool(selected))];
        subscription.coalesce = true;
        bus.subscribe(subscription).unwrap();
    }
    let mut first = event(1, "change", &source);
    first.attributes.push(attr("selected", Value::Bool(false)));
    let mut second = event(2, "change", &source);
    second.attributes.push(attr("selected", Value::Bool(true)));
    bus.publish(first.clone()).unwrap();
    bus.publish(second.clone()).unwrap();
    assert_eq!(bus.drain(&owner, Delivery::Wake, 4), vec![first, second]);
}

#[test]
fn coalescing_keeps_latest_at_its_original_position_and_honours_each_mode() {
    let bus = bus(2);
    let a = id("agent", 1);
    let source = id("object", 1);
    for (n, mode) in [(1, Delivery::Wake), (3, Delivery::Inbox)] {
        let mut merging = sub(n, &a, mode);
        merging.coalesce = true;
        bus.subscribe(merging).unwrap();
        let mut other = sub(n + 1, &a, mode);
        other.filter.kind = Some("complete".into());
        bus.subscribe(other).unwrap();
    }
    let first = event(1, "change", &source);
    let middle = event(2, "complete", &source);
    let mut latest = event(3, "change", &source);
    latest.content = Value::Object(id("payload", 3));
    latest.cause = Some(Cause::Event(middle.id.clone()));
    for e in [&first, &middle, &latest] {
        bus.publish(e.clone()).unwrap();
    }
    for mode in [Delivery::Wake, Delivery::Inbox] {
        assert!(bus.drain(&a, mode, 0).is_empty());
        assert_eq!(bus.drain(&a, mode, 1), vec![middle.clone()]);
        assert_eq!(bus.drain(&a, mode, 5), vec![latest.clone()]);
    }
    assert!(bus.take_wake().is_none());
}

#[test]
fn shared_source_inboxes_keep_independent_limits_watches_and_accepted_events() {
    let bus = bus(2);
    let source = id("object", 5);
    let owners: Vec<_> = (0..40).map(|n| id("agent", n)).collect();
    for owner in &owners {
        let mut wake = sub(100 + owner.random, owner, Delivery::Wake);
        wake.filter.kind = Some("unrelated".into());
        bus.subscribe(wake).unwrap();
        let mut subscription = sub(owner.random, owner, Delivery::Inbox);
        subscription.filter.scope = ObjectScope::Source(source.clone());
        bus.subscribe(subscription).unwrap();
    }
    let events: Vec<_> = (0..5).map(|n| event(n, "change", &source)).collect();
    bus.publish(events[0].clone()).unwrap();
    assert!(bus.partition(iface_event::wake_partition(&owners[0]), |q| {
        q.has_reader(&owners[0])
    }));
    assert_eq!(bus.drain(&owners[0], Delivery::Inbox, 2), events[..1]);
    assert!(!bus.has_pending_delivery(&owners[0]));
    assert!(bus.has_pending_delivery(&owners[1]));
    bus.publish(events[1].clone()).unwrap();
    bus.publish(events[2].clone()).unwrap();
    assert_eq!(bus.delivery_counts().dropped, 39);
    assert_eq!(bus.drain_with_overflow(&owners[0], Delivery::Inbox, 3), (events[1..3].to_vec(), false));
    assert_eq!(bus.drain_with_overflow(&owners[1], Delivery::Inbox, 1), (events[1..2].to_vec(), true));

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let delivered = seen.clone();
    bus.set_delivery_listener(std::sync::Arc::new(move |owners| {
        delivered.lock().unwrap().extend(owners)
    }));
    bus.watch_next_delivery(&owners[0]);
    bus.publish(events[3].clone()).unwrap();
    assert_eq!(*seen.lock().unwrap(), owners[..1]);
    bus.unsubscribe(&id("subscription", owners[1].random))
        .unwrap();
    bus.publish(events[4].clone()).unwrap();
    assert_eq!(bus.drain(&owners[1], Delivery::Inbox, 5), events[2..4]);
    assert_eq!(bus.drain(&owners[0], Delivery::Inbox, 5), events[3..]);
    assert_eq!(bus.drain(&owners[2], Delivery::Inbox, 5), events[3..]);
}

#[test]
fn full_wake_recipient_blocks_the_entire_publication_including_shared_inboxes() {
    let bus = bus(1);
    let source = id("object", 3);
    let observer = id("agent", 0);
    for n in 0..40 {
        let mut subscription = sub(n, &id("agent", n), Delivery::Inbox);
        subscription.filter.scope = ObjectScope::Source(source.clone());
        bus.subscribe(subscription).unwrap();
    }
    let receiver = id("agent", 50);
    bus.subscribe(sub(50, &receiver, Delivery::Wake)).unwrap();
    let first = event(1, "change", &source);
    let second = event(2, "change", &source);
    bus.publish(first.clone()).unwrap();
    assert!(matches!(
        bus.publish_activity(&second, None).unwrap(),
        iface_event::ActivityPublication::AtCapacity
    ));
    assert_eq!(bus.drain(&observer, Delivery::Inbox, 1), [first]);
    bus.drain(&receiver, Delivery::Wake, 1);
    assert!(matches!(
        bus.publish_activity(&second, None).unwrap(),
        iface_event::ActivityPublication::Published(_)
    ));
    assert_eq!(bus.drain(&observer, Delivery::Inbox, 1), [second]);
}

#[test]
fn identical_inbox_batches_distinguish_eviction_and_clear_the_loss_once() {
    for extra in [false, true] {
        let bus = bus(32);
        let owner = id("agent", 7);
        bus.subscribe(sub(1, &owner, Delivery::Inbox)).unwrap();
        let source = id("object", 3);
        if extra { bus.publish(event(100, "change", &source)).unwrap(); }
        let mut expected = Vec::new();
        for n in 1..=32 {
            let next = event(n, "change", &source);
            bus.publish(next.clone()).unwrap();
            expected.push(next);
        }
        assert_eq!(bus.drain_with_overflow(&owner, Delivery::Inbox, 32), (expected, extra));
        assert_eq!(bus.drain_with_overflow(&owner, Delivery::Inbox, 32), (Vec::new(), false));
        assert_eq!(bus.delivery_counts().dropped, u64::from(extra));
    }
}

#[test]
fn overflow_only_evicts_oldest_inbox_and_never_merges_different_sources_or_objects() {
    for cap in [0, 2] {
        let bus = bus(cap);
        let a = id("agent", 1);
        for (n, mode) in [(1, Delivery::Wake), (2, Delivery::Inbox)] {
            bus.subscribe(Subscription {
                coalesce: true,
                ..sub(n, &a, mode)
            })
            .unwrap();
        }
        let mut sent = Vec::new();
        for (n, src, rel) in [(1, 3, 7), (2, 4, 7), (3, 3, 8)] {
            let mut e = event(n, "change", &id("object", src));
            e.related.push(id("object", rel));
            bus.publish(e.clone()).unwrap();
            sent.push(e);
        }
        assert_eq!(bus.drain(&a, Delivery::Wake, 8), sent);
        assert_eq!(bus.drain(&a, Delivery::Inbox, 8), sent[3 - cap..]);
        assert_eq!(bus.delivery_counts().dropped, (3 - cap) as u64);
    }
}

#[test]
fn out_of_order_semantic_results_release_in_source_order_without_blocking_other_sources() {
    let bus = bus(4);
    let a = id("agent", 1);
    let source = id("object", 1);
    let mut semantic = sub(1, &a, Delivery::Wake);
    semantic.filter.semantic = Some("相关的改动".into());
    bus.subscribe(semantic).unwrap();
    let mut direct = sub(2, &a, Delivery::Wake);
    direct.filter.kind = Some("complete".into());
    bus.subscribe(direct).unwrap();
    let first = event(1, "change", &source);
    let second = event(2, "change", &source);
    let third = event(3, "complete", &source);
    let c1 = bus.publish(first.clone()).unwrap().pop().unwrap();
    let c2 = bus.publish(second.clone()).unwrap().pop().unwrap();
    bus.publish(third.clone()).unwrap();
    assert_eq!(bus.publish(first.clone()), Err(EventError::Duplicate));
    let mut wrong = c1.clone();
    wrong.condition = "其他".into();
    assert_eq!(bus.resolve(wrong, true), Err(EventError::UnknownCandidate));
    bus.resolve(c2.clone(), true).unwrap();
    assert!(bus.take_wake().is_none());
    let independent = event(4, "complete", &id("object", 2));
    bus.publish(independent.clone()).unwrap();
    assert_eq!(bus.take_wake(), Some((a.clone(), independent)));
    bus.resolve(c1, false).unwrap();
    assert_eq!(bus.drain(&a, Delivery::Wake, 8), vec![second, third]);
    assert_eq!(bus.resolve(c2, true), Err(EventError::UnknownCandidate));
}

#[test]
fn abandoned_semantic_batch_expires_in_lane_order_and_late_reply_is_ignored() {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    struct Clock(AtomicU64);
    impl iface_platform::Clock for Clock {
        fn now_ns(&self) -> u64 { self.0.load(Ordering::Relaxed) }
    }
    let clock = Arc::new(Clock(AtomicU64::new(100)));
    let bus = automatic_bus(16).with_semantic_deadlines(clock.clone(), 10);
    let matcher = id("agent", 8);
    let recipient = id("agent", 9);
    let source = id("source", 10);
    let mut semantic = sub(1, &recipient, Delivery::Inbox);
    semantic.filter.semantic = Some("relevant".into());
    bus.subscribe(semantic).unwrap();
    bus.bind_matcher(&matcher).unwrap();
    for n in 1..=3 {
        bus.publish(event(n, "change", &source)).unwrap();
    }
    let notices = bus.drain(&matcher, Delivery::Wake, 3);
    assert_eq!(notices.len(), 3);
    let number = |i: usize| match notices[i].content { Value::U64(n) => n, _ => panic!("ticket") };
    clock.0.store(108, Ordering::Relaxed);
    let abandoned = bus.take_batch(number(0)).unwrap().candidates.pop().unwrap();
    let approved = bus.take_batch(number(1)).unwrap().candidates.pop().unwrap();
    bus.decide(approved, Decision::Match).unwrap();
    assert!(!bus.semantic_deadline_due(109));
    assert!(bus.drain(&recipient, Delivery::Inbox, 3).is_empty());
    // The first job is abandoned after taking its batch. The third is never
    // claimed. No subsequent publish or matcher response drives expiration.
    clock.0.store(110, Ordering::Relaxed);
    assert!(bus.semantic_deadline_due(110));
    bus.expire_semantics(110);
    let received = bus.drain(&recipient, Delivery::Inbox, 3);
    assert_eq!(received.iter().map(|e| e.id.random).collect::<std::vec::Vec<_>>(), [1, 2, 3]);
    let unchecked = attr(SEMANTIC_UNCHECKED, Value::Bool(true));
    assert_eq!(received.iter().map(|e| e.attributes.contains(&unchecked)).collect::<std::vec::Vec<_>>(),
               [true, false, true]);
    assert!(!bus.semantic_deadline_due(111));
    assert!(bus.take_batch(number(2)).is_none());
    assert_eq!(bus.decide(abandoned, Decision::Reject), Err(EventError::UnknownCandidate));
    assert!(bus.drain(&recipient, Delivery::Inbox, 3).is_empty());
}

#[test]
fn unrelated_pending_ticket_allows_shared_broadcast_and_counts_only_local_capacity() {
    use iface_event::{ActivityPublication, ObjectScope};
    use iface_platform::Locked;
    let bus = bus(1);
    let first = id("agent", 1);
    let pending_source = id("source", 2);
    let other_source = id("source", 3);
    let mut pending = sub(1, &first, Delivery::Wake);
    pending.filter.semantic = Some("review".into());
    pending.filter.scope = ObjectScope::Source(pending_source.clone());
    bus.subscribe(pending).unwrap();
    let mut other_wake = sub(2, &first, Delivery::Wake);
    other_wake.filter.kind = Some("other".into());
    bus.subscribe(other_wake).unwrap();
    for n in 10..50 {
        let mut reader = sub(n, &id("agent", n), Delivery::Inbox);
        reader.filter.scope = ObjectScope::Source(other_source.clone());
        bus.subscribe(reader).unwrap();
    }
    let ticket = bus.publish(event(1, "change", &pending_source)).unwrap().pop().unwrap();
    let shared = event(2, "change", &other_source);
    bus.publish(shared.clone()).unwrap();
    assert!(bus.state.with(|s| s.broadcast.as_ref().is_some_and(|b| b.len() == 40)));
    for n in 10..50 {
        assert_eq!(bus.drain(&id("agent", n), Delivery::Inbox, 2), [shared.clone()]);
    }
    let other = event(3, "other", &other_source);
    assert_eq!(bus.publish_activity(&other, None), Ok(ActivityPublication::AtCapacity));
    bus.resolve(ticket, false).unwrap();
    assert_eq!(bus.publish_activity(&other, None), Ok(ActivityPublication::Published(vec![])));
}

#[test]
fn activity_publication_waits_atomically_and_kernel_wakes_remain_lossless() {
    use iface_event::{ActivityPublication, CapacityNotice};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let bus = Arc::new(bus(1));
    let full = id("agent", 9);
    let other = id("agent", 3);
    let source = id("object", 1);
    let first = event(1, "change", &source);
    let next = event(2, "change", &source);
    bus.subscribe(sub(1, &full, Delivery::Wake)).unwrap();
    bus.publish(first.clone()).unwrap();
    bus.subscribe(sub(2, &other, Delivery::Wake)).unwrap();
    bus.subscribe(sub(3, &other, Delivery::Inbox)).unwrap();
    let calls = Arc::new(AtomicUsize::default());
    let notify: CapacityNotice = {
        let calls = calls.clone();
        let bus = Arc::downgrade(&bus);
        let other = other.clone();
        Arc::new(move || {
            // Read the event service from the callback to check lock release.
            assert!(bus.upgrade().unwrap().pending_wakes(&other).is_empty());
            calls.fetch_add(1, Ordering::Relaxed);
        })
    };
    assert_eq!(
        bus.publish_activity(&next, Some(&notify)),
        Ok(ActivityPublication::AtCapacity)
    );
    assert!(bus.drain(&other, Delivery::Inbox, 2).is_empty());
    assert!(bus.pending_wakes(&other).is_empty());
    assert_eq!(bus.drain(&full, Delivery::Wake, 1), vec![first]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        bus.publish_activity(&next, None),
        Ok(ActivityPublication::Published(Vec::new()))
    );
    let kernel = event(3, "change", &source);
    bus.publish(kernel.clone()).unwrap();
    assert_eq!(
        bus.drain(&other, Delivery::Wake, 3),
        vec![next.clone(), kernel.clone()]
    );
    assert_eq!(
        bus.drain(&full, Delivery::Wake, 3),
        vec![next, kernel.clone()]
    );
    assert_eq!(bus.drain(&other, Delivery::Inbox, 2), vec![kernel]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn full_queue_allows_exact_merge_and_reserves_undecided_wakes() {
    use iface_event::{ActivityPublication, CapacityNotice};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let bus = bus(1);
    let owner = id("agent", 1);
    let source = id("object", 9);
    let mut subscription = sub(1, &owner, Delivery::Wake);
    subscription.coalesce = true;
    bus.subscribe(subscription.clone()).unwrap();
    let first = event(1, "change", &source);
    let next = event(2, "change", &source);
    bus.publish(first.clone()).unwrap();
    assert_eq!(
        bus.publish_activity(&next, None),
        Ok(ActivityPublication::Published(Vec::new()))
    );
    assert_eq!(bus.drain(&owner, Delivery::Wake, 5), vec![next.clone()]);
    bus.unsubscribe(&subscription.id).unwrap();
    subscription.filter.semantic = Some("check".into());
    bus.subscribe(subscription).unwrap();
    let ActivityPublication::Published(candidates) = bus.publish_activity(&first, None).unwrap()
    else {
        panic!("first wake credit")
    };
    let changed = Arc::new(AtomicBool::default());
    let notice: CapacityNotice = {
        let changed = changed.clone();
        Arc::new(move || changed.store(true, Ordering::Release))
    };
    assert_eq!(
        bus.publish_activity(&next, Some(&notice)),
        Ok(ActivityPublication::AtCapacity)
    );
    bus.resolve(candidates.into_iter().next().unwrap(), false)
        .unwrap();
    assert!(changed.load(Ordering::Acquire));
    assert!(matches!(
        bus.publish_activity(&next, None),
        Ok(ActivityPublication::Published(_))
    ));
}

#[test]
fn lazy_detail_is_materialized_for_wildcards_and_exact_kind_subscriptions() {
    let bus = bus(4);
    let owner = id("agent", 9);
    let make = |n| event(n, "change", &owner);
    bus.publish_with(make(1), &|_| panic!("no subscriber"))
        .unwrap();
    for (n, kind) in [(2, Some("change")), (3, None)] {
        let mut subscription = sub(n, &owner, Delivery::Wake);
        subscription.filter.kind = kind.map(Into::into);
        let id = subscription.id.clone();
        bus.subscribe(subscription).unwrap();
        bus.publish_with(make(n), &|e| e.content = Value::U64(99))
            .unwrap();
        assert_eq!(bus.take_wake().unwrap().1.content, Value::U64(99));
        bus.unsubscribe(&id).unwrap();
    }
    bus.publish_with(make(4), &|_| panic!("unsubscribed"))
        .unwrap();
}

#[test]
fn direct_and_semantic_overlap_wakes_without_waiting_and_never_redelivers() {
    use std::sync::{Arc, Mutex};
    let bus = Arc::new(bus(1));
    let matches = Arc::new(Mutex::new(Vec::new()));
    let observed = matches.clone();
    let weak = Arc::downgrade(&bus);
    bus.set_match_listener(Arc::new(move |subscription| {
        let _ = weak
            .upgrade()
            .unwrap()
            .matching(&event(0, "probe", subscription));
        observed.lock().unwrap().push(subscription.clone());
    }));
    let a = id("agent", 1);
    let s = sub(1, &a, Delivery::Wake);
    bus.subscribe(s.clone()).unwrap();
    assert_eq!(bus.subscribe(s), Err(EventError::Duplicate));
    let mut semantic = sub(2, &a, Delivery::Wake);
    semantic.filter.semantic = Some("相关".into());
    bus.subscribe(semantic).unwrap();
    let e = event(3, "change", &a);
    let candidate = bus.publish(e.clone()).unwrap().pop().unwrap();
    assert_eq!(bus.take_wake(), Some((a.clone(), e)));
    bus.resolve(candidate, true).unwrap();
    assert!(bus.take_wake().is_none());
    assert_eq!(
        *matches.lock().unwrap(),
        [id("subscription", 1), id("subscription", 2)]
    );
    let candidate = bus.publish(event(4, "change", &a)).unwrap().pop().unwrap();
    bus.resolve(candidate, false).unwrap();
    assert_eq!(matches.lock().unwrap().len(), 3);
}

#[test]
fn subscription_wait_interest_is_checked_at_direct_delivery_and_at_late_resolution() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let bus = bus(1);
    let owner = id("agent", 1);
    bus.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    let mut semantic = sub(2, &owner, Delivery::Wake);
    semantic.filter.semantic = Some("related".into());
    bus.subscribe(semantic).unwrap();

    let interested = Arc::new(AtomicBool::new(false));
    let matches = Arc::new(Mutex::new(Vec::new()));
    let observed = matches.clone();
    bus.set_match_batch_interest(
        Some(interested.clone()),
        Arc::new(move |ids| {
            observed.lock().unwrap().extend_from_slice(ids);
        }),
    );
    let first = event(1, "change", &owner);
    let pending = bus.publish(first.clone()).unwrap().pop().unwrap();
    assert_eq!(bus.take_wake(), Some((owner.clone(), first)));
    assert!(matches.lock().unwrap().is_empty());
    interested.store(true, Ordering::Release);
    bus.resolve(pending, true).unwrap();

    let pending = bus
        .publish(event(2, "change", &owner))
        .unwrap()
        .pop()
        .unwrap();
    interested.store(false, Ordering::Release);
    bus.resolve(pending, true).unwrap();
    assert_eq!(
        *matches.lock().unwrap(),
        [id("subscription", 2), id("subscription", 1)]
    );
}

#[test]
fn unsubscribe_rejects_pending_candidates_and_owner_deletion_removes_every_delivery() {
    let bus = bus(2);
    let a = id("agent", 1);
    let b = id("agent", 2);
    let mut semantic = sub(1, &a, Delivery::Wake);
    semantic.filter.semantic = Some("相关".into());
    bus.subscribe(semantic.clone()).unwrap();
    bus.subscribe(sub(2, &a, Delivery::Inbox)).unwrap();
    bus.subscribe(sub(3, &b, Delivery::Wake)).unwrap();
    let e = event(1, "change", &b);
    let c = bus.publish(e.clone()).unwrap().pop().unwrap();
    bus.unsubscribe(&semantic.id).unwrap();
    assert_eq!(bus.resolve(c, true), Err(EventError::UnknownCandidate));
    assert_eq!(
        bus.unsubscribe(&semantic.id),
        Err(EventError::UnknownSubscription)
    );
    bus.subscribe(semantic.clone()).unwrap();
    let e2 = event(2, "change", &b);
    let c = bus.publish(e2.clone()).unwrap().pop().unwrap();
    bus.remove_owner(&a);
    assert_eq!(bus.resolve(c, true), Err(EventError::UnknownCandidate));
    assert_eq!(bus.matching(&e), vec![id("subscription", 3)]);
    assert!(bus.drain(&a, Delivery::Inbox, 5).is_empty());
    assert_eq!(bus.take_wake(), Some((b.clone(), e)));
    assert_eq!(bus.take_wake(), Some((b, e2)));
    assert!(bus.take_wake().is_none());
}

#[test]
fn direct_head_transfer_preserves_retries_order_and_one_time_delivery() {
    use iface_event::{PartitionedWakes, wake_partition};
    let bus = bus(8);
    let owner = id("agent", 31);
    let lane = wake_partition(&owner);
    bus.subscribe(sub(1, &owner, Delivery::Wake)).unwrap();
    bus.publish(event(1, "change", &owner)).unwrap();
    let (_, _, permit) = bus.reserve_shared_wake(lane, &Default::default()).unwrap();
    bus.publish(event(2, "change", &owner)).unwrap();
    assert!(!bus.try_transfer_head(lane, &mut |_, _| panic!("gate occupied")));
    drop(permit);
    bus.publish(event(3, "change", &owner)).unwrap();
    assert!(!bus.try_transfer_head(lane, &mut |_, _| panic!("multiple queued inputs")));
    assert_eq!(bus.take_partition(lane).unwrap().1.id.random, 2);
    assert!(!bus.try_transfer_head(lane, &mut |o, e| {
        assert_eq!((o, e.id.random), (&owner, 3));
        assert!(!bus.try_transfer_head(lane, &mut |_, _| panic!("reentrant delivery")));
        false
    }));
    assert!(bus.try_transfer_head(lane, &mut |o, e| o == &owner && e.id.random == 3));
    assert!(bus.first_sequence(lane).is_none());
    assert!(!bus.try_transfer_head(lane, &mut |_, _| panic!("already admitted")));
    bus.publish(event(4, "change", &owner)).unwrap();
    assert_eq!(bus.take_partition(lane).unwrap().1.id.random, 4);
    assert!(bus.take_partition(lane).is_none());
}

#[test]
fn indexed_bucket_stays_ordered_after_growing_and_shrinking() {
    let bus = bus(8);
    let owner = id("agent", 17);
    for n in (0..40).rev() {
        bus.subscribe(sub(n, &owner, Delivery::Wake)).unwrap();
    }
    let ev = event(0, "change", &owner);
    let expected: Vec<_> = (0..40).map(|n| id("subscription", n)).collect();
    assert_eq!(bus.matching(&ev), expected);
    for id in &expected[6..] {
        bus.unsubscribe(id).unwrap();
    }
    assert_eq!(bus.matching(&ev), expected[..6]);
}

#[test]
fn kernel_fanout_merges_each_owner_once_across_partitions() {
    let bus = bus(2);
    let source = id("object", 9);
    let owners: Vec<_> = (0..32).map(|n| id("agent", n)).collect();
    for (n, owner) in owners.iter().enumerate() {
        for offset in 0..2 {
            let mut route = sub(2 * n as u128 + offset, owner, Delivery::Wake);
            route.coalesce = true;
            bus.subscribe(route).unwrap();
        }
    }
    let first = event(1, "change", &source);
    let second = event(2, "change", &source);
    bus.publish(first).unwrap();
    bus.publish(second.clone()).unwrap();
    assert_eq!(bus.delivery_counts().merged, owners.len() as u64);
    for owner in owners {
        assert_eq!(bus.drain(&owner, Delivery::Wake, 2), vec![second.clone()]);
    }
}

#[test]
fn direct_delivery_preserves_head_order_and_never_consumes_a_declined_envelope() {
    use iface_event::direct::DirectFallback;
    use std::sync::Arc;
    let bus = bus(4);
    let owner = id("agent", 7);
    let sender = id("agent", 8);
    bus.subscribe(Subscription::messages_to(
        id("subscription", 19),
        owner.clone(),
    ))
    .unwrap();
    let message = |n| {
        let mut e = event(n, MESSAGE_KIND, &sender);
        e.related = vec![owner.clone()];
        Arc::new(e)
    };
    let first = message(61);
    let second = message(62);
    let mut permit = bus.reserve_direct(&owner).unwrap();
    assert!(matches!(
        bus.reserve_direct(&owner),
        Err(DirectFallback::Busy)
    ));
    bus.publish_shared_activity(&first, None).unwrap();
    assert_eq!(
        bus.deliver_direct(&owner, &second, &mut permit),
        Err(DirectFallback::Queued)
    );
    drop(permit);
    assert_eq!(bus.take_shared().unwrap().1, first);
    let mut permit = bus.reserve_direct(&owner).unwrap();
    bus.deliver_direct(&owner, &second, &mut permit).unwrap();
    assert_eq!(
        bus.deliver_direct(&owner, &second, &mut permit),
        Err(DirectFallback::Missing)
    );
    drop(permit);
    assert!(bus.take_shared().is_none());
    assert_eq!(bus.delivery_counts().delivered, 2);
}

#[test]
fn sleeping_owner_preserves_exclusion_for_a_live_direct_permit() {
    use iface_event::direct::DirectFallback;
    let bus = bus(1);
    let owner = id("agent", 71);
    let other = id("agent", 72);
    let permit = bus.reserve_direct(&owner).unwrap();
    bus.park_wake_owner(&owner);
    assert!(matches!(bus.reserve_direct(&owner), Err(DirectFallback::Busy)));
    assert!(bus.reserve_direct(&other).is_ok());
    bus.park_wake_owner(&owner);
    drop(permit);
    assert!(bus.reserve_direct(&owner).is_ok());
}

#[test]
fn direct_call_counts_unread_broadcast_copies_while_another_lane_waits() {
    use alloc::sync::Arc;
    let bus = bus(1);
    let target = id("agent", 4);
    let source = id("agent", 5);
    bus.subscribe(Subscription::messages_to(id("subscription", 1), target.clone())).unwrap();
    let mut semantic = sub(2, &id("agent", 6), Delivery::Wake);
    semantic.filter.semantic = Some("needs judgment".into());
    bus.subscribe(semantic).unwrap();
    assert_eq!(bus.publish(event(10, "change", &source)).unwrap().len(), 1);

    let observers: Vec<_> = (100..140).map(|n| id("agent", n)).collect();
    for owner in &observers {
        let mut route = sub(owner.random, owner, Delivery::Inbox);
        route.filter.kind = Some(MESSAGE_KIND.into());
        route.filter.scope = ObjectScope::Source(source.clone());
        bus.subscribe(route).unwrap();
    }
    for n in [11, 12] {
        let mut request = event(n, MESSAGE_KIND, &source);
        request.related.push(target.clone());
        let mut permit = bus.reserve_direct(&target).unwrap();
        bus.deliver_direct(&target, &Arc::new(request), &mut permit).unwrap();
        if n == 11 {
            assert_eq!(bus.drain(&observers[0], Delivery::Inbox, 1)[0].id.random, n);
        }
    }
    assert_eq!(bus.delivery_counts().dropped, 39);
    for (i, owner) in observers.iter().enumerate() {
        let (items, missed) = bus.drain_with_overflow(owner, Delivery::Inbox, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id.random, 12);
        assert_eq!(missed, i != 0);
    }
}

#[test]
fn claimed_semantic_receipts_distinguish_revocation_recreation_and_duplicate_decisions() {
    let bus = automatic_bus(8);
    let matcher = id("agent", 11);
    let recipient = id("agent", 12);
    let source = id("agent", 13);
    let mut subscription = sub(1, &recipient, Delivery::Inbox);
    subscription.filter.semantic = Some("change".into());
    bus.subscribe(subscription.clone()).unwrap();
    bus.bind_matcher(&matcher).unwrap();
    let claim = |number| {
        bus.publish(event(number, "change", &source)).unwrap();
        let notice = bus.drain(&matcher, Delivery::Wake, 1).pop().unwrap();
        let Value::U64(ticket) = notice.content else {
            panic!("missing ticket")
        };
        bus.take_batch(ticket).unwrap().candidates.pop().unwrap()
    };
    let old = claim(8);
    bus.unsubscribe(&subscription.id).unwrap();
    assert_eq!(
        bus.decide(old.clone(), Decision::Match),
        Err(EventError::UnknownCandidate)
    );
    bus.subscribe(subscription.clone()).unwrap();
    // Republish the same event ID and filter. A late old receipt must not
    // consume the new subscription's actual outstanding candidate.
    let current = claim(8);
    assert_eq!(
        bus.decide(old, Decision::Reject),
        Err(EventError::UnknownCandidate)
    );
    bus.decide(current.clone(), Decision::Match).unwrap();
    assert_eq!(
        bus.decide(current, Decision::Match),
        Err(EventError::UnknownCandidate)
    );
    assert_eq!(bus.drain(&recipient, Delivery::Inbox, 8).len(), 1);
    assert_eq!(
        bus.semantic_counts(),
        iface_event::semantic::Counts {
            revoked: 1,
            recreated: 1,
            duplicate: 1,
            ..Default::default()
        }
    );
}

#[test]
fn expired_claims_count_each_unchecked_recipient_in_the_trace_and_totals() {
    use iface_measure::Measurements;
    let (bus, window) = measured_bus(8);
    let bus = bus.with_semantic_deadlines(window.clone(), 10);
    window.enable(true);
    let matcher = id("agent", 11);
    let recipients = [id("agent", 12), id("agent", 13)];
    let source = id("source", 14);
    for (n, recipient) in [&recipients[0], &recipients[0], &recipients[1]]
        .into_iter()
        .enumerate()
    {
        let mut subscription = sub(n as u128 + 1, recipient, Delivery::Inbox);
        subscription.filter.semantic = Some("change".into());
        bus.subscribe(subscription).unwrap();
    }
    bus.bind_matcher(&matcher).unwrap();
    let original = event(9, "change", &source);
    bus.publish(original.clone()).unwrap();
    let notice = bus.drain(&matcher, Delivery::Wake, 1).pop().unwrap();
    let Value::U64(ticket) = notice.content else {
        panic!("missing ticket")
    };
    let batch = bus.take_batch(ticket).unwrap();
    assert_eq!(batch.candidates.len(), 3);
    bus.expire_semantics(87);
    let annotation = attr(SEMANTIC_UNCHECKED, Value::Bool(true));
    for owner in &recipients {
        let delivered = bus.drain(owner, Delivery::Inbox, 8);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].id, original.id);
        assert!(delivered[0].attributes.contains(&annotation));
    }
    for candidate in batch.candidates {
        assert_eq!(
            bus.decide(candidate, Decision::Match),
            Err(EventError::UnknownCandidate)
        );
    }
    assert_eq!(
        bus.semantic_counts(),
        iface_event::semantic::Counts {
            unchecked_deliveries: 2,
            late_expired: 3,
            ..Default::default()
        }
    );
    let mut delivered_to: Vec<_> = window
        .drain(2, usize::MAX)
        .records
        .into_iter()
        .filter(|r| r.kind == SEMANTIC_UNCHECKED)
        .map(|r| {
            assert_eq!(r.object.as_ref(), Some(&original.id));
            assert_eq!(r.value, 1);
            r.cause.unwrap()
        })
        .collect();
    delivered_to.sort();
    assert_eq!(delivered_to, recipients);
}
