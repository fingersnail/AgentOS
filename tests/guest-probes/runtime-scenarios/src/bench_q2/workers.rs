//! Observe the runtime's event-driven admission workers during the capacity window.
use super::*;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[repr(align(64))]
struct Lane {
    launches: AtomicUsize,
    longest_ns: AtomicU64,
    claims: ThreadLock<Vec<(u128, window::Claim)>>,
}

pub(super) struct Workers {
    lanes: Vec<Lane>,
    clock: Option<Arc<dyn Clock>>,
}

impl Workers {
    pub(super) fn new(r: &Registry, cpus: u32, profile: bool) -> Arc<Self> {
        Arc::new(Self {
            lanes: (0..cpus)
                .map(|_| Lane {
                    launches: AtomicUsize::new(0),
                    longest_ns: AtomicU64::new(0),
                    claims: ThreadLock::new(Vec::new()),
                })
                .collect(),
            clock: profile.then(|| r.require::<Arc<dyn Clock>>().clone()),
        })
    }

    pub(super) fn launches(&self, cpu: usize) -> usize {
        self.lanes[cpu].launches.load(Ordering::Relaxed)
    }

    pub(super) fn collect_claims(&self, claims: &mut BTreeMap<u128, window::Claim>) {
        for lane in &self.lanes {
            claims.extend(lane.claims.with(core::mem::take));
        }
    }

    pub(super) fn longest_carrier_ns(&self, cpu: usize) -> Option<u64> {
        self.clock.as_ref()?;
        (cpu != 0).then(|| self.lanes[cpu].longest_ns.load(Ordering::Relaxed))
    }
}

impl iface_event::WakeObserver for Workers {
    fn started(&self, cpu: CpuId) -> Option<u64> {
        self.lanes[cpu as usize]
            .launches
            .fetch_add(1, Ordering::Relaxed);
        self.clock.as_ref().map(|clock| clock.now_ns())
    }

    fn admitted(&self, cpu: CpuId, id: &ObjectId, requested: u64, locked: u64) {
        self.lanes[cpu as usize].claims.with(|claims| {
            claims.push((
                id.random,
                window::Claim {
                    cpu,
                    requested,
                    locked,
                },
            ));
        });
    }

    fn finished(&self, cpu: CpuId, start: u64) {
        if let Some(clock) = &self.clock {
            self.lanes[cpu as usize]
                .longest_ns
                .fetch_max(clock.now_ns() - start, Ordering::Relaxed);
        }
    }
}
