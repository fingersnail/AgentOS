//! Per-carrier lifetime attribution for VM gate and fault operations.
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use iface_measure::linux::{DurationCount, VmCounts, VmMeter};
use iface_platform::Clock;

static SUBSCRIBERS: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn meter() -> VmMeter { VmMeter::new(&SUBSCRIBERS, snapshot) }

#[repr(align(64))]
struct FaultCounts {
    faults: AtomicU64,
    writes: AtomicU64,
}
static LOCAL: [FaultCounts; agent_base::smp::MAX_CPUS] = [const {
    FaultCounts {
        faults: AtomicU64::new(0),
        writes: AtomicU64::new(0),
    }
}; agent_base::smp::MAX_CPUS];
static PAUSES: AtomicU64 = AtomicU64::new(0);
static WAITS: AtomicU64 = AtomicU64::new(0);
static WAIT_NS: AtomicU64 = AtomicU64::new(0);

static STOPS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static STOP_NS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(super) fn pause_start(syscall: u8) -> Option<(usize, u64)> {
    if !active() || !(9..=11).contains(&syscall) {
        return None;
    }
    Some((
        usize::from(syscall - 9),
        agent_base::apic::LocalCpu.now_ns(),
    ))
}
pub(super) fn pause_end(index: usize, start: u64) {
    STOPS[index].fetch_add(1, Ordering::Relaxed);
    STOP_NS[index].fetch_add(
        agent_base::apic::LocalCpu.now_ns().saturating_sub(start),
        Ordering::Relaxed,
    );
}
pub(crate) fn fault(paused: bool) {
    if active() {
        LOCAL[agent_base::smp::current() as usize]
            .faults
            .fetch_add(1, Ordering::Relaxed);
        if paused {
            PAUSES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn active() -> bool {
    SUBSCRIBERS.load(Ordering::Relaxed) != 0
}

pub(crate) fn first_write() {
    if active() {
        LOCAL[agent_base::smp::current() as usize]
            .writes
            .fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn wait_start(label: &str) -> Option<u64> {
    (active() && label.starts_with("linux.gate."))
        .then(|| agent_base::apic::LocalCpu.now_ns())
}
pub(super) fn wait_end(start: u64) {
    let ns = agent_base::apic::LocalCpu.now_ns().saturating_sub(start);
    WAITS.fetch_add(1, Ordering::Relaxed);
    WAIT_NS.fetch_add(ns, Ordering::Relaxed);
}
fn snapshot() -> VmCounts {
    let pair = |count: &AtomicU64, ns: &AtomicU64| DurationCount {
        count: count.load(Ordering::Acquire), total_ns: ns.load(Ordering::Acquire),
    };
    VmCounts {
        mmap: pair(&STOPS[0], &STOP_NS[0]),
        mprotect: pair(&STOPS[1], &STOP_NS[1]),
        munmap: pair(&STOPS[2], &STOP_NS[2]),
        gate_wait: pair(&WAITS, &WAIT_NS),
        ordinary_faults: LOCAL.iter().map(|c| c.faults.load(Ordering::Acquire)).sum(),
        first_write_faults: LOCAL.iter().map(|c| c.writes.load(Ordering::Acquire)).sum(),
        fault_group_pauses: PAUSES.load(Ordering::Acquire),
    }
}
