use super::*;

type LastCalls = Arc<ThreadLock<BTreeMap<ObjectId, (u64, bool)>>>;

#[derive(Clone, Default)]
pub(in crate) struct Sampling {
    endings: bool,
    last_calls: Option<LastCalls>,
}
impl Sampling {
    pub(in crate) fn completions() -> Self { Self { endings: true, last_calls: None } }
    pub(super) fn with_futexes(enabled: bool) -> Self {
        Self { endings: false, last_calls: enabled.then(|| Arc::new(ThreadLock::new(BTreeMap::new()))) }
    }

    pub(super) fn parked(&self, s: &Scene<'_>, root: &ObjectId) -> Option<Vec<ObjectId>> {
        let observed = self.last_calls.as_ref()?.with(|seen| {
            seen.iter().filter(|(_, (_, futex))| *futex).map(|(id, _)| id.clone()).collect::<Vec<_>>()
        });
        let tids: Vec<_> = observed.into_iter().filter(|id| {
            s.svc.activities.get_shared(id).is_ok_and(|task| {
                task.start.agent == s.context.agent && task.start.environment == s.environment
                    && matches!(task.state, State::Waiting(_))
            })
        }).collect();
        (tids.len() == 4 && tids.contains(root)).then_some(tids)
    }
}

#[derive(Default)]
pub(in crate) struct Counts {
    pub(in crate) calls: BTreeMap<String, u64>,
    pub(in crate) enosys: BTreeMap<String, u64>,
    pub(super) errors: BTreeMap<String, u64>,
    pub(in crate) dropped: u64,
    pub(super) rx_pages: Option<u64>,
    pub(in crate) endings: BTreeMap<ObjectId, (u64, u32)>,
}
impl Counts {
    pub(in crate) fn drain(&mut self, svc: &Services, sample: &Sampling, root: &ObjectId, cpus: u32) {
        if !svc.measure.enabled() { return; }
        let _span = profile::clock(svc).span("linux.profile.phase.measure.drain");
        for cpu in 0..cpus {
            loop {
                let batch = svc.measure.drain(cpu, 256);
                self.dropped += batch.lost;
                let len = batch.records.len();
                for row in batch.records {
                    if sample.endings && row.kind == "activity.state.completed"
                        && let Some(id) = &row.activity {
                        self.endings.insert(id.clone(), (row.time_ns, row.cpu));
                    }
                    if row.kind == "linux.private_rx_pages" && row.activity.as_ref() == Some(root) {
                        self.rx_pages = Some(row.value);
                    }
                    if row.kind.starts_with("linux.mmap_flags.") {
                        self.errors.insert(row.kind.into(), row.value);
                    }
                    for (prefix, table) in [("linux.syscall.", &mut self.calls), ("linux.enosys.", &mut self.enosys), ("linux.errno.", &mut self.errors)] {
                        if let Some(name) = row.kind.strip_prefix(prefix).and_then(|s| s.strip_suffix(".count")) {
                            *table.entry(name.into()).or_default() += row.value;
                            if prefix == "linux.syscall." && let (Some(last), Some(id)) = (&sample.last_calls, &row.activity) {
                                last.with(|m| {
                                    let value = m.entry(id.clone()).or_default();
                                    if row.time_ns >= value.0 { *value = (row.time_ns, name == "futex"); }
                                });
                            }
                        }
                    }
                }
                if len < 256 { break; }
            }
        }
    }

    fn merge(&mut self, other: Self) {
        for (table, deltas) in [(&mut self.calls, other.calls), (&mut self.enosys, other.enosys), (&mut self.errors, other.errors)] {
            for (name, value) in deltas {
                if name.starts_with("linux.mmap_flags.") { table.insert(name, value); }
                else { *table.entry(name).or_default() += value; }
            }
        }
        self.dropped += other.dropped;
        self.rx_pages = self.rx_pages.max(other.rx_pages);
        self.endings.extend(other.endings);
    }
}

pub(in crate) struct Workers {
    stop: Arc<AtomicBool>,
    active: Arc<AtomicU32>,
    results: Arc<ThreadLock<Vec<Counts>>>,
}
impl Workers {
    pub(in crate) fn start(carriers: &dyn Carriers, svc: &Services, root: &ObjectId, cpus: u32, sample: &Sampling) -> Self {
        let workers = Self {
            stop: Arc::new(AtomicBool::new(false)),
            active: Arc::new(AtomicU32::new(cpus.saturating_sub(1))),
            results: Arc::new(ThreadLock::new(Vec::new())),
        };
        for cpu in 1..cpus {
            let stop = workers.stop.clone();
            let active = workers.active.clone();
            let results = workers.results.clone();
            let (svc, root, sample) = (svc.clone(), root.clone(), sample.clone());
            carriers.dispatch(cpu, Box::new(move || {
                let mut counts = Counts::default();
                while !stop.load(Ordering::Acquire) {
                    if let Some(task) = svc.activities.next(cpu) {
                        let _span = profile::clock(&svc).span("linux.profile.phase.carrier.dispatch");
                        svc.activities.execute(&task).unwrap();
                    } else {
                        for _ in 0..128 { core::hint::spin_loop(); }
                    }
                    counts.drain(&svc, &sample, &root, cpus);
                }
                counts.drain(&svc, &sample, &root, cpus);
                results.with(|out| out.push(counts));
                active.fetch_sub(1, Ordering::Release);
            })).expect("dispatch Linux carrier");
        }
        workers
    }
    pub(in crate) fn join(self, counts: &mut Counts) {
        self.stop.store(true, Ordering::Release);
        while self.active.load(Ordering::Acquire) != 0 { core::hint::spin_loop(); }
        for other in self.results.with(core::mem::take) { counts.merge(other); }
    }
}
