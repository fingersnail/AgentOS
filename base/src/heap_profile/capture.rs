use super::Path;
use crate::{apic, heap::cache::CLASSES, machine, profile, smp, sync::ThreadLock};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use iface_platform::Locked;

const PATHS: [&str; 4] = ["local", "refill", "spill", "large"];
static ENABLED: AtomicBool = AtomicBool::new(false);
#[derive(Clone, Copy)]
struct Cost {
    count: u64,
    cycles: u64,
}
const ZERO: Cost = Cost {
    count: 0,
    cycles: 0,
};
const FRAMES: usize = 12;
const SITES: usize = if cfg!(feature = "heap-callers") {
    512
} else {
    0
};
#[derive(Clone, Copy)]
struct Site {
    pcs: [usize; FRAMES],
    count: u64,
}
const EMPTY: Site = Site {
    pcs: [0; FRAMES],
    count: 0,
};
struct Stats {
    costs: [[[Cost; 4]; CLASSES + 1]; 2],
    sites: [Site; SITES],
    overflow: u64,
}
impl Stats {
    const fn new() -> Self {
        Self {
            costs: [[[ZERO; 4]; CLASSES + 1]; 2],
            sites: [EMPTY; SITES],
            overflow: 0,
        }
    }
}
static ROWS: [ThreadLock<Stats>; smp::MAX_CPUS] =
    [const { ThreadLock::new(Stats::new()) }; smp::MAX_CPUS];

pub(crate) fn arm() {
    ENABLED.store(true, Relaxed);
}
#[inline]
pub(crate) fn start() -> u64 {
    if ENABLED.load(Relaxed) && profile::detailed() {
        apic::tsc()
    } else {
        0
    }
}

#[cold]
pub(crate) fn record(start: u64, free: bool, class: Option<usize>, path: Path) {
    let cycles = apic::tsc().saturating_sub(start);
    let cpu = smp::current() as usize;
    #[cfg(feature = "heap-callers")]
    let caller = (!free).then(|| smp::stack_trace::<FRAMES>(cpu));
    ROWS[cpu].with(|row| {
        let cost = &mut row.costs[free as usize][class.unwrap_or(CLASSES)][path as usize];
        cost.count += 1;
        cost.cycles += cycles;
        #[cfg(feature = "heap-callers")]
        if let Some(pcs) = caller {
            // Fixed storage keeps tracing independent of the allocator. Any
            // excess distinct stacks remain visible as unclassified calls.
            let hash = pcs.iter().fold(0usize, |h, pc| h.rotate_left(7) ^ pc) % SITES;
            for i in 0..SITES {
                let s = &mut row.sites[(hash + i) % SITES];
                if s.count == 0 || s.pcs == pcs {
                    s.pcs = pcs;
                    s.count += 1;
                    return;
                }
            }
            row.overflow += 1;
        }
    });
}

pub(crate) fn finish() {
    if !ENABLED.swap(false, Relaxed) {
        return;
    }
    let mut costs = [[[ZERO; 4]; CLASSES + 1]; 2];
    for cpu in 0..smp::count() as usize {
        ROWS[cpu].with(|row| {
            for (op, classes) in row.costs.iter().enumerate() {
                for (class, paths) in classes.iter().enumerate() {
                    for (path, cost) in paths.iter().enumerate() {
                        let total = &mut costs[op][class][path];
                        total.count += cost.count;
                        total.cycles += cost.cycles;
                    }
                }
            }
            for site in row.sites.iter().filter(|s| s.count != 0) {
                machine::print(format_args!("heap-site {} {:x?}\n", site.count, site.pcs));
            }
            if row.overflow != 0 {
                machine::print(format_args!("heap-site {} []\n", row.overflow));
            }
            row.costs = [[[ZERO; 4]; CLASSES + 1]; 2];
            row.sites.fill(EMPTY);
            row.overflow = 0;
        });
    }
    for (op, classes) in costs.iter().enumerate() {
        for (class, paths) in classes.iter().enumerate() {
            for (path, cost) in paths.iter().enumerate() {
                if cost.count != 0 {
                    let bytes = if class == CLASSES { 0 } else { 16 << class };
                    machine::print(format_args!(
                        "heap-cost {} {} {} {} {}\n",
                        ["alloc", "free"][op],
                        bytes,
                        PATHS[path],
                        cost.count,
                        apic::cycles_ns(cost.cycles)
                    ));
                }
            }
        }
    }
}
