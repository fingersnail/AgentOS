//! Carrier stacks use a supervisor-only virtual range immediately past the direct
//! map. An idle slot keeps its guard, mapping and backing until memory pressure.
use super::{FRAMES, PAGE, PHYS_LIMIT, Stack, allocator, direct};
use crate::{
    carriers::CAPACITY,
    smp,
    sync::{CacheLine, ThreadLock},
};
use core::sync::atomic::{AtomicU64, Ordering::*};
use iface_platform::Locked;

const PAGES: usize = CarrierStack::USABLE_BYTES / PAGE;
const LANE: usize = CAPACITY + 1;
const SLOTS: usize = LANE * smp::MAX_CPUS;
const SLOT_BITS: u64 = u64::MAX >> (u64::BITS as usize - LANE);
pub(super) const TABLE_COUNT: usize = (SLOTS * (PAGES + 1)).div_ceil(512);
const EXTENT_PAGES: usize = (2 << 20) / PAGE;
const _: () = assert!(EXTENT_PAGES.is_multiple_of(PAGES));
// Each set bit publishes one fully retired, still mapped stack. A taker and
// a pressure drain compete for the same bit, even when a carrier has migrated.
static IDLE: [CacheLine<AtomicU64>; smp::MAX_CPUS] =
    [const { CacheLine(AtomicU64::new(0)) }; smp::MAX_CPUS];
// Reservations include live and idle slots, and slots awaiting TLB acknowledgements.
struct Pool {
    occupied: [u64; smp::MAX_CPUS],
    extent: core::ops::Range<usize>,
    #[cfg(feature = "workload-trace")]
    peak: Option<usize>,
}
static POOL: ThreadLock<Pool> = ThreadLock::new(Pool {
    occupied: [0; smp::MAX_CPUS],
    extent: 0..0,
    #[cfg(feature = "workload-trace")]
    peak: None,
});

impl Pool {
    fn reserve(&mut self, preferred: usize) -> Option<(usize, usize)> {
        let lane = if self.occupied[preferred] != SLOT_BITS {
            preferred
        } else {
            self.occupied.iter().position(|bits| *bits != SLOT_BITS)?
        };
        let bit = self.occupied[lane].trailing_ones() as usize;
        let slot = lane * LANE + bit;
        if self.extent.is_empty() {
            // A fragmented machine can still supply an individual stack.
            self.extent = FRAMES.with(|frames| {
                frames
                    .take(EXTENT_PAGES)
                    .map(|at| at..at + EXTENT_PAGES * PAGE)
                    .or_else(|| frames.take(PAGES).map(|at| at..at + PAGES * PAGE))
            })?;
        }
        let physical = self.extent.start;
        self.extent.start += PAGES * PAGE;
        self.occupied[lane] |= 1 << bit;
        #[cfg(feature = "workload-trace")]
        if let Some(peak) = self.peak {
            self.peak = Some(peak.max(self.slots()));
        }
        Some((slot, physical))
    }

    #[cfg(feature = "workload-trace")]
    fn slots(&self) -> usize {
        self.occupied.iter().map(|w| w.count_ones() as usize).sum()
    }
}

// Called outside allocator locks. Detach idle stacks before unmapping, and
// keep each slot reserved until stale translations have been invalidated.
pub(super) fn reclaim() {
    POOL.with(|pool| {
        let tail = core::mem::take(&mut pool.extent);
        if !tail.is_empty() {
            FRAMES.with(|f| f.mark(tail.start as u64, tail.len() as u64, true));
        }
    });
    for (lane, idle) in IDLE.iter().enumerate() {
        let mut slots = idle.0.swap(0, Acquire);
        while slots != 0 {
            let bit = slots.trailing_zeros() as usize;
            slots &= slots - 1;
            let slot = lane * LANE + bit;
            let physical = direct::unmap_carrier(slot * (PAGES + 1) + 1, PAGES);
            POOL.with(|pool| {
                FRAMES.with(|f| f.mark(physical as u64, CarrierStack::USABLE_BYTES as u64, true));
                pool.occupied[lane] &= !(1 << bit);
            });
        }
    }
}

pub(crate) struct CarrierStack(usize);
impl CarrierStack {
    // A native-tools worker can enter a database parser from the shell and
    // an interpreter in one turn. Keep the guard and charge the entire slot.
    // Boot and privilege stacks are independent of this build option.
    pub(crate) const USABLE_BYTES: usize = if cfg!(feature = "native-tool-stacks") {
        128 * 1024
    } else {
        Stack::USABLE_BYTES
    };

    fn take_idle(lane: usize) -> Option<Self> {
        IDLE[lane]
            .0
            .fetch_update(Acquire, Relaxed, |bits| {
                (bits != 0).then(|| bits & (bits - 1))
            })
            .ok()
            .map(|bits| Self(lane * LANE + bits.trailing_zeros() as usize))
    }

    pub(crate) fn take(preferred: usize) -> Option<Self> {
        if let Some(stack) = Self::take_idle(preferred) {
            return Some(stack);
        }
        for lane in 0..IDLE.len() {
            if lane != preferred
                && let Some(stack) = Self::take_idle(lane)
            {
                return Some(stack);
            }
        }
        let take = || POOL.with(|pool| pool.reserve(preferred));
        let (slot, physical) = take().or_else(|| {
            allocator::reclaim();
            take()
        })?;
        direct::map_carrier(slot * (PAGES + 1) + 1, physical, PAGES);
        Some(Self(slot))
    }

    pub(crate) fn top(&self) -> usize {
        PHYS_LIMIT + (self.0 + 1) * (PAGES + 1) * PAGE
    }
}
impl Drop for CarrierStack {
    fn drop(&mut self) {
        IDLE[self.0 / LANE]
            .0
            .fetch_or(1 << (self.0 % LANE), Release);
    }
}

#[cfg(feature = "workload-trace")]
pub(super) mod measurement {
    use super::*;
    use crate::{apic::LocalCpu, memory::KernelMemory};
    use crate::sync::InstallSlot;
    use core::sync::atomic::AtomicU64;
    use iface_platform::Clock;

    pub struct CarrierStackSample {
        pub phase: &'static str,
        pub time_ns: u64,
        pub slots: usize,
        pub peak_slots: usize,
        pub cached: u32,
        pub stack_pool_bytes: usize,
        pub largest_free_bytes: usize,
        pub heap_peak_bytes: u64,
    }

    static OBSERVER: InstallSlot<fn(CarrierStackSample)> = InstallSlot::new();

    /// Install a nonallocating observer before enabling the measurement window.
    pub fn observe_carrier_stacks(observer: fn(CarrierStackSample)) -> bool {
        OBSERVER.install(observer)
    }
    static NEXT_SAMPLE: AtomicU64 = AtomicU64::new(u64::MAX);
    static HEAP_PEAK: AtomicU64 = AtomicU64::new(0);
    static OUTPUT: ThreadLock<()> = ThreadLock::new(());
    const INTERVAL: u64 = 1_000_000_000;

    impl CarrierStack {
        // Deliver snapshots in clock order, including both ends of the recorder window.
        pub(crate) fn measurement_window(start: bool) {
            if OBSERVER.get().is_none() {
                return;
            }
            OUTPUT.with(|_| {
                let ns = LocalCpu.now_ns();
                let heap = KernelMemory::usage().heap_allocated_bytes;
                if start {
                    POOL.with(|pool| pool.peak = Some(pool.slots()));
                    HEAP_PEAK.store(heap, Relaxed);
                    Self::emit("start", ns, heap);
                    NEXT_SAMPLE.store(ns.saturating_add(INTERVAL), Release);
                } else if NEXT_SAMPLE.swap(u64::MAX, AcqRel) != u64::MAX {
                    Self::emit("end", ns, heap);
                    POOL.with(|pool| pool.peak = None);
                }
            });
        }

        pub(crate) fn sample(heap: u64) {
            let next = NEXT_SAMPLE.load(Acquire);
            if next == u64::MAX {
                return;
            }
            HEAP_PEAK.fetch_max(heap, Relaxed);
            if LocalCpu.now_ns() < next {
                return;
            }
            OUTPUT.with(|_| {
                let ns = LocalCpu.now_ns();
                if ns >= NEXT_SAMPLE.load(Relaxed) {
                    NEXT_SAMPLE.store(ns.saturating_add(INTERVAL), Release);
                    Self::emit("sample", ns, heap);
                }
            });
        }

        fn emit(phase: &'static str, ns: u64, heap: u64) {
            let (slots, peak, tail) =
                POOL.with(|p| (p.slots(), p.peak.unwrap_or(0), p.extent.len()));
            let bytes = slots * CarrierStack::USABLE_BYTES + tail;
            let cached: u32 = IDLE
                .iter()
                .map(|lane| lane.0.load(Relaxed).count_ones())
                .sum();
            let largest = FRAMES.with(|f| f.largest_free_pages()) * PAGE;
            let heap = HEAP_PEAK.fetch_max(heap, Relaxed).max(heap);
            if let Some(observer) = OBSERVER.get() {
                observer(CarrierStackSample {
                    phase, time_ns: ns, slots, peak_slots: peak, cached,
                    stack_pool_bytes: bytes, largest_free_bytes: largest, heap_peak_bytes: heap,
                });
            }
        }
    }
}
