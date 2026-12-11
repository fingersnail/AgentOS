use super::{parallel, rendezvous};
use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{format, string::{String, ToString}, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_activity::Activities;
use iface_context::{CONTEXT_GROWTH, Contexts, Part, SegmentKind};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::Value;
use iface_object::{ObjectData, ObjectId, Objects};
use iface_platform::{Clock, Entropy};

const MEMBERS: usize = 4;
const ROUNDS: u8 = 3;

pub fn context_growth(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let events = r.require::<Arc<dyn Events>>();
    let entropy = r.require::<Arc<dyn Entropy>>();
    let target = contexts.create(SegmentKind::User).unwrap();
    let owners = ["review.growth.first", "review.growth.second"].map(|name| crate::member(r, name));
    for owner in &owners {
        let mut bytes = [0; 16];
        entropy.fill(&mut bytes).unwrap();
        events
            .subscribe(Subscription {
                id: ObjectId {
                    kind: "subscription".into(),
                    random: u128::from_le_bytes(bytes),
                },
                owner: owner.clone(),
                filter: Filter {
                    kind: Some(CONTEXT_GROWTH.into()),
                    scope: ObjectScope::Source(target.clone()),
                    attributes: vec![],
                    semantic: None,
                },
                delivery: Delivery::Wake,
                coalesce: false,
            })
            .unwrap();
    }
    let observe = |text: &str| {
        contexts.append(&target, Part::Text(text.into())).unwrap();
        owners.each_ref().map(|owner| {
            let wakes = events.drain(owner, Delivery::Wake, usize::MAX);
            let [event] = wakes.as_slice() else { panic!("expected one growth wake per subscriber") };
            let bytes = event.attributes.iter().find(|attr| attr.name == "bytes").unwrap();
            let Value::U64(bytes) = bytes.value else { panic!("expected growth byte count") };
            serde_json::json!({
                "agent": owner.to_string(), "event": event.id.to_string(), "source": event.source.to_string(), "bytes": bytes
            })
        })
    };
    let before = observe("before");
    let after = observe("after");
    let record = serde_json::json!({
        "context": target.to_string(), "subscribers": owners.each_ref().map(ToString::to_string), "before": before, "after": after
    });
    print(format_args!("m4 review-17 {record}\nreview-17: ok\n"));
}

fn data(writer: usize, turn: u8) -> ObjectData {
    ObjectData {
        bytes: vec![writer as u8, turn],
        references: vec![],
    }
}

struct Writer {
    index: usize,
    source: ObjectId,
    objects: Arc<dyn Objects>,
    arrived: Arc<AtomicUsize>,
}

impl Harness for Writer {
    fn step(&self, input: Input) -> Result<Step, String> {
        assert!(
            input
                .events
                .iter()
                .any(|e| e.kind == "message" && e.content == Value::U64(self.index as u64))
        );
        rendezvous(&self.arrived, MEMBERS);
        for turn in 1..=ROUNDS {
            let version = self
                .objects
                .update(&self.source, data(self.index, turn))
                .unwrap();
            print(format_args!("commit {} {turn} {version}\n", self.index));
        }
        Ok(agent_services::system::step(Continuation::Finished))
    }
}

pub fn run(r: &Registry) {
    let _claims = crate::manual_fixture(r);
    let objects = r.require::<Arc<dyn Objects>>().clone();
    let events = r.require::<Arc<dyn Events>>().clone();
    let entropy = r.require::<Arc<dyn Entropy>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let sources: Vec<_> = (0..MEMBERS)
        .map(|i| objects.create("environment-region", data(i, 0)).unwrap().id)
        .collect();
    let arrived = Arc::new(AtomicUsize::new(0));
    let agents: Vec<_> = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let writer = Writer {
                index,
                source: source.clone(),
                objects: objects.clone(),
                arrived: arrived.clone(),
            };
            agent_services::system::mount(r, &format!("test-commit-{index}"), Arc::new(writer))
                .unwrap()
        })
        .collect();
    for (reader, agent) in agents.iter().enumerate() {
        for (writer, source) in sources.iter().enumerate().filter(|(i, _)| *i != reader) {
            let mut nonce = [0; 16];
            entropy.fill(&mut nonce).unwrap();
            events
                .subscribe(Subscription {
                    id: ObjectId {
                        kind: "subscription".into(),
                        random: u128::from_le_bytes(nonce),
                    },
                    owner: agent.clone(),
                    delivery: Delivery::Inbox,
                    coalesce: false,
                    filter: Filter {
                        kind: Some("object.updated".into()),
                        scope: ObjectScope::Source(source.clone()),
                        attributes: vec![],
                        semantic: None,
                    },
                })
                .unwrap();
            print(format_args!("subscription {reader} {writer}\n"));
        }
    }
    let writers = AtomicUsize::new(MEMBERS);
    let host = r.require::<Arc<dyn HarnessHost>>();
    let activities = r.require::<Arc<dyn Activities>>().clone();
    for (i, agent) in agents.iter().enumerate() {
        host.send(agent, agent, None, Value::U64(i as u64)).unwrap();
        host.wake_one().unwrap().expect("writer activity");
    }
    let started = clock.now_ns();
    parallel(r, move |cpu| {
        if cpu < MEMBERS {
            let activity = activities.next(cpu as u32).expect("scheduled writer");
            assert!(agents.contains(&activity.start.agent));
            activities.execute(&activity).expect("writer step");
            writers.fetch_sub(1, Ordering::Release);
        } else {
            let reader = cpu - MEMBERS;
            loop {
                // Sample before draining, so the final drain happens after all writers returned.
                let finished = writers.load(Ordering::Acquire) == 0;
                let batch = events.drain(&agents[reader], Delivery::Inbox, 32);
                if batch.is_empty() && finished {
                    break;
                }
                for event in batch {
                    let writer = sources.iter().position(|id| id == &event.source).unwrap();
                    assert_eq!(event.kind, "object.updated");
                    let Value::U64(version) = event.content else {
                        panic!("notification lacks version")
                    };
                    // Events order updates but do not pin their historical
                    // payload; delivery observes the current revision.
                    let visible = objects.read(&event.source, None).unwrap();
                    assert!(visible.revision.version >= version);
                    let [author, turn] = visible.data.bytes.as_slice() else {
                        panic!("bad commit contents")
                    };
                    print(format_args!(
                        "notice {reader} {writer} {version} {} {author} {turn} {:032x}\n",
                        visible.revision.version, event.id.random
                    ));
                }
                core::hint::spin_loop();
            }
        }
    });
    print(format_args!("notices-end {}\n", clock.now_ns() - started));
}
