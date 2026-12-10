use super::*;
use crate::tests::support::{HostLock, bus, event, id};
use iface_event::{Cause, MESSAGE_KIND, Subscription};
use std::sync::{
    Barrier, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::vec;

#[derive(Default)]
struct Roots(Mutex<BTreeMap<ObjectId, WaitTarget>>);

impl WaitTargets for Roots {
    fn busy_root(&self, owner: &ObjectId) -> Option<ObjectId> {
        (owner.kind == "agent").then(|| id("activity", owner.random))
    }

    fn waiting_on(&self, activity: &ObjectId) -> WaitTarget {
        self.0
            .lock()
            .unwrap()
            .get(activity)
            .cloned()
            .unwrap_or(WaitTarget::Runnable)
    }
}

struct Scene {
    bus: EventBus<HostLock>,
    roots: Arc<Roots>,
}

struct Send {
    event: Arc<Event>,
    activity: ObjectId,
    receipt: ObjectId,
    watch: CapacityNotice,
    notified: Arc<AtomicUsize>,
}

impl Send {
    fn new(source: u128, serial: u32, recipients: &[u128]) -> Self {
        let number = (source << 32) | u128::from(serial);
        let activity = id("activity", source);
        let mut data = event(number, MESSAGE_KIND, &id("agent", source));
        data.cause = Some(Cause::Activity(activity.clone()));
        data.related = recipients.iter().map(|&n| id("agent", n)).collect();
        let notified = Arc::new(AtomicUsize::new(0));
        let callback = notified.clone();
        Self {
            event: Arc::new(data),
            activity,
            receipt: id("request", number),
            notified,
            watch: Arc::new(move || {
                callback.fetch_add(1, Ordering::Relaxed);
            }),
        }
    }
}

impl Scene {
    fn new(owners: u128) -> Self {
        let bus = bus(1);
        let roots = Arc::new(Roots::default());
        let targets: Arc<dyn WaitTargets> = roots.clone();
        bus.set_capacity_wait_targets(Arc::downgrade(&targets));
        for owner in 1..=owners {
            bus.subscribe(Subscription::messages_to(
                id("subscription", owner),
                id("agent", owner),
            ))
            .unwrap();
            // Fill each destination independently without creating a capacity wait.
            let seed = Send::new(0, owner as u32, &[owner]);
            bus.publish((*seed.event).clone()).unwrap();
        }
        Self { bus, roots }
    }

    fn retry(&self, send: &Send) -> ActivityPublication {
        self.bus
            .retry_activity_publication(&send.event, &send.activity, &send.receipt, &send.watch)
            .unwrap()
    }

    fn drain(&self, owner: u128) -> Vec<ObjectId> {
        self.bus
            .drain(&id("agent", owner), Delivery::Wake, usize::MAX)
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    fn waiting(&self, send: &Send) {
        self.roots.0.lock().unwrap().insert(
            send.activity.clone(),
            WaitTarget::Reply {
                request: send.receipt.clone(),
                target: None,
            },
        );
    }
}

#[test]
fn two_busy_roots_exchange_one_and_one_hundred_messages_in_source_order() {
    for messages in [1, 100] {
        let scene = Scene::new(2);
        let first = Send::new(1, 1, &[2]);
        assert_eq!(
            scene.bus.publish_activity(&first.event, None).unwrap(),
            ActivityPublication::AtCapacity
        );
        assert_eq!(scene.retry(&first), ActivityPublication::AtCapacity);
        scene.waiting(&first);

        let mut at_a = vec![id("event", 1)];
        for n in 1..=messages {
            let send = Send::new(2, n, &[1]);
            assert_eq!(
                scene.bus.publish_activity(&send.event, None).unwrap(),
                ActivityPublication::AtCapacity
            );
            assert!(matches!(
                scene.retry(&send),
                ActivityPublication::Published(_)
            ));
            assert!(matches!(
                scene.retry(&send),
                ActivityPublication::Published(_)
            ));
            at_a.push(send.event.id.clone());
        }
        assert_eq!(scene.drain(1), at_a);
        assert_eq!(scene.drain(2), [id("event", 2)]);
        assert!(first.notified.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            scene.retry(&first),
            ActivityPublication::Published(_)
        ));
        let mut at_b = scene.drain(2);
        for n in 2..=messages {
            let send = Send::new(1, n, &[2]);
            assert!(matches!(
                scene.bus.publish_activity(&send.event, None).unwrap(),
                ActivityPublication::Published(_)
            ));
            at_b.extend(scene.drain(2));
        }
        assert_eq!(
            at_b,
            (1..=messages)
                .map(|n| Send::new(1, n, &[2]).event.id.clone())
                .collect::<Vec<_>>()
        );
        let counts = scene.bus.capacity_cycle_counts();
        assert_eq!(counts.admitted_publications, u64::from(messages));
        assert_eq!(
            counts.max_excess,
            BTreeMap::from([(id("agent", 1), messages as usize)])
        );
        assert_eq!(
            counts.check_steps,
            BTreeMap::from([(1, 1), (2, u64::from(messages))])
        );
        assert_eq!(scene.bus.delivery_counts().dropped, 0);
    }
}

#[test]
fn three_party_cycle_preserves_atomic_fanout_and_wakes_an_unrelated_publisher() {
    let scene = Scene::new(5);
    let a = Send::new(1, 1, &[2]);
    let b = Send::new(2, 1, &[3]);
    let bystander = Send::new(5, 1, &[1]);
    for s in [&a, &b, &bystander] {
        assert_eq!(scene.retry(s), ActivityPublication::AtCapacity);
        scene.waiting(s);
    }
    let c = Send::new(3, 1, &[1, 4]);
    assert_eq!(scene.retry(&c), ActivityPublication::AtCapacity);
    assert_eq!(scene.bus.capacity_cycle_counts().admitted_publications, 0);
    assert_eq!(scene.drain(4), [id("event", 4)]);
    assert!(c.notified.load(Ordering::Relaxed) > 0);
    assert!(matches!(scene.retry(&c), ActivityPublication::Published(_)));
    assert_eq!(scene.retry(&bystander), ActivityPublication::AtCapacity);
    assert_eq!(scene.drain(1), [id("event", 1), c.event.id.clone()]);
    assert_eq!(scene.drain(4), [c.event.id.clone()]);
    assert!(bystander.notified.load(Ordering::Relaxed) > 0);
    assert!(matches!(
        scene.retry(&bystander),
        ActivityPublication::Published(_)
    ));
    assert_eq!(scene.drain(1), [bystander.event.id.clone()]);
    assert_eq!(scene.drain(3), [id("event", 3)]);
    assert!(matches!(scene.retry(&b), ActivityPublication::Published(_)));
    assert_eq!(scene.drain(2), [id("event", 2)]);
    assert!(matches!(scene.retry(&a), ActivityPublication::Published(_)));
    assert_eq!(scene.drain(3), [b.event.id.clone()]);
    assert_eq!(scene.drain(2), [a.event.id.clone()]);
    let counts = scene.bus.capacity_cycle_counts();
    assert_eq!(counts.admitted_publications, 1);
    assert_eq!(counts.max_excess, BTreeMap::from([(id("agent", 1), 1)]));
}

#[test]
fn retry_waits_for_the_semantic_matchers_credit_before_closing_a_cycle() {
    let scene = Scene::new(3);
    let first = Send::new(1, 1, &[2]);
    assert_eq!(scene.retry(&first), ActivityPublication::AtCapacity);
    scene.waiting(&first);

    let matcher = id("agent", 3);
    scene.bus.bind_matcher(&matcher).unwrap();
    let mut semantic = Subscription::messages_to(id("subscription", 9), id("agent", 1));
    semantic.delivery = Delivery::Inbox;
    semantic.filter.semantic = Some("relevant".into());
    scene.bus.subscribe(semantic).unwrap();

    let closing = Send::new(2, 1, &[1]);
    assert_eq!(scene.retry(&closing), ActivityPublication::AtCapacity);
    assert_eq!(scene.bus.capacity_cycle_counts().admitted_publications, 0);
    assert_eq!(scene.drain(3), [id("event", 3)]);
    assert!(closing.notified.load(Ordering::Relaxed) > 0);
    assert!(matches!(
        scene.retry(&closing),
        ActivityPublication::Published(_)
    ));
    assert!(matches!(
        scene.retry(&closing),
        ActivityPublication::Published(_)
    ));
    assert_eq!(scene.drain(1), [id("event", 1), closing.event.id.clone()]);
    let notices = scene.bus.drain(&matcher, Delivery::Wake, usize::MAX);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].kind, iface_event::SEMANTIC_BATCH);
    assert_eq!(scene.bus.capacity_cycle_counts().admitted_publications, 1);
}

#[test]
fn simultaneous_registrations_across_partitions_admit_exactly_one() {
    let scene = Scene::new(2);
    let a = Send::new(1, 1, &[2]);
    let b = Send::new(2, 1, &[1]);
    let start = Barrier::new(2);
    let (pa, pb) = std::thread::scope(|s| {
        let pa = s.spawn(|| {
            start.wait();
            scene.retry(&a)
        });
        start.wait();
        let pb = scene.retry(&b);
        (pa.join().unwrap(), pb)
    });
    let (blocked, dest) = match (pa, pb) {
        (ActivityPublication::AtCapacity, ActivityPublication::Published(_)) => (&a, 2),
        (ActivityPublication::Published(_), ActivityPublication::AtCapacity) => (&b, 1),
        other => panic!("expected one waiter and one admission: {other:?}"),
    };
    assert_eq!(scene.drain(dest), [id("event", dest)]);
    assert!(matches!(
        scene.retry(blocked),
        ActivityPublication::Published(_)
    ));
    assert_eq!(scene.bus.capacity_cycle_counts().admitted_publications, 1);
}

#[test]
fn for_child_or_agent_calls_follow_only_live_exact_receipts() {
    let scene = Scene::new(2);
    let child = id("activity", 99);
    let root_a = id("activity", 1);
    let root_b = id("activity", 2);
    let b = Send::new(2, 1, &[1]);
    let mut a = Send::new(1, 1, &[2]);
    a.activity = child.clone();
    assert_eq!(scene.retry(&a), ActivityPublication::AtCapacity);
    scene.waiting(&a);
    scene
        .roots
        .0
        .lock()
        .unwrap()
        .insert(root_a.clone(), WaitTarget::External);
    assert_eq!(scene.retry(&b), ActivityPublication::AtCapacity);
    scene
        .roots
        .0
        .lock()
        .unwrap()
        .insert(root_a.clone(), WaitTarget::Activity(child.clone()));
    scene.roots.0.lock().unwrap().insert(
        child.clone(),
        WaitTarget::Reply {
            request: id("request", 900),
            target: None,
        },
    );
    assert_eq!(scene.retry(&b), ActivityPublication::AtCapacity);
    scene.waiting(&a);
    drop(a);
    assert_eq!(scene.retry(&b), ActivityPublication::AtCapacity);
    scene.roots.0.lock().unwrap().insert(
        child,
        WaitTarget::Reply {
            request: id("request", 901),
            target: Some(root_b),
        },
    );
    assert!(matches!(scene.retry(&b), ActivityPublication::Published(_)));
    assert_eq!(scene.bus.capacity_cycle_counts().admitted_publications, 1);
    assert_eq!(scene.drain(1), [id("event", 1), b.event.id.clone()]);
}

#[test]
fn join_rechecks_only_a_live_request_of_the_waited_activity() {
    let scene = Scene::new(1);
    let send = Send::new(2, 1, &[1]);
    let child = &send.activity;
    assert_eq!(scene.retry(&send), ActivityPublication::AtCapacity);
    scene.roots.0.lock().unwrap().insert(
        child.clone(),
        WaitTarget::Reply {
            request: id("request", 777),
            target: None,
        },
    );
    scene.bus.recheck_joined_publisher(child);
    scene.bus.recheck_joined_publisher(&id("activity", 777));
    assert_eq!(send.notified.load(Ordering::Relaxed), 0);
    scene.waiting(&send);
    scene.bus.recheck_joined_publisher(child);
    assert_eq!(send.notified.load(Ordering::Relaxed), 1);
}
