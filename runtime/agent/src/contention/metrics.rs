//! Per-carrier counters installed by the instrumented image.
use super::Layer;
use agent_base::sync::ThreadLock;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use iface_platform::Locked;

const LAYERS: &[&str] = &[
    "event",
    "activity",
    "registry",
    "image",
    "admission",
    "frames",
    "activity_rows",
    "activity_notices",
    "ready",
    "wait_index",
    "inbox",
    "host_state",
    "store",
];
const CPUS: usize = 64;
#[repr(align(64))]
struct Counters([AtomicU64; 5]);
use iface_activity::carrier::Phase;

pub struct LockMetrics;
impl iface_activity::carrier::ContentionMetrics for LockMetrics {
    fn select(&self, phase: Phase) { select(phase); }
    fn cpu_times(&self, cpu: usize) -> (u64, u64, u64) { cpu_times(cpu) }
    fn layers(&self) -> &[&str] { LAYERS }
    fn totals(&self, phase: Phase, layer: usize) -> [u64; 5] { totals(phase, layer) }
}

static STATS: [[[Counters; CPUS]; LAYERS.len()]; 2] = [const {
    [const { [const { Counters([const { AtomicU64::new(0) }; 5]) }; CPUS] }; LAYERS.len()]
}; 2];
static PHASE: AtomicU8 = AtomicU8::new(0);

// Native carriers are pinned. Each activity runs synchronously on its carrier,
// so a wait from inside execute can be subtracted exactly once from that span.
#[repr(align(64))]
struct Execution {
    active: AtomicU8,
    elapsed: AtomicU64,
    waits: AtomicU64,
}
static EXEC: [Execution; CPUS] = [const {
    Execution {
        active: AtomicU8::new(0),
        elapsed: AtomicU64::new(0),
        waits: AtomicU64::new(0),
    }
}; CPUS];

pub(crate) fn execution<T>(cpu: u32, op: impl FnOnce() -> T) -> T {
    if PHASE.load(Relaxed) == 0 {
        return op();
    }
    let e = &EXEC[cpu as usize];
    let start = stamp().1;
    e.active.store(1, Relaxed);
    let result = op();
    e.active.store(0, Relaxed);
    e.elapsed.fetch_add(stamp().1 - start, Relaxed);
    result
}

fn cpu_times(cpu: usize) -> (u64, u64, u64) {
    let wait = STATS
        .iter()
        .flat_map(|phase| phase.iter())
        .map(|layer| layer[cpu].0[3].load(Relaxed))
        .sum();
    (
        EXEC[cpu].elapsed.load(Relaxed),
        EXEC[cpu].waits.load(Relaxed),
        wait,
    )
}

/// Only switch phases after all carriers in the preceding window have joined.
fn select(phase: Phase) {
    PHASE.store(phase as u8, core::sync::atomic::Ordering::Release);
}

fn totals(phase: Phase, layer: usize) -> [u64; 5] {
    core::array::from_fn(|i| {
        STATS[phase as usize - 1][layer]
            .iter()
            .map(|cpu| cpu.0[i].load(Relaxed))
            .sum()
    })
}

#[cfg(target_os = "none")]
fn stamp() -> (u32, u64) {
    use iface_platform::Clock;
    (
        agent_base::smp::current(),
        agent_base::apic::LocalCpu.now_ns(),
    )
}
#[cfg(not(target_os = "none"))]
fn stamp() -> (u32, u64) {
    (0, 0)
}

pub(super) struct LockCounters {
    layer: Layer,
    users: AtomicU32,
    previous: AtomicU32,
}

impl LockCounters {
    pub(super) fn new(layer: Layer) -> Self {
        Self { layer, users: AtomicU32::new(0), previous: AtomicU32::new(u32::MAX) }
    }

    #[inline]
    #[track_caller]
    pub(super) fn with<T, R>(&self, lock: &ThreadLock<T>, f: impl FnOnce(&mut T) -> R) -> R {
        let phase = PHASE.load(core::sync::atomic::Ordering::Acquire);
        if phase == 0 {
            return lock.with(f);
        }
        let (_, start) = stamp();
        let overlap = self.users.fetch_add(1, Relaxed) != 0;
        let (result, cpu, wait, held, previous) = lock.with(|value| {
            let (cpu, acquired) = stamp();
            let previous = self.previous.swap(cpu, Relaxed);
            let result = f(value);
            (
                result,
                cpu,
                acquired.saturating_sub(start),
                stamp().1.saturating_sub(acquired),
                previous,
            )
        });
        self.users.fetch_sub(1, Relaxed);
        let counters = &STATS[phase as usize - 1][self.layer as usize][cpu as usize].0;
        if EXEC[cpu as usize].active.load(Relaxed) != 0 {
            EXEC[cpu as usize].waits.fetch_add(wait, Relaxed);
        }
        let handoff = previous != u32::MAX && previous != cpu;
        for (counter, n) in
            counters
                .iter()
                .zip([1, u64::from(overlap), u64::from(handoff), wait, held])
        {
            counter.fetch_add(n, Relaxed);
        }
        result
    }
}
