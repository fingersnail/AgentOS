//! Each run uses the installed inbox receiver for each publication group. Only the
//! submission of its admission step changes. Activity claiming, activation,
//! terminal callbacks and retirement use the ordinary runtime.
use super::*;
use agent_base::carriers::Event as Bell;
use iface_event::WakeSubmission;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use iface_platform::Carriers;

type Job = Box<dyn FnOnce() -> usize + Send>;

struct Lane {
    bell: Bell,
    next: ThreadLock<Option<Job>>,
    cpu: AtomicU32,
    runs: AtomicUsize,
}

pub(crate) struct GroupCarriers {
    lanes: Vec<Arc<Lane>>,
    progress: Option<Bell>,
    submitted: AtomicUsize,
    completed: AtomicUsize,
    receipts: AtomicUsize,
}

pub(crate) fn install(r: &mut Registry, carriers: &Arc<dyn Carriers>) -> Option<WakeSubmission> {
    let boot = r.require::<Arc<dyn BootConfig>>();
    if boot.get("BENCH_CASE") != Some("q2-cpus") || !Config::read(boot.as_ref()).parked_groups() {
        return None;
    }
    let n = (cpu_count() as usize).min(iface_event::WAKE_PARTITIONS);
    let pool = Arc::new(GroupCarriers {
        lanes: (0..n)
            .map(|_| {
                Arc::new(Lane {
                    bell: Bell::new(),
                    next: ThreadLock::new(None),
                    cpu: AtomicU32::new(CpuId::MAX),
                    runs: AtomicUsize::new(0),
                })
            })
            .collect(),
        progress: (n > 1).then(Bell::new),
        submitted: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        receipts: AtomicUsize::new(0),
    });
    for (cpu, lane) in pool.lanes.iter().enumerate() {
        let owner = Arc::downgrade(&pool);
        let lane = lane.clone();
        // An idle AP can still be halted during installation. Start its
        // service from that CPU so device-service placement sees it awake.
        // This bootstrap finishes before the first measured publication.
        let platform = carriers.clone();
        let cpu = cpu as CpuId;
        let service = Box::new(move || {
            lane.cpu
                .store(agent_base::smp::current(), Ordering::Relaxed);
            loop {
                let observed = lane.bell.generation();
                let Some(pool) = owner.upgrade() else { return };
                if let Some(step) = lane.next.with(Option::take) {
                    let n = step();
                    lane.runs.fetch_add(1, Ordering::Relaxed);
                    pool.receipts.fetch_add(n, Ordering::Release);
                    let completed = pool.completed.fetch_add(1, Ordering::AcqRel) + 1;
                    if let Some(progress) = &pool.progress
                        && completed == pool.submitted.load(Ordering::Acquire)
                    {
                        progress.signal();
                    }
                } else {
                    drop(pool);
                    lane.bell.wait(observed);
                }
            }
        });
        carriers
            .dispatch(
                cpu,
                Box::new(move || {
                    platform
                        .dispatch_service(cpu, service)
                        .expect("parked inbox carrier");
                }),
            )
            .expect("start inbox service on its requested CPU");
    }
    r.provide(pool.clone());
    Some(Arc::new(move |i, step| {
        let lane = &pool.lanes[i];
        pool.submitted.fetch_add(1, Ordering::AcqRel);
        // Admission submits once per PENDING -> ACTIVE transition. Its
        // active job has already left this slot before it can disarm the lane.
        lane.next.with(|next| assert!(next.replace(step).is_none()));
        lane.bell.signal();
    }))
}

impl GroupCarriers {
    pub(super) fn admissions(&self) -> usize {
        self.receipts.load(Ordering::Acquire)
    }

    pub(super) fn record(&self, work: &Work) {
        let carriers: Vec<_> = self
            .lanes
            .iter()
            .enumerate()
            .map(|(lane, worker)| {
                let cpu = worker.cpu.load(Ordering::Relaxed);
                json!({"lane": lane, "cpu": (cpu != CpuId::MAX).then_some(cpu),
                   "jobs": worker.runs.load(Ordering::Relaxed)})
            })
            .collect();
        work.record(
            json!({"kind":"receiver-dispatch", "entry":"parked", "carriers":carriers,
            "submitted":self.submitted.load(Ordering::Acquire),
            "completed":self.completed.load(Ordering::Acquire)}),
        );
    }

    pub(super) fn drain(&self, target: usize, idle: fn()) -> usize {
        loop {
            let wait = self.progress.as_ref().map(|event| (event, event.generation()));
            let before = self.submitted.load(Ordering::Acquire);
            if self.completed.load(Ordering::Acquire) == before && self.admissions() >= target {
                // Parked services are excluded from the platform's idle count.
                // Ordinary activation jobs may themselves submit another receipt.
                idle();
                if self.submitted.load(Ordering::Acquire) == before {
                    return self.admissions();
                }
            }
            if let Some((event, observed)) = wait {
                // Drain ready work here first. The last remote completion wakes
                // this publisher, including when it races the counter checks.
                if !agent_base::carriers::yield_to_ready() {
                    event.wait(observed);
                }
            } else {
                // Every receiver shares the publisher's CPU.
                agent_base::carriers::yield_now();
            }
        }
    }
}

impl Drop for GroupCarriers {
    fn drop(&mut self) {
        for lane in &self.lanes {
            lane.bell.signal();
        }
    }
}
