use super::Service;
use crate::{
    apic,
    lock_sites::{GROUPS, LockSites, OVERFLOW, Totals, group},
    machine,
    sync::IrqGuard,
};
use core::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU64,
    Ordering::{Relaxed, SeqCst},
};
use core::{cell::UnsafeCell, panic::Location};

const NAMES: [&str; 9] = [
    "alloc",
    "free",
    "grow",
    "frames",
    "clock",
    "switch",
    "remote_wake",
    "block_read",
    "block_write",
];
#[repr(align(64))]
struct CpuSamples {
    counts: [AtomicU64; NAMES.len()],
    cycles: [AtomicU64; NAMES.len()],
}
static SAMPLES: [CpuSamples; crate::smp::MAX_CPUS] = [const {
    CpuSamples {
        counts: [const { AtomicU64::new(0) }; NAMES.len()],
        cycles: [const { AtomicU64::new(0) }; NAMES.len()],
    }
}; crate::smp::MAX_CPUS];
static ENABLED: AtomicBool = AtomicBool::new(false);
static PHASE: AtomicU8 = AtomicU8::new(0);
static LOCK_TIMING: AtomicBool = AtomicBool::new(false);
static START: AtomicU64 = AtomicU64::new(0);
const BASIC: u8 = 1;
const DETAILED: u8 = 2;
static STARTED: AtomicBool = AtomicBool::new(false);
static HEAP_TIMING: AtomicBool = AtomicBool::new(false);

pub struct Span {
    service: Service,
    start: u64,
}
#[inline]
pub fn enter(service: Service) -> Span {
    Span {
        service,
        start: if ENABLED.load(Relaxed) {
            apic::tsc()
        } else {
            0
        },
    }
}
impl Drop for Span {
    #[inline]
    fn drop(&mut self) {
        if self.start != 0 {
            let ticks = apic::tsc().saturating_sub(self.start);
            let i = self.service as usize;
            let samples = &SAMPLES[crate::smp::current() as usize];
            samples.cycles[i].fetch_add(ticks, Relaxed);
            samples.counts[i].fetch_add(1, Relaxed);
        }
    }
}

#[inline]
pub(crate) fn lock_start() -> u64 {
    if LOCK_TIMING.load(Relaxed) && PHASE.load(Relaxed) == DETAILED {
        apic::tsc()
    } else {
        0
    }
}

#[repr(align(64))]
struct CpuLocks {
    writing: AtomicBool,
    sites: UnsafeCell<LockSites<512>>,
}

// A CPU updates only its own table with local IRQs masked. NMI handlers do
// not acquire sampled locks. Export closes the phase, then waits for every
// writer that could have observed it open before draining that CPU's table.
unsafe impl Sync for CpuLocks {}
static LOCKS: [CpuLocks; crate::smp::MAX_CPUS] = [const {
    CpuLocks {
        writing: AtomicBool::new(false),
        sites: UnsafeCell::new(LockSites::new()),
    }
}; crate::smp::MAX_CPUS];

#[track_caller]
pub(crate) fn record_lock(start: u64, acquired: u64, waited: bool) {
    let hold = apic::tsc() - acquired;
    let _irq = IrqGuard::new();
    let local = &LOCKS[crate::smp::current() as usize];
    local.writing.store(true, SeqCst);
    if PHASE.load(SeqCst) == DETAILED {
        let sites = unsafe { &mut *local.sites.get() };
        sites.record(
            Location::caller(),
            if waited { acquired - start } else { 0 },
            hold,
        );
    }
    local.writing.store(false, SeqCst);
}

fn export_locks(name: &str) {
    let mut rows = [Totals::default(); GROUPS.len()];
    for local in &LOCKS {
        while local.writing.load(SeqCst) {
            core::hint::spin_loop();
        }
        let sites = unsafe { &mut *local.sites.get() };
        sites.drain(|site, totals| {
            rows[site.map_or(OVERFLOW, |s| group(s.file()))].add(totals);
            #[cfg(feature = "workload-trace")]
            if let Some(site) = site {
                machine::print(format_args!(
                    "lock-site {} {} {} {site}\n",
                    totals.calls, totals.wait, totals.hold
                ));
            }
        });
    }
    for (group, totals) in GROUPS.iter().zip(rows) {
        let Totals { calls, wait, hold } = totals;
        #[cfg(feature = "workload-trace")]
        machine::print(format_args!("lock-total {group} {calls} {wait} {hold}\n"));
        machine::print(format_args!(
            "base-profile {name} lock-{group}-wait {calls} {}\n",
            apic::cycles_ns(wait)
        ));
        machine::print(format_args!(
            "base-profile {name} lock-{group}-hold {calls} {}\n",
            apic::cycles_ns(hold)
        ));
    }
}

fn start(phase: u8) {
    if phase == DETAILED && HEAP_TIMING.load(Relaxed) {
        crate::heap_profile::arm();
    }
    START.store(apic::tsc(), Relaxed);
    PHASE.store(phase, Relaxed);
    ENABLED.store(true, Relaxed);
}
fn end(name: &str, next: u8) {
    let phase = PHASE.swap(0, SeqCst);
    if phase == 0 {
        return;
    }
    ENABLED.store(false, Relaxed);
    let wall = apic::cycles_ns(apic::tsc() - START.load(Relaxed));
    if phase == DETAILED {
        crate::heap_profile::finish();
    }
    machine::print(format_args!("base-profile {name} wall {wall}\n"));
    for (i, metric) in NAMES.into_iter().enumerate() {
        let count: u64 = SAMPLES.iter().map(|s| s.counts[i].swap(0, Relaxed)).sum();
        let ns = apic::cycles_ns(SAMPLES.iter().map(|s| s.cycles[i].swap(0, Relaxed)).sum());
        machine::print(format_args!("base-profile {name} {metric} {count} {ns}\n"));
    }
    if phase == DETAILED && LOCK_TIMING.load(Relaxed) {
        export_locks(name);
    }
    if next != 0 {
        start(next);
    }
}

pub(crate) fn begin(r: &agent_assembly::Registry) {
    use alloc::sync::Arc;
    use iface_platform::{BootConfig, parameters::Profile};
    if STARTED.swap(true, SeqCst) {
        return;
    }
    let mode = r.require::<Arc<dyn BootConfig>>().profile();
    LOCK_TIMING.store(mode == Some(Profile::Locks), Relaxed);
    HEAP_TIMING.store(mode == Some(Profile::Heap), Relaxed);
    let details = r.get::<super::InitialWindow>().is_none_or(|w| w.collect_details);
    start(if details { DETAILED } else { BASIC });
}

pub(crate) fn detailed() -> bool {
    PHASE.load(Relaxed) == DETAILED
}

/// Report a completed window and begin the next one. The workload controls its boundaries.
pub fn advance(completed: &str, collect_details: bool) {
    end(completed, if collect_details { DETAILED } else { BASIC });
}

pub fn finish(completed: &str) {
    end(completed, 0);
}
