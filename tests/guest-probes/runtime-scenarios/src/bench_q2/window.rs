//! Keep the Q2 observer and result I/O outside the offered-load interval.
use super::*;
use core::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct Claim {
    pub cpu: CpuId,
    pub requested: u64,
    pub locked: u64,
}

pub(super) struct Wake {
    pub owner: u128,
    pub activity: u128,
    pub event: u128,
    pub entered: u64,
}

// The producer reads progress while each CPU appends evidence to its own lane.
#[repr(align(64))]
pub(super) struct Lane {
    samples: ThreadLock<Vec<Wake>>,
    completed: AtomicUsize,
}

impl Lane {
    pub(super) fn new() -> Self {
        Self {
            samples: ThreadLock::new(Vec::new()),
            completed: AtomicUsize::new(0),
        }
    }

    pub(super) fn record(&self, wake: Wake) {
        self.samples.with(|samples| {
            samples.push(wake);
            self.completed.store(samples.len(), Ordering::Relaxed);
        });
    }
}

fn boundary(serial: &dyn SerialDevice, label: &[u8], ack: u8) {
    serial.write(label).unwrap();
    while serial.try_read().unwrap() != Some(ack) {
        core::hint::spin_loop();
    }
}

impl Work<'_> {
    pub(super) fn reset_window(&self) {
        for lane in self.receiver.window.as_ref().expect("window receivers") {
            lane.completed.store(0, Ordering::Relaxed);
        }
    }
    pub(super) fn window(&mut self) -> BTreeSet<(usize, usize)> {
        assert_eq!(self.cfg.burst, 1);
        let profile = self.cfg.params["window_profile"] == 1;
        let metrics = self.r.get::<Arc<dyn ContentionMetrics>>();
        let lanes = cpu_count();
        let capacity = self.cfg.groups * self.cfg.fanout;
        let deliveries = Arc::new(ThreadLock::new(Vec::with_capacity(if profile {
            capacity
        } else {
            0
        })));
        if profile {
            let clock = self.r.require::<Arc<dyn Clock>>().clone();
            let deliveries = deliveries.clone();
            assert!(
                self.bus
                    .observe_wake_deliveries(Some(Arc::new(move |event, owner| {
                        let at = clock.now_ns();
                        deliveries.with(|v| v.push(((event.id.random, owner.random), at)));
                    })))
            );
        }
        self.members.sort_unstable();
        let inputs: Vec<_> = (0..self.cfg.groups)
            .map(|g| Event {
                id: random(self.r, "event"),
                source: random(self.r, "bench-publisher"),
                kind: "bench.q2".into(),
                related: vec![],
                cause: None,
                time_ns: 0,
                attributes: vec![Attribute {
                    name: "bucket".into(),
                    value: Value::U64(self.cfg.bucket(g)),
                }],
                content: Value::U64(g as u64),
            })
            .collect();
        let ids: BTreeMap<_, _> = inputs
            .iter()
            .enumerate()
            .map(|(g, e)| (e.id.random, g))
            .collect();
        let mut publications = Vec::with_capacity(inputs.len());
        let mut claims = BTreeMap::new();
        let workers = (self.cfg.params["pipeline"] == 1)
            .then(|| workers::Workers::new(self.r, lanes, profile));
        let observation = workers.as_ref().map(|pool| {
            self.r.require::<Arc<dyn iface_event::WakeMeasurements>>()
                .subscribe(pool.clone()).expect("wake measurements already in use")
        });
        let harness = self.receiver.clone();
        let completed = || {
            harness
                .window
                .as_ref()
                .unwrap()
                .iter()
                .map(|lane| lane.completed.load(Ordering::Relaxed))
                .sum::<usize>()
        };
        let serial = self.r.require::<Arc<dyn SerialDevice>>();
        boundary(serial.as_ref(), b"q2-window begin\n", b'B');
        if profile {
            metrics.expect("carrier contention measurements").select(Phase::Drain);
        }
        let start = self.clock.now_ns();
        let mut offered = 0;
        for (group, mut event) in inputs.into_iter().enumerate() {
            let due = start + group as u64 * 1_000_000_000 / self.cfg.rate;
            while self.clock.now_ns() < due {
                core::hint::spin_loop();
            }
            let sent = self.clock.now_ns();
            event.time_ns = sent;
            self.bus.publish(event).unwrap();
            let published = self.clock.now_ns();
            if workers.is_some() {
                let first = self.cfg.bucket(group) as usize * self.cfg.fanout;
                offered += self.cfg.fanout.min(self.cfg.agents - first);
                while offered.saturating_sub(completed()) > 4 * self.cfg.fanout {
                    #[cfg(target_os = "none")]
                    agent_base::carriers::yield_now();
                    #[cfg(not(target_os = "none"))]
                    core::hint::spin_loop();
                }
            } else {
                let (count, seen) = self.run_recipients(profile);
                self.dispatches += count;
                claims.extend(seen.into_iter().map(|(id, c)| (id.random, c)));
            }
            publications.push((due, sent, published));
        }
        let mut settle_ns = 0;
        let mut observe_ns = 0;
        if workers.is_some() {
            let settle_start = self.clock.now_ns();
            (self.r.require::<agent_assembly::RunUntilIdle>().0)();
            settle_ns = self.clock.now_ns().saturating_sub(settle_start);
            self.dispatches = completed();
            let observe_start = self.clock.now_ns();
            drop(observation);
            observe_ns = self.clock.now_ns().saturating_sub(observe_start);
        }
        let end = self.clock.now_ns();
        if profile {
            metrics.expect("carrier contention measurements").select(Phase::Off);
        }
        boundary(serial.as_ref(), b"q2-window end\n", b'E');
        if let Some(pool) = &workers {
            pool.collect_claims(&mut claims);
        }
        if profile {
            self.bus.observe_wake_deliveries(None);
        }
        let stamps: BTreeMap<_, _> = deliveries.with(core::mem::take).into_iter().collect();
        let mut processed = BTreeSet::new();
        let mut groups = vec![(0, 0); self.cfg.groups];
        let mut last_entry = start;
        let mut first_entry = end;
        for (cpu, lane) in self.receiver.window.as_ref().unwrap().iter().enumerate() {
            let wakes = lane.samples.with(core::mem::take);
            let times = metrics.map(|m| m.cpu_times(cpu));
            self.record(json!({"kind":"window-cpu","cpu":cpu,"wakes":wakes.len(),
                "profile":profile,"execute_ns":times.map(|t| t.0),"execute_wait_ns":times.map(|t| t.1),"lock_ns":times.map(|t| t.2),
                "carrier_launches":workers.as_ref().map(|pool| pool.launches(cpu)),
                "longest_carrier_ns":workers.as_ref().and_then(|pool| pool.longest_carrier_ns(cpu))}));
            for w in wakes {
                let g = ids[&w.event];
                let (_, agent) = self.members[self
                    .members
                    .binary_search_by_key(&w.owner, |m| m.0)
                    .unwrap()];
                processed.insert((g, agent));
                groups[g].0 += 1;
                groups[g].1 = groups[g].1.max(w.entered);
                last_entry = last_entry.max(w.entered);
                first_entry = first_entry.min(w.entered);
                let mut row =
                    json!({"kind":"wake","group":g,"agent":agent,"cpu":cpu,"time_ns":w.entered});
                if profile {
                    let c = &claims[&w.activity];
                    let delivered = stamps[&(w.event, w.owner)];
                    assert!(
                        publications[g].1 <= delivered
                            && delivered <= c.locked
                            && c.locked <= w.entered
                    );
                    row["delivered_ns"] = delivered.into();
                    row["request_ns"] = c.requested.into();
                    row["claim_ns"] = c.locked.into();
                    row["claim_cpu"] = c.cpu.into();
                }
                self.record(row);
            }
        }
        if profile {
            assert_eq!(stamps.len(), self.dispatches);
            assert_eq!(claims.len(), self.dispatches);
            let metrics = metrics.expect("carrier contention measurements");
            for (i, name) in metrics.layers().iter().enumerate() {
                let [calls, overlap, handoffs, wait, held] = metrics.totals(Phase::Drain, i);
                self.record(
                    json!({"kind":"lock-profile","phase":"drain","layer":name,"calls":calls,
                    "overlap":overlap,"handoffs":handoffs,"wait_ns":wait,"held_ns":held}),
                );
            }
        }
        for (g, (due, sent, published)) in publications.into_iter().enumerate() {
            let (n, last) = groups[g];
            self.record(
                json!({"kind":"published","group":g,"copies":1,"due_ns":due,"time_ns":sent}),
            );
            self.record(
                json!({"kind":"service-window","group":g,"published":1,"wakes":n,
                "publish_ns":published-sent,"service_ns":last.saturating_sub(sent)}),
            );
        }
        self.record(json!({"kind":"capacity-window","start_ns":start,"end_ns":end,"first_entry_ns":first_entry,
            "last_entry_ns":last_entry,"wakes":self.dispatches,"cpus":lanes,
            "run_until_idle_ns":settle_ns,"observe_end_ns":observe_ns}));
        processed
    }
}
