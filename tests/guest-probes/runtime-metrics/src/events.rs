use super::{
    Registry, Samples,
    steps::{Action, message},
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{
    AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use iface_activity::Activities;
use iface_event::Events;
use iface_harness::Input;
use iface_kernel::Value;
use iface_platform::Clock;
use iface_system_agent::SystemServices;

#[repr(align(64))]
struct LockCount(AtomicU64);

/// Counts only acquisitions of the event bus's central state lock.
pub struct EventLockCounts {
    rows: Box<[LockCount]>,
    cpu: fn() -> u32,
}
impl EventLockCounts {
    pub fn new(cpus: u32, cpu: fn() -> u32) -> Self {
        Self {
            rows: (0..cpus).map(|_| LockCount(AtomicU64::new(0))).collect(),
            cpu,
        }
    }
    pub fn acquired(&self) {
        self.rows[(self.cpu)() as usize].0.fetch_add(1, Relaxed);
    }

    fn read(&self, cpu: u32) -> u64 {
        self.rows[cpu as usize].0.load(Relaxed)
    }
}

pub fn unobserved(r: &Registry, allocations: impl Fn(u32) -> u64) {
    let mut samples = Samples::new(r);
    let clock = r.require::<Arc<dyn Clock>>();
    let bus = r.require::<Arc<dyn Events>>();
    let locks = r.require::<Arc<EventLockCounts>>();
    let source = super::object("agent", 0x8251);
    let publications = bus
        .unobserved_publications_for("m8.unobserved", &source, &[])
        .expect("source publication counter");
    let cpu = (samples.cpu)();
    let control = locks.read(cpu);
    let _ = bus.delivery_counts();
    assert!(
        locks.read(cpu) > control,
        "lock measurement must observe an actual bus lock"
    );
    for ordinal in 0..samples.count {
        let locked = locks.read(cpu);
        let allocated = allocations(cpu);
        let begin = clock.now_ns();
        assert!(publications.count_object_event(&source, &mut || (source.random << 64) | ordinal as u128), "unexpected observer");
        let duration = clock.now_ns() - begin;
        let allocations = allocations(cpu) - allocated;
        assert_eq!(
            (samples.cpu)(),
            cpu,
            "publisher migrated between counter snapshots"
        );
        samples.push_on(cpu, [duration, allocations, locks.read(cpu) - locked]);
    }
    let subscription = super::object("subscription", 0x8251);
    bus.subscribe(iface_event::Subscription {
        id: subscription.clone(),
        owner: source.clone(),
        delivery: iface_event::Delivery::Inbox,
        coalesce: false,
        filter: iface_event::Filter {
            kind: Some("m8.unobserved".into()),
            scope: iface_event::ObjectScope::Source(source.clone()),
            attributes: alloc::vec![],
            semantic: None,
        },
    })
    .unwrap();
    assert!(!publications.count_object_event(&source, &mut || unreachable!()), "publisher ignored its new observer");
    bus.unsubscribe(&subscription).unwrap();
    samples.finish("m8-unobserved-event");
}

#[derive(Default)]
struct WakeSamples {
    armed: AtomicU64,
    count: AtomicU64,
    queued: AtomicU64,
    ready_at: AtomicU64,
    cpu: AtomicU32,
    completed: AtomicU64,
}

pub(super) fn wake(r: &Registry) {
    let mut samples = Samples::new(r);
    let service = r.require::<SystemServices>();
    let bus = r.require::<Arc<dyn Events>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let capture = Arc::new(WakeSamples::default());
    let completed = capture.clone();
    let owner = service
        .host
        .mount(
            "m8-event-wake",
            Arc::new(Action(move |input: Input| {
                let [event] = input.events.as_slice() else {
                    panic!("unexpected wake cardinality")
                };
                let Value::U64(n) = event.content else {
                    panic!("unexpected wake payload")
                };
                assert_eq!(event.id.random, u128::from(n));
                completed.completed.store(n, Release);
            })),
        )
        .unwrap();
    let queue = capture.clone();
    let queue_clock = clock.clone();
    let recipient = owner.clone();
    assert!(
        bus.observe_wake_deliveries(Some(Arc::new(move |event, owner| {
            if owner == &recipient && event.id.random == u128::from(queue.armed.load(Acquire)) {
                queue.queued.store(queue_clock.now_ns(), Release);
            }
        })))
    );
    let mut publication = alloc::vec::Vec::with_capacity(samples.count);
    let mut admission = alloc::vec::Vec::with_capacity(samples.count);
    let mut cross_cpu = 0usize;
    let ready = capture.clone();
    let target = owner.clone();
    assert!(
        activities.set_ready_observer(Some(Arc::new(move |activity, at, cpu| {
            let Some(cause) = &activity.start.cause else {
                return;
            };
            if activity.start.agent == target
                && cause.kind == "event"
                && cause.random == u128::from(ready.armed.load(Acquire))
            {
                ready.ready_at.store(at, Relaxed);
                ready.cpu.store(cpu, Relaxed);
                ready.count.fetch_add(1, Release);
            }
        })))
    );
    for n in 1..=samples.count as u64 {
        let event = message(&owner, n, u128::from(n));
        capture.armed.store(n, Release);
        let before = capture.count.load(Acquire);
        let publisher = (samples.cpu)();
        let start = clock.now_ns();
        bus.publish(event).unwrap();
        while capture.completed.load(Acquire) != n {
            service.host.tick();
        }
        let awakened = capture.count.load(Acquire) - before;
        let end = capture.ready_at.load(Relaxed);
        let queued = capture.queued.load(Acquire);
        publication.push(queued.checked_sub(start).expect("queue stamp"));
        admission.push(end.checked_sub(queued).expect("admission stamp"));
        cross_cpu += usize::from(publisher != capture.cpu.load(Relaxed));
        samples.push_on(
            capture.cpu.load(Relaxed),
            [
                end.checked_sub(start).expect("missing Ready timestamp"),
                awakened,
            ],
        );
    }
    activities.set_ready_observer(None);
    bus.observe_wake_deliveries(None);
    for (phase, mut values) in [
        ("publish_to_queue", publication),
        ("queue_to_ready", admission),
    ] {
        values.sort_unstable();
        let n = values.len();
        let quantile = |q: usize| values[(n * q).div_ceil(100) - 1];
        r.require::<Arc<dyn iface_serial::SerialDevice>>()
            .write(
                alloc::format!(
                    "m8-wake-part {phase} {n} {} {} cross_cpu={cross_cpu}\n",
                    quantile(50),
                    quantile(99)
                )
                .as_bytes(),
            )
            .unwrap();
    }
    samples.finish("m8-event-wake");
}
