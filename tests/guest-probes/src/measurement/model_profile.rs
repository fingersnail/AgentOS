//! Observe the model scheduler's own progress events while the Q3 program runs.
use agent_assembly::Registry;
use agent_base::machine;
use alloc::{sync::Arc, vec::Vec};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::{Clock, Entropy};
use iface_serial::SerialDevice;

fn sync(clock: &dyn Clock, serial: &dyn SerialDevice) {
    for _ in 0..12 {
        let before = clock.now_ns();
        serial.write(b"base-sync\n").unwrap();
        loop {
            if serial.try_read().unwrap() == Some(b'!') {
                break;
            }
            assert!(
                clock.now_ns() - before < 5_000_000_000,
                "clock sync timeout"
            );
            core::hint::spin_loop();
        }
        let after = clock.now_ns();
        machine::print(format_args!("base-sync-times {before} {after}\n"));
    }
}
pub(super) fn run(r: &Registry) {
    let events = r.require::<Arc<dyn Events>>();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let serial = r.require::<Arc<dyn SerialDevice>>().as_ref();
    let entropy = r.require::<Arc<dyn Entropy>>().as_ref();
    let id = |kind| ObjectId::generate(kind, entropy).unwrap();
    let owner = id("observer");
    let subscription = id("subscription");
    events
        .subscribe(Subscription {
            id: subscription.clone(),
            owner: owner.clone(),
            delivery: Delivery::Inbox,
            coalesce: false,
            filter: Filter {
                kind: Some(iface_model::MODEL_PROGRESS.into()),
                scope: ObjectScope::Any,
                attributes: Vec::new(),
                semantic: None,
            },
        })
        .unwrap();
    sync(clock, serial);
    agent_base::timing::start(16384);
    let (tsc_hz, apic_hz) = agent_base::apic::timer_rates_hz();
    agent_base::timing::mark("clock.hz", tsc_hz, apic_hz);
    r.run("bench-q3");
    let (samples, lost) = agent_base::timing::finish();
    sync(clock, serial);
    assert_eq!(lost, 0, "timing capture overflow");
    for s in samples {
        machine::print(format_args!(
            "base-time {} {} {} {}\n",
            s.name, s.ns, s.a, s.b
        ));
    }
    for event in events.drain(&owner, Delivery::Inbox, 512) {
        if let Value::Text(token) = event.content
            && !token.is_empty()
        {
            let Some(Value::U64(chunk)) = event
                .attributes
                .iter()
                .find(|attr| attr.name == "chunk")
                .map(|attr| &attr.value)
            else {
                panic!("progress event missing chunk ordinal");
            };
            machine::print(format_args!(
                "base-token {:032x} {} {} {}\n",
                event.source.random,
                event.time_ns,
                token.len(),
                chunk
            ));
        }
    }
    events.unsubscribe(&subscription).unwrap();
    machine::print(format_args!("bench-stream-latency: ok\n"));
}
