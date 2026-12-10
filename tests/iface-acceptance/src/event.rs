use crate::id;
use iface_event::{Attribute, Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::ObjectId;

fn attribute(label: &str) -> Attribute {
    Attribute {
        name: "category".into(),
        value: Value::Text(label.into()),
    }
}

fn event(n: u128, source: &ObjectId, kind: &str) -> Event {
    Event {
        id: id("event", n),
        kind: kind.into(),
        source: source.clone(),
        related: vec![],
        time_ns: n.try_into().unwrap(),
        cause: None,
        attributes: vec![attribute("perf")],
        content: Value::Unit,
    }
}

fn subscription(n: u128, source: &ObjectId, kind: &str, label: &str) -> Subscription {
    Subscription {
        id: id("subscription", n),
        owner: id("agent", n),
        delivery: Delivery::Wake,
        coalesce: false,
        filter: Filter {
            kind: Some(kind.into()),
            scope: ObjectScope::Source(source.clone()),
            attributes: vec![attribute(label)],
            semantic: None,
        },
    }
}

fn take_wake(bus: &dyn Events) -> Option<(ObjectId, std::sync::Arc<Event>)> {
    let index = bus.partitioned_wakes().expect("wake index");
    let partition = index.oldest_partition(0, 0)?;
    let (owner, event, _permit) = index.reserve_shared_wake(partition, &Default::default())?;
    Some((std::sync::Arc::unwrap_or_clone(owner), event))
}

pub fn precise_wakes(bus: &dyn Events) {
    let source = id("document", 1);
    let other = id("document", 2);
    for sub in [
        subscription(1, &source, "updated", "perf"),
        subscription(2, &source, "updated", "perf"),
        subscription(3, &other, "updated", "perf"),
        subscription(4, &source, "created", "perf"),
        subscription(5, &source, "updated", "design"),
    ] {
        bus.subscribe(sub).unwrap();
    }
    let changed = event(10, &source, "updated");
    bus.publish(changed.clone()).unwrap();
    let mut owners = vec![];
    for _ in 0..2 {
        let (owner, wake) = take_wake(bus).expect("missing wake");
        assert_eq!(wake.id, changed.id);
        owners.push(owner);
    }
    owners.sort();
    assert_eq!(owners, [id("agent", 1), id("agent", 2)]);
    assert_eq!(take_wake(bus), None, "unmatched or duplicate wake");
}

pub fn coalesced_wake(bus: &dyn Events) {
    let source = id("document", 1);
    let mut sub = subscription(7, &source, "updated", "perf");
    sub.coalesce = true;
    bus.subscribe(sub.clone()).unwrap();
    for n in 1..=3 {
        bus.publish(event(n, &source, "updated")).unwrap();
    }
    let (owner, merged) = take_wake(bus).expect("coalesced wake");
    assert_eq!(owner, sub.owner);
    assert_eq!(merged.source, source);
    assert_eq!(take_wake(bus), None);
}

/// Use a fresh bus with capacity three. Distinct kinds cannot be coalesced.
pub fn bounded_ordered_inbox(bus: &dyn Events) {
    let source = id("document", 1);
    let mut sub = subscription(9, &source, "updated", "perf");
    sub.delivery = Delivery::Inbox;
    sub.filter.kind = None;
    bus.subscribe(sub.clone()).unwrap();
    for n in 1..=5 {
        bus.publish(event(n, &source, &format!("kind-{n}")))
            .unwrap();
    }
    let first = bus.drain(&sub.owner, Delivery::Inbox, 2);
    let last = bus.drain(&sub.owner, Delivery::Inbox, 8);
    assert_eq!(first.len(), 2);
    assert_eq!(last.len(), 1);
    let ids: Vec<_> = first.into_iter().chain(last).map(|e| e.id).collect();
    assert_eq!(ids, [id("event", 3), id("event", 4), id("event", 5)]);
    assert!(bus.drain(&sub.owner, Delivery::Inbox, 1).is_empty());
    assert_eq!(take_wake(bus), None);
}
