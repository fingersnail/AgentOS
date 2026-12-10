//! Read-only observations of the Linux ABI service.
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_object::ObjectId;

#[derive(Clone, Copy, Debug, Default)]
pub struct DurationCount {
    pub count: u64,
    pub total_ns: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VmCounts {
    pub mmap: DurationCount,
    pub mprotect: DurationCount,
    pub munmap: DurationCount,
    pub gate_wait: DurationCount,
    pub ordinary_faults: u64,
    pub first_write_faults: u64,
    pub fault_group_pauses: u64,
}

/// Whole-service totals accumulated across CPUs while at least one subscriber
/// is present. Counts are cumulative for this boot, including across windows.
/// Take both snapshots at workload synchronization points for an exact delta.
pub struct VmMeter {
    subscribers: &'static AtomicUsize,
    read: fn() -> VmCounts,
}
impl VmMeter {
    pub const fn new(subscribers: &'static AtomicUsize, read: fn() -> VmCounts) -> Self {
        Self { subscribers, read }
    }
    pub fn subscribe(&self) -> VmSubscription<'_> {
        self.subscribers.fetch_add(1, Ordering::AcqRel);
        VmSubscription(self)
    }
}
pub struct VmSubscription<'a>(&'a VmMeter);
impl VmSubscription<'_> {
    pub fn snapshot(&self) -> VmCounts { (self.0.read)() }
}
impl Drop for VmSubscription<'_> {
    fn drop(&mut self) { self.0.subscribers.fetch_sub(1, Ordering::Release); }
}

#[derive(Clone, Copy, Debug)]
pub enum ExecutionBoundary { Fork, SelfUsage }
#[derive(Clone, Copy, Debug)]
pub struct ExecutionCounts {
    pub repaired_user_faults: u64,
    pub local_cow_flushes: u64,
}
/// The activity is the execution stopped inside this syscall. Both counts
/// belong to that execution and are sampled before it returns to userspace.
/// Callbacks must neither block nor re-enter the Linux service.
#[derive(Clone, Copy)]
pub struct ExecutionObserver {
    pub subscribed: fn(&ObjectId) -> bool,
    pub record: fn(&ObjectId, ExecutionBoundary, ExecutionCounts),
}

static DETAIL: AtomicUsize = AtomicUsize::new(0);

/// Opt in to named service intervals in a timing capture. The outer scope
/// includes observation overhead, and the inner interval measures service work.
pub struct ServiceIntervals(());
impl ServiceIntervals {
    pub fn subscribe() -> Self {
        DETAIL.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
    #[inline]
    pub fn enabled() -> bool { DETAIL.load(Ordering::Relaxed) != 0 }
}
impl Drop for ServiceIntervals {
    fn drop(&mut self) { DETAIL.fetch_sub(1, Ordering::Release); }
}

pub const OUTER_SCOPE: &str = "linux.profile.scope";
pub const DISPATCH: &str = "linux.profile.dispatch";
pub const PIPE_WAIT: &str = "linux.profile.pipe_wait";

#[derive(Clone, Copy)]
pub struct ServiceClock {
    pub now: fn() -> u64,
    pub cpu: fn() -> u32,
    pub emit: fn(u64, &'static str, u64, u64),
}
impl ServiceClock {
    #[inline]
    pub fn span(self, name: &'static str) -> Option<ServiceSpan> {
        if !ServiceIntervals::enabled() { return None; }
        let enter = (self.now)();
        let cpu = u64::from((self.cpu)());
        Some(ServiceSpan { clock: self, name, cpu, enter, begin: (self.now)() })
    }
}

pub struct ServiceSpan {
    clock: ServiceClock,
    name: &'static str,
    cpu: u64,
    enter: u64,
    begin: u64,
}
impl Drop for ServiceSpan {
    fn drop(&mut self) {
        let clock = self.clock;
        (clock.emit)((clock.now)(), self.name, self.begin, self.cpu);
        (clock.emit)((clock.now)(), OUTER_SCOPE, self.enter, self.cpu);
    }
}
