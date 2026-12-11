use agent_assembly::Registry;
use agent_base::timing;
use alloc::{sync::Arc, vec};
use iface_activity::{Activities, Activity, EndState, State, WaitCondition};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::HarnessHost;
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::Clock;

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

pub(super) fn running(r: &Registry, name: &str) -> Activity {
    let owner = super::member(r, name);
    let host = r.require::<Arc<dyn HarnessHost>>();
    host.send(&owner, &owner, None, Value::Unit).unwrap();
    host.wake_one().unwrap().unwrap();
    let a = r.require::<Arc<dyn Activities>>().next(0).unwrap();
    assert_eq!(a.start.agent, owner);
    a
}

fn subscribe(events: &dyn Events, key: &ObjectId, owner: &ObjectId, source: &ObjectId, kind: &str) {
    events
        .subscribe(Subscription {
            id: key.clone(),
            owner: owner.clone(),
            filter: Filter {
                kind: Some(kind.into()),
                scope: ObjectScope::Source(source.clone()),
                attributes: vec![],
                semantic: None,
            },
            delivery: Delivery::Inbox,
            coalesce: false,
        })
        .unwrap();
}

pub(super) fn run(r: &Registry) {
    let _manual = super::manual_fixture(r);
    let acts = r.require::<Arc<dyn Activities>>();
    let events = r.require::<Arc<dyn Events>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let watched = running(r, "d53-monitor-target");
    let other = running(r, "d53-background");
    let monitor = super::member(r, "d53-monitor");
    subscribe(
        events.as_ref(),
        &id("subscription", 614),
        &monitor,
        &watched.id,
        "activity.state",
    );

    let key = id("subscription", 615);
    let until = WaitCondition::Event {
        subscription: key.clone(),
    };
    acts.wait(&watched.id, watched.resume.clone(), until.clone())
        .unwrap();
    let _ = timing::finish();
    timing::start(16384);
    for i in 0..10 {
        acts.yield_ready(&other.id, other.resume.clone()).unwrap();
        assert_eq!(acts.next(0).unwrap().id, other.id);
        events
            .publish(Event {
                id: id("event", 300 + i),
                kind: "d53.delivery".into(),
                source: other.id.clone(),
                related: vec![],
                time_ns: clock.now_ns(),
                cause: None,
                attributes: vec![],
                content: Value::U64(i as u64),
            })
            .unwrap();
        assert_eq!(
            acts.get(&watched.id).unwrap().state,
            State::Waiting(until.clone())
        );
    }
    super::d53::finish_capture();
    super::d53::value("background_transitions", 20);
    super::d53::value("unrelated_events", 10);
    assert!(acts.interrupt_wait(&watched.id, &until));
    assert_eq!(acts.next(0).unwrap().id, watched.id);

    subscribe(
        events.as_ref(),
        &key,
        &watched.start.agent,
        &other.id,
        "d53.match",
    );
    acts.wait(&watched.id, watched.resume, until).unwrap();
    events
        .publish(Event {
            id: id("event", 400),
            kind: "d53.match".into(),
            source: other.id.clone(),
            related: vec![],
            time_ns: clock.now_ns(),
            cause: None,
            attributes: vec![],
            content: Value::U64(123),
        })
        .unwrap();
    assert_eq!(acts.next(0).unwrap().id, watched.id);
    acts.finish(&watched.id, EndState::Completed(None)).unwrap();
    acts.finish(&other.id, EndState::Completed(None)).unwrap();
    let expected = [
        "waiting",
        "ready",
        "running",
        "waiting",
        "ready",
        "running",
        "completed",
    ];
    let notices = events.drain(&monitor, Delivery::Inbox, 32);
    assert_eq!(notices.len(), expected.len());
    for (e, to) in notices.iter().zip(expected) {
        assert_eq!(e.source, watched.id);
        let state = e.attributes.iter().find(|a| a.name == "to").unwrap();
        assert_eq!(state.value, Value::Text(to.into()));
    }
    assert!(events.drain(&monitor, Delivery::Inbox, 1).is_empty());
}
