//! Whole-scenario diagnostics, including large requests bypassing the magazine.
//! Per-CPU counters allocate no memory and never take the allocator's locks.
use crate::{apic, heap::cache::CLASSES, heap_profile::Path, machine, smp};
use core::{
    alloc::Layout,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

static ACTIVE: AtomicBool = AtomicBool::new(false);
const SIZES: usize = 32;

#[repr(align(64))]
struct Traffic {
    allocs: [AtomicU64; SIZES],
    hits: AtomicU64,
    locks: AtomicU64,
    waits: AtomicU64,
    ticks: AtomicU64,
    // Per class and direction: successful transfers and actual slot count.
    transfers: [[[AtomicU64; 2]; 2]; CLASSES],
}
static ROWS: [Traffic; smp::MAX_CPUS] = [const {
    Traffic {
        allocs: [const { AtomicU64::new(0) }; SIZES],
        hits: AtomicU64::new(0),
        locks: AtomicU64::new(0),
        waits: AtomicU64::new(0),
        ticks: AtomicU64::new(0),
        transfers: [const { [const { [const { AtomicU64::new(0) }; 2] }; 2] }; CLASSES],
    }
}; smp::MAX_CPUS];

fn local() -> &'static Traffic {
    &ROWS[smp::current() as usize]
}
/// A diagnostic may compare two snapshots taken on the same CPU.
pub(crate) fn local_allocations() -> Option<(u32, u64)> {
    if !ACTIVE.load(Relaxed) {
        return None;
    }
    let cpu = smp::current();
    let count = crate::memory::HEAP_OPERATIONS[cpu as usize].read().allocations;
    Some((cpu, count))
}
pub(crate) fn start() {
    ACTIVE.store(true, Relaxed);
}
pub(crate) fn stamp() -> u64 {
    if ACTIVE.load(Relaxed) { apic::tsc() } else { 0 }
}
pub(crate) fn acquired(start: u64, waited: bool) {
    if start != 0 {
        let elapsed = apic::tsc().wrapping_sub(start);
        let row = local();
        row.locks.fetch_add(1, Relaxed);
        if waited {
            row.waits.fetch_add(1, Relaxed);
            row.ticks.fetch_add(elapsed, Relaxed);
        }
    }
}
pub(crate) fn allocation(layout: Layout, path: Path) {
    if ACTIVE.load(Relaxed) {
        let row = local();
        let size = layout.size().max(layout.align());
        let bin = (usize::BITS - size.saturating_sub(1).leading_zeros()) as usize;
        row.allocs[bin.min(SIZES - 1)].fetch_add(1, Relaxed);
        if matches!(path, Path::Hit) {
            row.hits.fetch_add(1, Relaxed);
        }
    }
}
pub(crate) fn transfer(class: usize, slots: usize, spill: bool) {
    if slots != 0 && ACTIVE.load(Relaxed) {
        let pair = &local().transfers[class][spill as usize];
        pair[0].fetch_add(1, Relaxed);
        pair[1].fetch_add(slots as u64, Relaxed);
    }
}
pub(crate) fn finish() {
    if !ACTIVE.swap(false, Relaxed) {
        return;
    }
    for (cpu, row) in ROWS[..smp::count() as usize].iter().enumerate() {
        let allocs = row.allocs.each_ref().map(|n| n.load(Relaxed));
        machine::print(format_args!(
            "heap-traffic {cpu} {} {} {} {} {} {allocs:?}\n",
            allocs.iter().sum::<u64>(),
            row.hits.load(Relaxed),
            row.locks.load(Relaxed),
            row.waits.load(Relaxed),
            apic::cycles_ns(row.ticks.load(Relaxed))
        ));
        for (class, directions) in row.transfers.iter().enumerate() {
            let [[fills, taken], [spills, returned]] = directions
                .each_ref()
                .map(|p| p.each_ref().map(|n| n.load(Relaxed)));
            if fills + spills != 0 {
                machine::print(format_args!(
                    "heap-batch {cpu} {} {fills} {taken} {spills} {returned}\n",
                    16 << class
                ));
            }
        }
    }
}
