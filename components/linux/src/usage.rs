//! Linux x86-64 resource accounting across thread, image and child lifetimes.
use super::*;
use iface_domain::ExecutionFaultCounters;

pub(super) struct ThreadUsage {
    // Linux-resolved faults in this image plus the thread's total before exec.
    resident_and_prior: AtomicU64,
    pub(super) execution: Arc<ExecutionFaultCounters>,
}

impl ThreadUsage {
    pub(super) fn new(execution: Arc<ExecutionFaultCounters>, prior: u64) -> Arc<Self> {
        Arc::new(Self {
            resident_and_prior: AtomicU64::new(prior),
            execution,
        })
    }

    pub(super) fn resident_fault(&self) {
        self.resident_and_prior.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn minor_faults(&self) -> u64 {
        self.resident_and_prior
            .load(Ordering::Relaxed)
            .saturating_add(self.execution.repaired_user_faults())
    }
}

#[derive(Default)]
pub(super) struct GroupUsage {
    retired_faults: AtomicU64,
    pub(super) reaped_faults: AtomicU64,
}

impl GroupUsage {
    // The caller holds the task registry lock while enumerating live threads
    // and while transferring an exiting thread's counter into retired_faults.
    pub(super) fn minor_faults<'a>(&self, live: impl Iterator<Item = &'a ThreadUsage>) -> u64 {
        live.fold(self.retired_faults.load(Ordering::Relaxed), |sum, count| {
            sum.saturating_add(count.minor_faults())
        })
    }

    pub(super) fn retire(&self, faults: &ThreadUsage) {
        self.retired_faults
            .fetch_add(faults.minor_faults(), Ordering::Relaxed);
    }
}

pub(super) fn rusage(minor_faults: u64) -> [u8; 144] {
    // Two 16-byte timevals and four longs precede ru_minflt. The other
    // fields have no accounting source in the compatibility layer yet.
    let mut bytes = [0; 144];
    bytes[64..72].copy_from_slice(&minor_faults.min(i64::MAX as u64).to_le_bytes());
    bytes
}

impl Process {
    #[cfg(all(feature = "observations", target_os = "none"))]
    pub(super) fn observe_execution(&self, svc: &Linux, id: &ObjectId, boundary: iface_measure::linux::ExecutionBoundary) {
        if let Some(observer) = svc.execution_observer && (observer.subscribed)(id) {
            let totals = &self.usage.execution;
            (observer.record)(id, boundary, iface_measure::linux::ExecutionCounts {
                repaired_user_faults: totals.repaired_user_faults(),
                local_cow_flushes: totals.cow_local_pcid_flushes(),
            });
        }
    }

    pub(super) fn getrusage(&self, svc: &Linux, _id: &ObjectId, who: i32, address: u64) -> Sys<i64> {
        let faults = match who {
            0 => svc
                .tasks
                .with(|tasks| tasks.minor_faults(self.threads.id, &self.threads.usage)),
            1 => self.usage.minor_faults(),
            -1 => self.threads.usage.reaped_faults.load(Ordering::Relaxed),
            _ => return Err(22),
        };
        self.store(address, &rusage(faults))?;
        #[cfg(all(feature = "observations", target_os = "none"))]
        if who == 0 {
            self.observe_execution(svc, _id, iface_measure::linux::ExecutionBoundary::SelfUsage);
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_and_retired_counts_remain_separate_from_waited_children() {
        let group = GroupUsage::default();
        let leader = ThreadUsage::new(Arc::default(), 0);
        let execution = Arc::new(ExecutionFaultCounters::default());
        let worker = ThreadUsage::new(execution.clone(), 0);
        leader.resident_fault();
        worker.resident_fault();
        execution.record_repair(1);
        execution.record_repair(0);
        assert_eq!(worker.minor_faults(), 3);
        assert_eq!(leader.minor_faults(), 1);
        assert_eq!(group.minor_faults([&*leader, &*worker].into_iter()), 4);
        group.retire(&worker);
        assert_eq!(group.minor_faults([&*leader].into_iter()), 4);
        let child = GroupUsage::default();
        assert_eq!(child.minor_faults(core::iter::empty()), 0);
        group.reaped_faults.store(27, Ordering::Relaxed);
        assert_eq!(group.minor_faults([&*leader].into_iter()), 4);
    }

    #[test]
    fn replacement_image_keeps_prior_repairs_and_reads_its_own_execution() {
        let old = ThreadUsage::new(Arc::default(), 0);
        old.resident_fault();
        old.execution.record_repair(1);
        let next = ThreadUsage::new(Arc::default(), old.minor_faults());
        assert_eq!(next.minor_faults(), 2);
        next.execution.record_repair(0);
        next.resident_fault();
        assert_eq!(next.minor_faults(), 4);
        assert_eq!(old.minor_faults(), 2);
    }

    #[test]
    fn x86_64_rusage_layout() {
        let wire = rusage(0x1234);
        assert_eq!(wire.len(), 144);
        assert_eq!(&wire[64..72], &0x1234_i64.to_le_bytes());
        assert!(wire[..64].iter().chain(&wire[72..]).all(|&b| b == 0));
        assert_eq!(&rusage(u64::MAX)[64..72], &i64::MAX.to_le_bytes());
    }
}
