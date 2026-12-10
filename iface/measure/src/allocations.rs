//! Lifetime heap operation counts, independent of the trace recorder.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const MAX_ALLOCATION_CPUS: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocationCounts {
    pub allocations: u64,
    pub frees: u64,
}

/// One allocator-owned row per CPU. Separate cache lines avoid false sharing.
#[repr(align(64))]
pub struct AllocationCounter {
    allocations: AtomicU64,
    frees: AtomicU64,
}

impl AllocationCounter {
    pub const fn new() -> Self {
        Self {
            allocations: AtomicU64::new(0),
            frees: AtomicU64::new(0),
        }
    }
    #[inline]
    pub fn record_allocation(&self) {
        self.allocations.fetch_add(1, Relaxed);
    }
    #[inline]
    pub fn record_free(&self) {
        self.frees.fetch_add(1, Relaxed);
    }
    pub fn read(&self) -> AllocationCounts {
        AllocationCounts {
            allocations: self.allocations.load(Relaxed),
            frees: self.frees.load(Relaxed),
        }
    }
}

/// Obtain this service directly with Registry::require::<AllocationMeter>().
/// Each allocator entry is charged to its calling CPU, including a failed
/// allocation. A moving realloc counts its allocation and (on success) free.
/// An in-place resize does neither. Cross-CPU frees count at the freeing CPU.
pub struct AllocationMeter<'a>(&'a [AllocationCounter]);

impl<'a> AllocationMeter<'a> {
    pub fn new(rows: &'a [AllocationCounter]) -> Self {
        assert!(rows.len() <= MAX_ALLOCATION_CPUS);
        Self(rows)
    }

    /// Read a single producer's allocator without walking other CPUs.
    pub fn cpu(&self, cpu: u32) -> &AllocationCounter {
        &self.0[cpu as usize]
    }

    /// Copy each counter independently. Concurrent operations may straddle a
    /// snapshot. Reading never allocates, locks or resets a counter.
    pub fn snapshot(&self) -> AllocationSnapshot {
        let mut result = AllocationSnapshot {
            rows: [AllocationCounts::default(); MAX_ALLOCATION_CPUS],
            len: self.0.len(),
        };
        for (out, counter) in result.rows.iter_mut().zip(self.0) {
            *out = counter.read();
        }
        result
    }
}

pub struct AllocationSnapshot {
    rows: [AllocationCounts; MAX_ALLOCATION_CPUS],
    len: usize,
}

impl AllocationSnapshot {
    /// Online CPUs in CPU ID order.
    pub fn per_cpu(&self) -> &[AllocationCounts] {
        &self.rows[..self.len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_preserve_history_and_charge_operations_to_the_calling_cpu() {
        let rows = [const { AllocationCounter::new() }; 2];
        rows[0].record_allocation();
        let meter = AllocationMeter::new(&rows);
        let before = meter.snapshot();
        rows[1].record_free();
        rows[0].record_allocation();
        let after = meter.snapshot();
        assert_eq!(
            before.per_cpu(),
            &[
                AllocationCounts {
                    allocations: 1,
                    frees: 0
                },
                AllocationCounts::default()
            ]
        );
        assert_eq!(
            after.per_cpu(),
            &[
                AllocationCounts {
                    allocations: 2,
                    frees: 0
                },
                AllocationCounts {
                    allocations: 0,
                    frees: 1
                }
            ]
        );
        assert_eq!(meter.snapshot().per_cpu(), after.per_cpu());
    }
}
