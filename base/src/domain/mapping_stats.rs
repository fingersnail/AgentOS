//! Aggregate map counters for long-running VM probes. A first-touch pass can
//! install hundreds of thousands of pages without allocating a trace row per fault.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);
static PAGES: AtomicU64 = AtomicU64::new(0);
static INVALIDATIONS: AtomicU64 = AtomicU64::new(0);
static NMIS: AtomicU64 = AtomicU64::new(0);
static SPURIOUS: AtomicU64 = AtomicU64::new(0);

struct Invalidations {
    instructions: AtomicU64,
    full: AtomicU64,
}
static TLB: [crate::sync::CacheLine<Invalidations>; crate::smp::MAX_CPUS] = [const {
    crate::sync::CacheLine(Invalidations {
        instructions: AtomicU64::new(0),
        full: AtomicU64::new(0),
    })
};
    crate::smp::MAX_CPUS];

#[derive(Default)]
pub struct Counts {
    pub invpcid_instructions: u64,
    pub full_invalidations: u64,
    pub added_pages: u64,
    pub new_mapping_invalidations: u64,
    pub new_mapping_nmis: u64,
    pub spurious_resumed: u64,
}

pub fn start() {
    for counter in [&PAGES, &INVALIDATIONS, &NMIS, &SPURIOUS] {
        counter.store(0, Ordering::Relaxed);
    }
    for local in &TLB {
        local.0.instructions.store(0, Ordering::Relaxed);
        local.0.full.store(0, Ordering::Relaxed);
    }
    ENABLED.store(true, Ordering::Release);
}

pub fn finish() -> Counts {
    ENABLED.store(false, Ordering::Release);
    Counts {
        invpcid_instructions: TLB
            .iter()
            .map(|v| v.0.instructions.load(Ordering::Acquire))
            .sum(),
        full_invalidations: TLB.iter().map(|v| v.0.full.load(Ordering::Acquire)).sum(),
        added_pages: PAGES.load(Ordering::Acquire),
        new_mapping_invalidations: INVALIDATIONS.load(Ordering::Acquire),
        new_mapping_nmis: NMIS.load(Ordering::Acquire),
        spurious_resumed: SPURIOUS.load(Ordering::Acquire),
    }
}

pub(crate) fn active() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub(super) fn mapped(pages: usize, invalidations: usize, nmis: usize) {
    PAGES.fetch_add(pages as u64, Ordering::Relaxed);
    if invalidations != 0 {
        INVALIDATIONS.fetch_add(invalidations as u64, Ordering::Relaxed);
    }
    if nmis != 0 {
        NMIS.fetch_add(nmis as u64, Ordering::Relaxed);
    }
}

pub(super) fn resumed() {
    if active() {
        SPURIOUS.fetch_add(1, Ordering::Relaxed);
    }
}

// Runs inside the NMI as well as on the initiating carrier.
pub(super) fn invalidated(cpu: usize, instructions: usize, full: bool) {
    if active() {
        TLB[cpu]
            .0
            .instructions
            .fetch_add(instructions as u64, Ordering::Relaxed);
        if full {
            TLB[cpu].0.full.fetch_add(1, Ordering::Relaxed);
        }
    }
}
