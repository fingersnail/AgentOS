use alloc::format;
use agent_assembly::Registry;
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec, vec::Vec};
use iface_context::SCRATCH_KIND;
use iface_event::Events;
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::Locked;
use iface_system_agent::{SharedState, SystemServices, step};
use iface_activity::Activities;
use iface_context::{Contexts, SegmentKind};
use iface_event::{Delivery, Event, Filter, ObjectScope, SEMANTIC_UNCHECKED, Subscription};
use iface_measure::Measurements;
use iface_platform::Clock;
use iface_serial::SerialDevice;

struct Recorder(SharedState<Vec<Event>>);
impl Harness for Recorder {
    fn step(&self, input: Input) -> Result<Step, String> {
        self.0.with(|v| v.extend(input.events));
        Ok(step(Continuation::Finished))
    }
}
fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: n,
    }
}
pub fn run(r: &Registry) {
    let services = r.require::<SystemServices>();
    let events = r.require::<Arc<dyn Events>>();
    let acts = r.require::<Arc<dyn Activities>>();
    let settle = r.require::<agent_assembly::RunUntilIdle>().0;
    let clock = r.require::<Arc<dyn Clock>>();
    let measurements = r.require::<Arc<dyn Measurements>>();
    measurements.enable(true);
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let source = r
        .require::<Arc<dyn Contexts>>()
        .create(SegmentKind::Model)
        .unwrap();
    let plain = Arc::new(Recorder(services.state(vec![])));
    let performance = Arc::new(Recorder(services.state(vec![])));
    let schema = Arc::new(Recorder(services.state(vec![])));
    let a = services
        .host
        .mount("semantic.probe.plain", plain.clone())
        .unwrap();
    let b = services
        .host
        .mount("semantic.probe.performance", performance.clone())
        .unwrap();
    let c = services
        .host
        .mount("semantic.probe.schema", schema.clone())
        .unwrap();
    let subscriptions = [
        (1, &a, None),
        (2, &b, Some("performance regression")),
        (3, &c, Some("database schema change")),
    ]
    .map(|(i, owner, condition)| Subscription {
        id: id("subscription", i),
        owner: owner.clone(),
        delivery: Delivery::Wake,
        coalesce: false,
        filter: Filter {
            kind: Some("document.changed".into()),
            scope: ObjectScope::Source(source.clone()),
            attributes: vec![],
            semantic: condition.map(String::from),
        },
    });
    for subscription in &subscriptions {
        events.subscribe(subscription.clone()).unwrap();
    }
    for (i, kind) in [(4, "object.created"), (5, "model.completed")] {
        events
            .subscribe(Subscription {
                id: id("subscription", i),
                owner: a.clone(),
                delivery: Delivery::Inbox,
                coalesce: false,
                filter: Filter {
                    kind: Some(kind.into()),
                    scope: ObjectScope::Any,
                    attributes: if kind == "object.created" {
                        vec![iface_event::Attribute {
                            name: "object_type".into(),
                            value: Value::Text(SCRATCH_KIND.into()),
                        }]
                    } else {
                        vec![]
                    },
                    semantic: Some("record noteworthy operations".into()),
                },
            })
            .unwrap();
    }
    for round in 1..=4 {
        let event = id("event", round);
        let unchecked = round == 2 || round == 4;
        let expected_wakes = [usize::from(unchecked), usize::from(round != 1)];
        let mut revoked = false;
        let before = events.semantic_counts();
        assert!(
            events
                .publish(Event {
                    id: event.clone(),
                    kind: "document.changed".into(),
                    source: source.clone(),
                    related: vec![],
                    cause: None,
                    time_ns: clock.now_ns(),
                    attributes: vec![],
                    content: Value::Text("spelling correction".into())
                })
                .unwrap()
                .is_empty()
        );
        let deadline = clock.now_ns() + 12_000_000_000;
        let mut metrics = BTreeMap::new();
        let mut measured_unchecked = 0;
        let read_metrics = |metrics: &mut BTreeMap<_, _>, delivered: &mut u64| {
            for row in measurements.drain(0, usize::MAX).records {
                if row.object.as_ref() == Some(&event) && row.kind.starts_with("semantic.") {
                    if row.kind == SEMANTIC_UNCHECKED {
                        assert_eq!(row.value, 1);
                        *delivered += row.value;
                    } else {
                        metrics.insert(row.kind, row.value);
                    }
                }
            }
        };
        loop {
            services.host.tick();
            read_metrics(&mut metrics, &mut measured_unchecked);
            if round == 3 && !revoked && metrics.contains_key("semantic.indexed") {
                // The fixture releases both Match replies only after this claimed subscription is gone.
                events.unsubscribe(&subscriptions[1].id).unwrap();
                revoked = true;
                serial
                    .write(b"semantic-subscribe: claimed subscription revoked\n")
                    .unwrap();
            }
            if metrics.contains_key("semantic.elapsed_ns")
                && [&a, &b, &c]
                    .iter()
                    .all(|owner| events.pending_wakes(owner).is_empty())
                && acts.ready_queue().is_empty()
            {
                // A carrier may already hold the wake and still be binding its
                // activity. Drain its registered job before checking delivery.
                settle();
                if plain.0.with(|seen| !seen.is_empty())
                    && [&performance, &schema]
                        .iter()
                        .zip(expected_wakes)
                        .all(|(probe, n)| probe.0.with(|seen| seen.len() >= n))
                {
                    break;
                }
            }
            assert!(clock.now_ns() < deadline, "semantic decision deadline");
        }
        read_metrics(&mut metrics, &mut measured_unchecked);
        assert_eq!(metrics["semantic.indexed"], 3);
        let matched = metrics["semantic.matches"];
        let decided = metrics["semantic.decided"];
        assert_eq!(matched, u64::from(revoked));
        assert_eq!(
            decided,
            match round {
                2 => 0,
                3 => 1,
                _ => 2,
            }
        );
        assert_eq!(
            metrics.get("semantic.timeout").copied().unwrap_or(0),
            u64::from(round == 2)
        );
        assert_eq!(
            metrics.get("semantic.model_failed").copied().unwrap_or(0),
            u64::from(round == 4)
        );
        let raw = plain.0.with(core::mem::take);
        let internal = events.drain(&a, Delivery::Inbox, usize::MAX);
        assert_eq!(
            internal
                .iter()
                .filter(|e| e.kind == "object.created" && e.source.kind == SCRATCH_KIND)
                .count(),
            1
        );
        assert_eq!(
            internal
                .iter()
                .filter(|e| e.kind == "model.completed")
                .count(),
            usize::from(round == 1 || round == 3)
        );
        assert!(internal.iter().all(|e| {
            e.attributes
                .iter()
                .any(|a| a.name == SEMANTIC_UNCHECKED && a.value == Value::Bool(true))
        }));
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0].id, event);
        assert!(raw[0].attributes.is_empty());
        let wakes = [&performance, &schema].map(|probe| {
            let received = probe.0.with(core::mem::take);
            for delivery in &received {
                assert_eq!(delivery.id, event);
                let mark = delivery
                    .attributes
                    .iter()
                    .find(|attr| attr.name == SEMANTIC_UNCHECKED);
                assert_eq!(
                    mark.map(|attr| &attr.value),
                    unchecked.then_some(&Value::Bool(true))
                );
            }
            received.len()
        });
        assert_eq!(wakes, expected_wakes);
        let received_unchecked = if unchecked {
            wakes.iter().sum::<usize>() as u64
        } else {
            0
        };
        assert_eq!(measured_unchecked, received_unchecked);
        let after = events.semantic_counts();
        assert_eq!(
            after.unchecked_deliveries - before.unchecked_deliveries,
            received_unchecked + internal.len() as u64
        );
        assert_eq!(
            after.late_expired - before.late_expired,
            if round == 2 { 2 } else { 0 }
        );
        assert_eq!(after.revoked - before.revoked, u64::from(revoked));
        assert_eq!(
            (after.recreated, after.duplicate),
            (before.recreated, before.duplicate)
        );
        if revoked {
            events.subscribe(subscriptions[1].clone()).unwrap();
        }
        let [performance_wakes, schema_wakes] = wakes;
        let elapsed = metrics["semantic.elapsed_ns"];
        serial.write(format!("semantic-subscribe: round={round} indexed=3 conditions=2 matched={matched} decided={decided} plain_wakes=1 performance_wakes={performance_wakes} schema_wakes={schema_wakes} elapsed_ns={elapsed}\n").as_bytes()).unwrap();
    }
    serial.write(b"semantic-subscribe: ok\n").unwrap();
}
