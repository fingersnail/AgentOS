use super::{Registry, Samples, object, steps::Action};
use alloc::{format, sync::Arc, vec::Vec};
use iface_activity::{Activities, ResumeState, Start};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_platform::{BootConfig, Clock};
use iface_system_agent::SystemServices;

pub(super) fn run(r: &Registry) {
    assert_eq!(
        r.require::<Arc<dyn BootConfig>>().get("SCHEDULER_POLICY"),
        Some("dependency")
    );
    let mut samples = Samples::new(r);
    let clock = r.require::<Arc<dyn Clock>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let events = r.require::<Arc<dyn Events>>();
    let services = r.require::<SystemServices>();
    let cpu = (samples.cpu)();
    let previous = activities.set_manual_claims(true);
    let mut owners = Vec::new();
    for i in 0..=services.cpus {
        let agent = services
            .host
            .mount(&format!("m8-claim-{i}"), Arc::new(Action(|_| {})))
            .unwrap();
        let (program, environment) = services.host.describe(&agent).unwrap();
        owners.push(Start {
            agent,
            program,
            environment,
            input: None,
            parent: None,
            cause: None,
            resume: ResumeState::System {
                step: 0,
                saved: Vec::new(),
            },
        });
    }
    let publisher = owners.pop().expect("publisher");
    for (index, subscriber) in owners.iter().enumerate() {
        events
            .subscribe(Subscription {
                id: object("subscription", 0x82520000 + index as u128),
                owner: subscriber.agent.clone(),
                filter: Filter {
                    kind: Some("m8.claim".into()),
                    scope: ObjectScope::Source(publisher.agent.clone()),
                    attributes: Vec::new(),
                    semantic: None,
                },
                delivery: Delivery::Inbox,
                coalesce: false,
            })
            .unwrap();
    }
    for n in 0..99 {
        activities.create(owners[n % owners.len()].clone()).unwrap();
    }
    let hub = activities.create(publisher).unwrap();
    let mut small = Vec::with_capacity(samples.count);
    for population in [100, 10_000] {
        for n in activities.ready_count()..population {
            activities.create(owners[n % owners.len()].clone()).unwrap();
        }
        let before = activities.subscription_reorders();
        for n in 0..samples.count {
            assert_eq!(activities.ready_count(), population);
            let begin = clock.now_ns();
            let job = activities.next_shared(cpu).expect("worker ready");
            let duration = clock.now_ns() - begin;
            assert_eq!(job.id, hub, "dispatch the publisher with subscribers");
            activities.yield_ready(&job.id, job.resume.clone()).unwrap();
            if population == 100 {
                small.push(duration);
            } else {
                samples.push_on(cpu, [small[n], duration]);
            }
        }
        assert!(activities.subscription_reorders() > before);
    }
    activities.set_manual_claims(previous);
    samples.finish("m8-claim");
}
