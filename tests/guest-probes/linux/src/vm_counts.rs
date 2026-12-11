//! Compare synchronized subsystem snapshots. The parent COW window is keyed
//! by the full public activity ID and retains at most two observed boundaries.
use super::*;
use agent_base::sync::ThreadLock;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_measure::linux::{ExecutionBoundary, ExecutionCounts, ExecutionObserver, VmCounts, VmMeter, VmSubscription};
use iface_platform::Locked;

struct Parent {
    id: ObjectId,
    fork: Option<ExecutionCounts>,
    usage: Option<ExecutionCounts>,
}
static PARENT: ThreadLock<Option<Parent>> = ThreadLock::new(None);
static WATCHING: AtomicBool = AtomicBool::new(false);

pub(super) fn watch(id: &ObjectId) {
    PARENT.with(|p| *p = Some(Parent { id: id.clone(), fork: None, usage: None }));
    WATCHING.store(true, Ordering::Release);
}
pub(super) fn execution_observer() -> ExecutionObserver {
    ExecutionObserver {
        subscribed: |id| WATCHING.load(Ordering::Acquire) && PARENT.with(|p| p.as_ref().is_some_and(|p| p.id == *id)),
        record: |id, boundary, counts| PARENT.with(|p| {
            if let Some(p) = p.as_mut().filter(|p| p.id == *id) {
                match boundary {
                    ExecutionBoundary::Fork if p.fork.is_none() => p.fork = Some(counts),
                    ExecutionBoundary::SelfUsage if p.fork.is_some() && p.usage.is_none() => p.usage = Some(counts),
                    _ => (),
                }
            }
        }),
    }
}

pub(super) struct Window<'a> {
    subscription: VmSubscription<'a>,
    before: VmCounts,
}
impl<'a> Window<'a> {
    pub(super) fn start(r: &'a Registry) -> Self {
        let subscription = r.require::<VmMeter>().subscribe();
        let before = subscription.snapshot();
        #[cfg(target_os = "none")]
        agent_base::domain::start_tlb_window();
        Self { subscription, before }
    }
    pub(super) fn finish(self, cow: bool) -> (Json, Option<&'static str>) {
        let a = self.before;
        let b = self.subscription.snapshot();
        let mut result = json!({
            "mmap_stops": b.mmap.count-a.mmap.count, "mmap_stop_ns": b.mmap.total_ns-a.mmap.total_ns,
            "mprotect_stops": b.mprotect.count-a.mprotect.count, "mprotect_stop_ns": b.mprotect.total_ns-a.mprotect.total_ns,
            "munmap_stops": b.munmap.count-a.munmap.count, "munmap_stop_ns": b.munmap.total_ns-a.munmap.total_ns,
            "gate_waits": b.gate_wait.count-a.gate_wait.count, "gate_wait_ns": b.gate_wait.total_ns-a.gate_wait.total_ns,
            "ordinary_faults": b.ordinary_faults-a.ordinary_faults, "first_write_faults": b.first_write_faults-a.first_write_faults,
            "fault_group_pauses": b.fault_group_pauses-a.fault_group_pauses,
        });
        #[cfg(target_os = "none")]
        if let Some((instructions, full)) = agent_base::domain::finish_tlb_window() {
            result["invpcid_instructions"] = instructions.into();
            result["full_invalidations"] = full.into();
        }
        if cow {
            WATCHING.store(false, Ordering::Release);
            let window = PARENT.with(Option::take).and_then(|p| p.fork.zip(p.usage));
            if let Some((from, to)) = window
                && to.repaired_user_faults > from.repaired_user_faults
                && let Some(flushes) = to.local_cow_flushes.checked_sub(from.local_cow_flushes) {
                result["cow_window_repaired_user_faults"] = (to.repaired_user_faults - from.repaired_user_faults).into();
                result["cow_local_pcid_flush"] = flushes.into();
            } else {
                result["cow_window_repaired_user_faults"] = Json::Null;
                result["cow_local_pcid_flush"] = Json::Null;
                return (result, Some("The same parent execution needs both fork and self-usage samples with a repaired user fault."));
            }
        }
        (result, None)
    }
}
