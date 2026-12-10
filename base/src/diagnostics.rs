//! Scoped diagnostic controls and fixed observations at platform boundaries.
pub use crate::kvm_wait::{enabled as pv_wait_enabled, yields as pv_yields};
use crate::smp;
pub use crate::sync::{adaptive::Adaptive, mcs::Mcs};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*},
};

pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let _guard = crate::sync::IrqGuard::new();
    f()
}

#[repr(align(64))]
struct Counts {
    locks: AtomicUsize,
    waits: AtomicUsize,
}
static COUNTS: [Counts; smp::MAX_CPUS] = [const {
    Counts {
        locks: AtomicUsize::new(0),
        waits: AtomicUsize::new(0),
    }
}; smp::MAX_CPUS];
static PROBE: AtomicBool = AtomicBool::new(false);

#[inline]
pub(crate) fn acquired_heap_depot(waited: bool) {
    if PROBE.load(Relaxed) {
        let row = &COUNTS[smp::current() as usize];
        row.locks.fetch_add(1, Relaxed);
        if waited {
            row.waits.fetch_add(1, Relaxed);
        }
    }
}

pub fn count_heap_locks(enabled: bool) {
    PROBE.store(enabled, Release);
}

pub fn heap_locks(cpu: usize) -> (usize, usize) {
    let counts = &COUNTS[cpu];
    (counts.locks.load(Relaxed), counts.waits.load(Relaxed))
}

// Only the requested CPU's next timer arrival may latch its halted state.
// A worker can read the snapshot after interrupts have been reenabled.
static TIMER_ARMED: [AtomicBool; smp::MAX_CPUS] = [const { AtomicBool::new(false) }; smp::MAX_CPUS];
static TIMER_PARKED: [AtomicBool; smp::MAX_CPUS] =
    [const { AtomicBool::new(false) }; smp::MAX_CPUS];
pub fn arm_timer_observation(cpu: u32) {
    TIMER_ARMED[cpu as usize].store(true, Release);
}
pub(crate) fn observe_local_timer(parked: bool) {
    let cpu = smp::current() as usize;
    if TIMER_ARMED[cpu].load(Relaxed) && TIMER_ARMED[cpu].swap(false, Acquire) {
        TIMER_PARKED[cpu].store(parked, Release);
    }
}
pub fn timer_arrived_halted(cpu: u32) -> bool {
    TIMER_PARKED[cpu as usize].load(Acquire)
}

const NONE: u32 = u32::MAX;
static IDLE_TARGET: AtomicU32 = AtomicU32::new(NONE);
static IDLE_PAUSED: AtomicBool = AtomicBool::new(false);
static IDLE_RELEASE: AtomicBool = AtomicBool::new(true);

pub fn arm_idle_pause(cpu: u32) {
    assert!(cpu != smp::current() && cpu < smp::count());
    IDLE_PAUSED.store(false, Relaxed);
    IDLE_RELEASE.store(false, Relaxed);
    IDLE_TARGET.store(cpu, Release);
}
pub fn idle_paused() -> bool {
    IDLE_PAUSED.load(Acquire)
}
pub fn release_idle_pause() {
    IDLE_RELEASE.store(true, Release);
}
pub(crate) fn idle_gate(cpu: u32) {
    if IDLE_TARGET.load(Acquire) == cpu
        && IDLE_TARGET
            .compare_exchange(cpu, NONE, AcqRel, Acquire)
            .is_ok()
    {
        IDLE_PAUSED.store(true, Release);
        while !IDLE_RELEASE.load(Acquire) {
            spin_loop();
        }
    }
}

pub fn send_wake(mask: u32) {
    let online = u32::MAX >> (32 - smp::count());
    crate::wake::send(mask & online);
}

pub fn dispatch_observed(
    cpu: u32,
    step: alloc::boxed::Box<dyn FnOnce() + Send>,
    published: fn(u32),
) -> Result<(), iface_platform::PlatformError> {
    crate::carriers::dispatch(cpu, step, Some(published))
}

/// Supervisor alias of pinned kernel storage for permission checks.
pub fn supervisor_alias(value: &'static u8) -> u64 {
    (core::ptr::from_ref(value).addr() + crate::memory::HIGH) as u64
}
