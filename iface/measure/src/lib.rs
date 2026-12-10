#![no_std]
#![forbid(unsafe_code)]

//! Per-CPU measurements and export.

extern crate alloc;
pub mod sampler_locks;
pub mod linux;
pub mod tracepoint;

mod block_io;
pub use block_io::{
    BlockDeviceCounter, BlockDeviceCounts, BlockIoCounter, BlockIoCounts, BlockIoMeter, BlockQueueEvent, BlockQueueObserver,
    MAX_BLOCK_DEVICES,
};

mod allocations;
pub use allocations::{
    AllocationCounter, AllocationCounts, AllocationMeter, AllocationSnapshot, MAX_ALLOCATION_CPUS,
};

use alloc::vec::Vec;
use iface_object::ObjectId;
pub mod names;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub time_ns: u64,
    pub cpu: u32,
    pub kind: &'static str,
    pub object: Option<ObjectId>,
    pub activity: Option<ObjectId>,
    pub cause: Option<ObjectId>,
    pub value: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Batch {
    pub records: Vec<Record>,
    pub lost: u64,
}

/// One CPU's counters in the current or most recently frozen measurement window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuCounters {
    pub window_start_ns: u64,
    pub sample_ns: u64,
    pub halt_ns: u64,
    pub halt_count: u64,
    pub carrier_switches: u64,
}

pub trait Measurements: Send + Sync {
    fn enable(&self, enabled: bool);
    /// Allows producers to skip constructing a record while collection is disabled.
    fn enabled(&self) -> bool {
        true
    }
    /// Includes the elapsed part of an in-progress HLT, including host descheduling.
    /// A disabled recorder preserves the last window until collection starts again.
    fn cpu_counters(&self, _cpu: u32) -> Option<CpuCounters> {
        None
    }
    fn record(&self, record: Record);
    /// An allocation-free input for producers that already know each object's
    /// registered type. The native recorder materializes owned IDs only on drain.
    fn record_fixed(&self, record: FixedRecord) {
        if self.enabled() {
            self.record(record.into());
        }
    }
    /// Opt in only if this write cannot allocate, wait or call back into the
    /// producer. Other sinks receive the same record after its service unlocks.
    fn try_record_inline(&self, _record: FixedRecord) -> bool {
        false
    }
    fn drain(&self, cpu: u32, limit: usize) -> Batch;
    /// Consume the same ordered records and loss count when only names and values are needed.
    fn drain_values(&self, cpu: u32, limit: usize, visit: &mut dyn FnMut(&'static str, u64)) -> u64 {
        let batch = self.drain(cpu, limit);
        for row in batch.records {
            visit(row.kind, row.value);
        }
        batch.lost
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceId {
    pub kind: &'static str,
    pub random: u128,
}

impl TraceId {
    pub fn from_object(id: &ObjectId) -> Self {
        Self {
            kind: names::registered(&id.kind).unwrap_or_else(|| names::register(&id.kind)),
            random: id.random,
        }
    }
    pub fn registered(id: &ObjectId) -> Option<Self> {
        Some(Self { kind: names::registered(&id.kind)?, random: id.random })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedRecord {
    pub time_ns: u64,
    pub cpu: u32,
    pub kind: &'static str,
    pub object: Option<TraceId>,
    pub activity: Option<TraceId>,
    pub cause: Option<TraceId>,
    pub value: u64,
}

impl From<FixedRecord> for Record {
    fn from(row: FixedRecord) -> Self {
        let owned = |id: TraceId| ObjectId { kind: id.kind.into(), random: id.random };
        Self { time_ns: row.time_ns, cpu: row.cpu, kind: row.kind, object: row.object.map(owned),
               activity: row.activity.map(owned), cause: row.cause.map(owned), value: row.value }
    }
}
