#![forbid(unsafe_code)]

//! cargo bench --manifest-path tests/guest-probes/Cargo.toml -p runtime-scenarios --bench subscriptions
#[path = "../../../../components/event/test_support/mod.rs"]
mod support;

use agent_os_event::{EventBus, EventState};
use iface_event::{Attribute, Delivery, Events, ObjectScope};
use iface_kernel::Value;
use std::{hint::black_box, time::Instant};
use support::*;

fn main() {
    const PROBES: usize = 20_000;
    for size in [1_000, 10_000, 50_000] {
        // Bucket by type, source and attribute so each event matches one subscription.
        for by_attribute in [false, true] {
            let bus = bus(8);
            let owner = id("agent", 1);
            let mut probes = Vec::with_capacity(size);
            for n in 0..size {
                let src = id("object", if by_attribute { 0 } else { n as u128 });
                let mut s = sub(n as u128, &owner, Delivery::Wake);
                s.filter.scope = ObjectScope::Source(src.clone());
                let mut e = event(n as u128, "change", &src);
                if by_attribute {
                    let attr = Attribute {
                        name: "id".into(),
                        value: Value::U64(n as u64),
                    };
                    s.filter.attributes.push(attr.clone());
                    e.attributes.push(attr);
                }
                probes.push((e, s.id.clone()));
                bus.subscribe(s).unwrap();
            }
            let start = Instant::now();
            for i in 0..PROBES {
                let (event, expected) = &probes[(i * 7919) % size];
                let matched = bus.matching(black_box(event));
                assert_eq!(black_box(&matched[..]), std::slice::from_ref(expected));
            }
            let ns = start.elapsed().as_nanos() / PROBES as u128;
            let key = if by_attribute { "attribute" } else { "source" };
            println!("indexed filters={size} key={key} probes={PROBES} hits/probe=1 ns/probe={ns}");
        }
    }
}
