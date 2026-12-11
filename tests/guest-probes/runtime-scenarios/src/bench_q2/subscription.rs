use super::*;
use iface_activity::{EndState, ResumeState};
use iface_platform::Carriers;

const OUTPUT: &str = "bench.q2.subscribed-output";

impl Work<'_> {
    pub(super) fn subscription_order(&mut self) -> u64 {
        let n = self.cfg.params["hub_subscribers"].as_u64().unwrap() as usize;
        let jobs = self.cfg.params["ready_activities"].as_u64().unwrap() as usize;
        let depth = self.cfg.params["chain_depth"].as_u64().unwrap() as usize;
        let iterations = self.cfg.params["work_iterations"].as_u64().unwrap();
        assert!(depth > 0 && n >= depth && n < self.members.len() && jobs <= self.members.len());
        let owner = |i: usize| ObjectId {
            kind: "agent".into(),
            random: self.members[i].0,
        };
        let hub = owner(0);
        let subscribers: BTreeSet<_> = (1..=n).map(owner).collect();
        let producers: Vec<_> = (n + 1..self.members.len())
            .chain(1..=n)
            .take(jobs - 1)
            .map(owner)
            .chain(core::iter::once(hub.clone()))
            .collect();
        let mut routes = Vec::new();
        let mut subscribe = |publisher: ObjectId, subscriber: ObjectId, wake: bool| {
            let id = random(self.r, "subscription");
            self.bus
                .subscribe(Subscription {
                    id: id.clone(),
                    owner: subscriber,
                    filter: Filter {
                        kind: Some(if wake { OUTPUT } else { "bench.q2.depth" }.into()),
                        scope: ObjectScope::Source(publisher),
                        attributes: vec![],
                        semantic: None,
                    },
                    delivery: if wake {
                        Delivery::Wake
                    } else {
                        Delivery::Inbox
                    },
                    coalesce: false,
                })
                .unwrap();
            routes.push(id);
        };
        for subscriber in &subscribers {
            subscribe(hub.clone(), subscriber.clone(), true);
        }
        for i in 1..depth {
            subscribe(owner(i), owner(i + 1), false);
        }

        let acts = self.r.require::<Arc<dyn Activities>>();
        let clock = self.r.require::<Arc<dyn Clock>>();
        let first = acts.subscription_reorders();
        let cpus = cpu_count();
        assert!(jobs > cpus as usize);
        for group in 0..self.cfg.groups {
            for (label, owners) in [
                ("idle", core::slice::from_ref(&hub)),
                ("crowded", producers.as_slice()),
            ] {
                let before = acts.subscription_reorders();
                let scans_before = acts.subscription_rank_scans();
                let mut hub_ready = 0;
                let mut hub_claim = None;
                let ready = {
                    let _stage = scenarios::ManualClaims::new(self.r);
                    for agent in owners {
                        if agent == &hub {
                            hub_ready = self.clock.now_ns();
                        }
                        acts.create(Start {
                            agent: agent.clone(),
                            program: self.program.clone(),
                            environment: self.home.clone(),
                            cause: None,
                            input: None,
                            parent: None,
                            resume: ResumeState::System {
                                step: 0,
                                saved: vec![],
                            },
                        })
                        .unwrap();
                    }
                    acts.ready_count()
                };
                assert_eq!(ready, owners.len());
                let started = self.clock.now_ns();
                let mut samples = None;
                let mut subscriber_interval = None;
                for (wave_index, chunk) in owners.chunks(cpus as usize).enumerate() {
                    // Claim on the physical CPUs. Publish after the chosen CPU wave,
                    // so the load generator cannot take a subscriber's automatic root.
                    let wave = Arc::new(ThreadLock::new(Vec::with_capacity(chunk.len())));
                    for cpu in 0..chunk.len() as u32 {
                        let wave = wave.clone();
                        let acts = acts.clone();
                        let clock = clock.clone();
                        self.r
                            .require::<Arc<dyn Carriers>>()
                            .dispatch(
                                cpu,
                                Box::new(move || {
                                    let task = acts.next(cpu).expect("runnable CPU job");
                                    let claimed = clock.now_ns();
                                    let mut value = task.id.random as u64;
                                    for i in 0..iterations {
                                        value = core::hint::black_box(
                                            value.wrapping_mul(3).wrapping_add(i),
                                        );
                                    }
                                    acts.finish(&task.id, EndState::Completed(None)).unwrap();
                                    wave.with(|v| {
                                        v.push((claimed, cpu, task.id, task.start.agent))
                                    });
                                }),
                            )
                            .unwrap();
                    }
                    (self.r.require::<agent_assembly::RunUntilIdle>().0)();
                    let mut completed = wave.with(core::mem::take);
                    completed.sort_unstable_by_key(|item| (item.0, item.1));
                    assert_eq!(completed.len(), chunk.len());
                    if let Some(rank) = completed.iter().position(|(_, _, _, agent)| agent == &hub)
                    {
                        let (claimed, _, activity, _) = &completed[rank];
                        hub_claim = Some((wave_index * cpus as usize + rank, claimed - hub_ready));
                        let event = random(self.r, "event");
                        let before_publish = acts.subscription_reorders();
                        let scans_at_publish = acts.subscription_rank_scans();
                        let published = self.clock.now_ns();
                        self.bus
                            .publish(Event {
                                id: event.clone(),
                                kind: OUTPUT.into(),
                                source: hub.clone(),
                                related: vec![],
                                time_ns: published,
                                cause: Some(iface_event::Cause::Activity(activity.clone())),
                                attributes: vec![],
                                content: Value::U64(group as u64),
                            })
                            .unwrap();
                        loop {
                            (self.r.require::<agent_assembly::RunUntilIdle>().0)();
                            if self.receiver.entries.with(|entries| entries.len()) >= n {
                                break;
                            }
                            #[cfg(target_os = "none")]
                            agent_base::carriers::yield_now();
                        }
                        let entries = self.receiver.entries.with(core::mem::take);
                        assert_eq!(entries.len(), n);
                        subscriber_interval = Some((before_publish, acts.subscription_reorders(),
                            scans_at_publish, acts.subscription_rank_scans()));
                        let mut seen = BTreeSet::new();
                        let mut wake = Vec::with_capacity(n);
                        let mut delivery = Vec::with_capacity(n);
                        for (input, at, _) in entries {
                            assert!(seen.insert(input.caller.agent));
                            assert_eq!(input.events.len(), 1);
                            assert_eq!(input.events[0].id, event);
                            wake.push(at - started);
                            delivery.push(at - published);
                        }
                        assert_eq!(seen, subscribers);
                        samples = Some((wake, delivery));
                    }
                    for (_, _, id, _) in completed {
                        // The runtime can reap a finished root before the wave joins.
                        match acts.release(&id, iface_activity::ReleaseWhen::Now) {
                            Ok(()) | Err(iface_activity::ActivityError::Unknown) => {}
                            Err(error) => panic!("release finished CPU job: {error:?}"),
                        }
                    }
                    self.dispatches += chunk.len();
                }
                let after = acts.subscription_reorders();
                let scans_after = acts.subscription_rank_scans();
                let (published, drained, scans_at_publish, scans_at_drain) =
                    subscriber_interval.expect("subscriber dispatch interval");
                // The hub may run before the last producer chunk. Both manual
                // claim intervals belong to the producer, including that tail.
                let producer_changes = (published - before) + (after - drained);
                let subscriber_changes = drained - published;
                let producer_scans = (scans_at_publish - scans_before) + (scans_after - scans_at_drain);
                let subscriber_scans = scans_at_drain - scans_at_publish;
                let changed = after - before;
                assert_eq!(producer_changes + subscriber_changes, changed);
                if label == "idle" {
                    assert_eq!(producer_changes, 0);
                }
                let (wake, delivery) = samples.expect("hub published to every subscriber");
                let (ordinal, latency) = hub_claim.expect("hub claimed in this wave");
                self.record(json!({"kind":"subscription-order-wave", "group":group, "load":label,
                    "ready":ready, "hub_dispatch_ordinal":ordinal, "hub_ready_to_claim_ns":latency,
                    "producer_rank_scans":producer_scans, "subscriber_rank_scans":subscriber_scans,
                    "subscription_rank_changes":changed, "producer_rank_changes":producer_changes,
                    "subscriber_rank_changes":subscriber_changes, "subscriber_wake_ns":wake, "publish_to_entry_ns":delivery}));
                if group == 0 && label == "crowded" {
                    self.record(json!({"kind":"subscription-order", "ready":ready, "carriers":cpus,
                        "hub_subscribers":subscribers.len(), "work_iterations":iterations, "chain_depth":depth,
                        "hub_dispatch_ordinal":ordinal, "hub_ready_to_claim_ns":latency}));
                }
            }
        }
        for id in routes {
            self.bus.unsubscribe(&id).unwrap();
        }
        acts.subscription_reorders() - first
    }
}
