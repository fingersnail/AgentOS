use agent_base::sync::ThreadLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use crossbeam_queue::ArrayQueue;
use iface_measure::{Batch, CpuCounters, FixedRecord, Measurements, Record};
use iface_platform::Locked;
use spin::Once;

enum Sample {
    Fixed(FixedRecord),
    Owned(Record),
}

struct Ring {
    records: ArrayQueue<Sample>,
    lost: AtomicU64,
    writers: AtomicUsize,
}

impl Ring {
    fn drain(&self, count: usize, mut visit: impl FnMut(Sample)) -> u64 {
        for _ in 0..count {
            let Some(row) = self.records.pop() else { break };
            visit(row);
        }
        self.lost.swap(0, Ordering::AcqRel)
    }
}

const CLOSED: usize = 1 << (usize::BITS - 1);

pub struct Recorder {
    enabled: AtomicBool,
    cpus: u32,
    limit: usize,
    rings: Once<Vec<Ring>>,
    window: ThreadLock<()>,
}

impl Recorder {
    pub fn new(cpus: u32, limit: usize) -> Self {
        assert!(cpus > 0 && limit > 0);
        Self {
            enabled: AtomicBool::new(false),
            cpus,
            limit,
            rings: Once::new(),
            window: ThreadLock::new(()),
        }
    }

    fn push(&self, cpu: u32, sample: Sample) {
        let Some(rings) = self.rings.get() else {
            return;
        };
        let Some(ring) = rings.get(cpu as usize) else {
            return;
        };
        // A freezer closes admission before waiting for already admitted writes.
        // Recorders on a CPU only touch that CPU's admission word and queue.
        let admission = ring.writers.fetch_add(1, Ordering::Acquire);
        if admission & CLOSED == 0 && ring.records.push(sample).is_err() {
            ring.lost.fetch_add(1, Ordering::Relaxed);
        }
        ring.writers.fetch_sub(1, Ordering::Release);
    }
}

impl Measurements for Recorder {
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn enable(&self, enabled: bool) {
        #[cfg(target_os = "none")]
        iface_measure::sampler_locks::acquiring(agent_base::smp::current());
        self.window.with(|_| {
            if enabled {
                let rings = self.rings.call_once(|| {
                    (0..self.cpus)
                        .map(|_| Ring {
                            records: ArrayQueue::new(self.limit),
                            lost: AtomicU64::new(0),
                            writers: AtomicUsize::new(CLOSED),
                        })
                        .collect()
                });
                for ring in rings {
                    ring.writers.fetch_and(!CLOSED, Ordering::Release);
                }
            }
            #[cfg(target_os = "none")]
            agent_base::cpu_measure::enable(enabled);
            self.enabled.store(enabled, Ordering::Release);
            if !enabled && let Some(rings) = self.rings.get() {
                for ring in rings {
                    if ring.writers.fetch_or(CLOSED, Ordering::AcqRel) & !CLOSED != 0 {
                        while ring.writers.load(Ordering::Acquire) != CLOSED {
                            core::hint::spin_loop();
                        }
                    }
                }
            }
        });
    }

    fn cpu_counters(&self, _cpu: u32) -> Option<CpuCounters> {
        #[cfg(target_os = "none")]
        return agent_base::cpu_measure::snapshot(_cpu);
        #[cfg(not(target_os = "none"))]
        None
    }

    fn record(&self, row: Record) {
        if self.enabled() {
            #[cfg(target_os = "none")]
            agent_base::record_scheduler_steal(row.time_ns, row.cpu, row.kind);
            self.push(row.cpu, Sample::Owned(row));
        }
    }

    fn record_fixed(&self, row: FixedRecord) {
        if self.enabled() {
            #[cfg(target_os = "none")]
            agent_base::record_scheduler_steal(row.time_ns, row.cpu, row.kind);
            self.push(row.cpu, Sample::Fixed(row));
        }
    }

    fn try_record_inline(&self, row: FixedRecord) -> bool {
        self.record_fixed(row);
        true
    }

    fn drain(&self, cpu: u32, limit: usize) -> Batch {
        let Some(ring) = self.rings.get().and_then(|rings| rings.get(cpu as usize)) else {
            return Batch { records: Vec::new(), lost: 0 };
        };
        let count = limit.min(ring.records.len());
        let mut records = Vec::with_capacity(count);
        let lost = ring.drain(count, |row| records.push(match row {
            Sample::Owned(row) => row,
            Sample::Fixed(row) => row.into(),
        }));
        Batch { records, lost }
    }

    fn drain_values(&self, cpu: u32, limit: usize, visit: &mut dyn FnMut(&'static str, u64)) -> u64 {
        let Some(ring) = self.rings.get().and_then(|rings| rings.get(cpu as usize)) else {
            return 0;
        };
        ring.drain(limit.min(ring.records.len()), |row| match row {
            Sample::Owned(row) => visit(row.kind, row.value),
            Sample::Fixed(row) => visit(row.kind, row.value),
        })
    }
}
