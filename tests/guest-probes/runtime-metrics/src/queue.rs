use super::{Registry, Samples, object};
use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_activity::{Activities, ResumeState, Start, State, WaitCondition};
use iface_environment::{
    Builtins, Environments, Implementor, Interface, Invocation, Signature, ValueType,
};
use iface_event::{
    ActivityPublication, Delivery, Event, Events, Filter, ObjectScope, Subscription,
};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::{Call, CallOutcome, Value};
use iface_object::ObjectId;
use iface_platform::Locked;
use iface_system_agent::{SharedState, SystemServices, step};

const FILL: &str = "m8.queue.fill";
const DIRECT: &str = "m8.queue.publish";
const MERGE: &str = "m8.queue.merge";
const KEEP: &str = "m8.queue.keep";

struct Publisher {
    target: ObjectId,
    env: Arc<dyn Environments>,
    builtins: Arc<dyn Builtins>,
    round: AtomicU64,
    request: SharedState<Option<ObjectId>>,
    reply: SharedState<Option<Vec<Value>>>,
}

impl Harness for Publisher {
    fn step(&self, input: Input) -> Result<Step, String> {
        if let Some(request) = self.request.with(Option::take) {
            let values = self
                .env
                .take_reply_result(&input.caller.activity, &request)
                .expect("resumed without published event or agent reply")
                .unwrap();
            self.reply.with(|reply| *reply = Some(values));
            return Ok(step(Continuation::Finished));
        }
        let outcome = if self.round.load(Ordering::Acquire) % 2 == 0 {
            self.builtins
                .invoke(
                    &input.caller,
                    Call {
                        name: "event.publish".into(),
                        arguments: vec![Value::Text(DIRECT.into()), Value::Text("body".into())],
                    },
                )
                .unwrap()
        } else {
            let interface = Interface {
                signature: Signature {
                    parameters: Vec::new(),
                    returns: vec![ValueType::U64],
                },
                implementor: Implementor::Agent(self.target.clone()),
            };
            let Invocation::Outcome(result) = self
                .env
                .prepare_call(&input.caller, interface, Vec::new())
                .unwrap()
            else {
                panic!("expected Agent call")
            };
            result
        };
        let CallOutcome::Pending(request) = outcome else {
            panic!("full receiver must suspend publisher")
        };
        self.request.with(|slot| *slot = Some(request.clone()));
        Ok(step(Continuation::Wait(WaitCondition::InterfaceReply(
            request,
        ))))
    }
}

fn event(source: &ObjectId, kind: &str, n: u64) -> Event {
    Event {
        id: object("m8-queue-event", n.into()),
        kind: kind.into(),
        source: source.clone(),
        related: Vec::new(),
        cause: None,
        time_ns: 0,
        attributes: Vec::new(),
        content: Value::U64(n),
    }
}

pub(super) fn run(r: &Registry) {
    let mut samples = Samples::new(r);
    let services = r.require::<SystemServices>();
    let bus = r.require::<Arc<dyn Events>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let manual = activities.set_manual_claims(true);
    // Admission and reply both require a live recipient. Manual claims keep its
    // inbox under this scenario’s control while the publisher waits for capacity.
    let target = services.host.mount("m8-queue-target", Arc::new(super::steps::Action(|_| {}))).unwrap();
    let publisher = Arc::new(Publisher {
        target: target.clone(),
        env: r.require::<Arc<dyn Environments>>().clone(),
        builtins: r.require::<Arc<dyn Builtins>>().clone(),
        round: AtomicU64::default(),
        request: services.state(None),
        reply: services.state(None),
    });
    let owner = services
        .host
        .mount("m8-queue-publisher", publisher.clone())
        .unwrap();
    let (program, environment) = services.host.describe(&owner).unwrap();
    let start = Start {
        agent: owner.clone(),
        program,
        environment,
        input: None,
        parent: None,
        cause: None,
        resume: ResumeState::System {
            step: 0,
            saved: Vec::new(),
        },
    };
    for (i, (kind, delivery, coalesce)) in [
        (FILL, Delivery::Wake, false),
        (DIRECT, Delivery::Wake, false),
        (FILL, Delivery::Inbox, false),
        (MERGE, Delivery::Inbox, true),
        (KEEP, Delivery::Inbox, false),
    ]
    .into_iter()
    .enumerate()
    {
        bus.subscribe(Subscription {
            id: object("subscription", 0x8250 + i as u128),
            owner: target.clone(),
            delivery,
            coalesce,
            filter: Filter {
                kind: Some(kind.into()),
                scope: ObjectScope::Source(owner.clone()),
                attributes: Vec::new(),
                semantic: None,
            },
        })
        .unwrap();
    }
    let mut capacity = 0;
    while matches!(
        bus.publish_activity(&event(&owner, FILL, capacity), None)
            .unwrap(),
        ActivityPublication::Published(_)
    ) {
        capacity += 1;
        assert!(capacity < 4096, "unbounded activity wake admission");
    }
    assert!(capacity >= 2);
    bus.drain(&target, Delivery::Wake, usize::MAX);
    bus.drain(&target, Delivery::Inbox, usize::MAX);
    let cpu = (samples.cpu)();
    for n in 0..samples.count as u64 {
        publisher.round.store(n, Ordering::Release);
        let base = (n + 1) * (capacity + 3);
        for offset in 0..capacity {
            bus.publish(event(&owner, FILL, base + offset)).unwrap();
        }
        let id = activities.create(start.clone()).unwrap();
        let active = activities.next_shared(cpu).unwrap();
        assert_eq!(active.id, id);
        services.host.execute(&active).unwrap();
        let request = publisher
            .request
            .with(|slot| slot.clone())
            .expect("publisher request");
        let parked = activities.get_shared(&id).unwrap().state
            == State::Waiting(WaitCondition::InterfaceReply(request.clone()));
        let backlog = bus
            .wake_backlog()
            .into_iter()
            .find(|b| b.owner == target)
            .unwrap();
        let full = backlog.pending as u64 == capacity;
        let first = bus.drain(&target, Delivery::Wake, 1);
        let mut tail = bus.drain(&target, Delivery::Wake, usize::MAX);
        let committed = tail.pop().expect("admitted publication");
        let missing = (first.len() + tail.len()).abs_diff(capacity as usize);
        let unordered = first
            .iter()
            .chain(&tail)
            .enumerate()
            .filter(|(i, e)| e.content != Value::U64(base + *i as u64))
            .count();
        let expected = if n % 2 == 0 {
            assert_eq!(committed.kind, DIRECT);
            vec![Value::Object(committed.id)]
        } else {
            assert_eq!(committed.content, Value::Object(request.clone()));
            let reply = vec![Value::U64(n)];
            publisher.env.reply(&id, &request, &target, &reply).unwrap();
            reply
        };
        let resumed = activities
            .next_shared(cpu)
            .expect("caller released from its wait");
        assert_eq!(resumed.id, id);
        services.host.execute(&resumed).unwrap();
        let completed = publisher.reply.with(Option::take) == Some(expected);
        for (kind, delta) in [(MERGE, 0), (KEEP, 1), (MERGE, 2)] {
            bus.publish(event(&owner, kind, base + capacity + delta))
                .unwrap();
        }
        let inbox = bus.drain(&target, Delivery::Inbox, usize::MAX);
        let expected = (base + 2..base + capacity)
            .chain([base + capacity + 1, base + capacity + 2])
            .map(Value::U64);
        let bad_inbox = !inbox.into_iter().map(|e| e.content).eq(expected);
        let largest = bus
            .wake_backlog()
            .into_iter()
            .find(|b| b.owner == target)
            .unwrap()
            .max_pending;
        samples.push_on(
            cpu,
            [
                unordered as u64,
                bad_inbox.into(),
                missing as u64 + u64::from(!completed),
                (largest as u64).saturating_sub(capacity),
                full.into(),
                parked.into(),
            ],
        );
    }
    activities.set_manual_claims(manual);
    samples.finish("m8-event-queue");
}
