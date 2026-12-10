//! Diagnostic observations for one synchronous edit and the first user
//! re-entry at its new generation. The request, acknowledgement and entry
//! are recorded at their respective operations, independently of each other.
use crate::smp::{self, MAX_CPUS};
use core::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};

static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static OWNER: AtomicU32 = AtomicU32::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);

#[repr(align(64))]
struct Cpu {
    queued: AtomicBool,
    acknowledged: AtomicBool,
    first_entry: AtomicU8,
    interrupts: AtomicU32,
}
static CPUS: [Cpu; MAX_CPUS] = [const {
    Cpu {
        queued: AtomicBool::new(false),
        acknowledged: AtomicBool::new(false),
        first_entry: AtomicU8::new(0),
        interrupts: AtomicU32::new(0),
    }
}; MAX_CPUS];

/// The CPU initiating the scenario is the only controller of this window.
pub fn start(address: usize) {
    assert!(address != 0 && ADDRESS.load(Acquire) == 0);
    for cpu in &CPUS {
        cpu.queued.store(false, Relaxed);
        cpu.acknowledged.store(false, Relaxed);
        cpu.first_entry.store(0, Relaxed);
        cpu.interrupts.store(0, Relaxed);
    }
    OWNER.store(smp::current(), Relaxed);
    ADDRESS.store(address, Release);
}

pub(super) fn entered(cpu: u32, generation: u64, reload: bool) {
    if GENERATION.load(Acquire) == generation {
        let first = &CPUS[cpu as usize].first_entry;
        // Entry runs with IRQs masked; this CPU is the only producer.
        if first.load(Relaxed) == 0 {
            first.store(if reload { 1 } else { 2 }, Release);
        }
    }
}

pub(super) fn interrupt() {
    if ADDRESS.load(Acquire) != 0 {
        let count = &CPUS[smp::current() as usize].interrupts;
        count.store(count.load(Relaxed) + 1, Relaxed);
    }
}

pub(crate) fn editing(address: usize, len: usize, generation: u64) {
    let selected = ADDRESS.load(Acquire);
    if selected != 0
        && selected == address
        && len == iface_domain::PAGE_SIZE
        && OWNER.load(Relaxed) == smp::current()
    {
        let _ = GENERATION.compare_exchange(0, generation, Release, Relaxed);
    }
}

pub(crate) fn enqueued(cpu: usize, generation: u64) {
    if GENERATION.load(Acquire) == generation {
        CPUS[cpu].queued.store(true, Release);
    }
}
pub(crate) fn acknowledged(cpu: usize, generation: u64) {
    if GENERATION.load(Acquire) == generation {
        CPUS[cpu].acknowledged.store(true, Release);
    }
}

pub struct Snapshot {
    pub generation: u64,
    pub queued: u32,
    pub acknowledged: u32,
    pub checked: u32,
    pub reloaded: u32,
    pub interrupts: [u32; MAX_CPUS],
}

pub fn finish() -> Snapshot {
    // All remote fault observations have been joined before closing this edit.
    ADDRESS.store(0, Release);
    let mut snapshot = Snapshot {
        generation: GENERATION.swap(0, core::sync::atomic::Ordering::AcqRel),
        queued: 0,
        acknowledged: 0,
        checked: 0,
        reloaded: 0,
        interrupts: [0; MAX_CPUS],
    };
    for (id, cpu) in CPUS.iter().enumerate() {
        snapshot.queued |= u32::from(cpu.queued.load(Acquire)) << id;
        snapshot.acknowledged |= u32::from(cpu.acknowledged.load(Acquire)) << id;
        let entry = cpu.first_entry.load(Acquire);
        snapshot.checked |= u32::from(entry != 0) << id;
        snapshot.reloaded |= u32::from(entry == 1) << id;
        snapshot.interrupts[id] = cpu.interrupts.load(Relaxed);
    }
    snapshot
}
