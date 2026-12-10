//! Lifetime counts of hardware block requests, indexed by virtio-blk ordinal.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Virtio block queue transitions, observed in device order.
#[derive(Clone, Copy)]
pub enum BlockQueueEvent {
    Stage { operation: u32, slot: usize },
    Complete { operation: u32, slot: usize },
    Notify { depth: usize },
}

/// A nonblocking observer invoked under the disk queue lock. The first argument
/// is the disk ordinal. Callbacks must not re-enter the storage service.
#[derive(Clone, Copy)]
pub struct BlockQueueObserver(pub fn(usize, BlockQueueEvent));

/// Device 0 is the primary volume and device 1 is the independent scratch disk.
pub const MAX_BLOCK_DEVICES: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockIoCounts {
    pub submissions: u64,
    pub submitted_bytes: u64,
    pub completions: u64,
    pub completed_bytes: u64,
    pub waits: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockDeviceCounts {
    pub reads: BlockIoCounts,
    pub writes: BlockIoCounts,
}

#[derive(Default)]
#[repr(align(64))]
pub struct BlockIoCounter {
    submissions: AtomicU64,
    submitted_bytes: AtomicU64,
    completions: AtomicU64,
    completed_bytes: AtomicU64,
    waits: AtomicU64,
}

impl BlockIoCounter {
    pub const fn new() -> Self {
        Self {
            submissions: AtomicU64::new(0),
            submitted_bytes: AtomicU64::new(0),
            completions: AtomicU64::new(0),
            completed_bytes: AtomicU64::new(0),
            waits: AtomicU64::new(0),
        }
    }

    /// Each published descriptor chain counts once, independently of doorbells.
    pub fn submitted(&self, requests: u32, payload_bytes: usize) {
        self.submissions.fetch_add(u64::from(requests), Relaxed);
        self.submitted_bytes
            .fetch_add(payload_bytes as u64, Relaxed);
    }

    /// Count a used descriptor even on error. Only a validated successful
    /// completion contributes payload bytes (excludes request header and status).
    pub fn completed(&self, payload_bytes: usize) {
        self.completions.fetch_add(1, Relaxed);
        self.completed_bytes
            .fetch_add(payload_bytes as u64, Relaxed);
    }

    /// One queue service registration entered its wait path at least once.
    pub fn waited(&self) {
        self.waits.fetch_add(1, Relaxed);
    }

    fn read(&self) -> BlockIoCounts {
        BlockIoCounts {
            submissions: self.submissions.load(Relaxed),
            submitted_bytes: self.submitted_bytes.load(Relaxed),
            completions: self.completions.load(Relaxed),
            completed_bytes: self.completed_bytes.load(Relaxed),
            waits: self.waits.load(Relaxed),
        }
    }
}

#[derive(Default)]
pub struct BlockDeviceCounter {
    pub reads: BlockIoCounter,
    pub writes: BlockIoCounter,
}

impl BlockDeviceCounter {
    pub const fn new() -> Self {
        Self {
            reads: BlockIoCounter::new(),
            writes: BlockIoCounter::new(),
        }
    }
}

/// Obtain with Registry::require::<BlockIoMeter>(). Rows correspond to device
/// ordinals, including absent ordinals. Counters start at device installation.
pub struct BlockIoMeter<'a>([Option<&'a BlockDeviceCounter>; MAX_BLOCK_DEVICES]);

impl<'a> BlockIoMeter<'a> {
    pub fn new(devices: [Option<&'a BlockDeviceCounter>; MAX_BLOCK_DEVICES]) -> Self {
        Self(devices)
    }

    /// Sample each atomic independently, without locking, allocating or resetting
    /// counts. Concurrent operations can straddle a snapshot.
    pub fn snapshot(&self) -> [Option<BlockDeviceCounts>; MAX_BLOCK_DEVICES] {
        self.0.map(|slot| {
            slot.map(|d| BlockDeviceCounts {
                reads: d.reads.read(),
                writes: d.writes.read(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_preserve_device_ordinals_direction_and_failed_completions() {
        let volume = BlockDeviceCounter::new();
        let scratch = BlockDeviceCounter::new();
        let meter = BlockIoMeter::new([Some(&volume), Some(&scratch)]);
        let initial = meter.snapshot();
        volume.reads.submitted(1, 512);
        scratch.writes.submitted(2, 1536);
        scratch.writes.waited();
        volume.reads.completed(512);
        scratch.writes.completed(1024);
        scratch.writes.completed(0);
        let after = meter.snapshot();
        assert_eq!(initial, [Some(BlockDeviceCounts::default()); 2]);
        assert_eq!(after[0].unwrap().writes, BlockIoCounts::default());
        assert_eq!(after[1].unwrap().reads, BlockIoCounts::default());
        assert_eq!(
            after[0].unwrap().reads,
            BlockIoCounts {
                submissions: 1,
                submitted_bytes: 512,
                completions: 1,
                completed_bytes: 512,
                waits: 0,
            }
        );
        assert_eq!(
            after[1].unwrap().writes,
            BlockIoCounts {
                submissions: 2,
                submitted_bytes: 1536,
                completions: 2,
                completed_bytes: 1024,
                waits: 1,
            }
        );
        assert_eq!(
            BlockIoMeter::new([None, Some(&scratch)]).snapshot(),
            [None, after[1]]
        );
        assert_eq!(meter.snapshot(), after);
    }
}
