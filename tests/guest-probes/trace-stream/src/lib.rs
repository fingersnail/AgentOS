#![no_std]
#![forbid(unsafe_code)]

//! Ordered scratch-disk and serial export for guest measurements.
extern crate alloc;
use agent_base::sync::ThreadLock;
use alloc::{collections::VecDeque, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use iface_block::BlockDevice;
use iface_measure::{Measurements, TraceId};
use iface_platform::Locked;
use iface_serial::SerialDevice;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TraceError {
    InvalidRecord,
    Full,
    Io,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceSummary {
    pub channel: &'static str,
    pub count: u64,
    pub lost: u64,
}

/// A sample with static type names and inline identifiers. Copying it does not allocate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceSample {
    pub time_ns: u64,
    pub kind: &'static str,
    pub object: Option<TraceId>,
    pub activity: Option<TraceId>,
    pub value: u64,
}

impl TraceSample {
    pub fn to_row(self, cpu: u32) -> serde_json::Value {
        let id = |v: TraceId| alloc::format!("{}_{:032x}", v.kind, v.random);
        let mut row = serde_json::json!({
            "kind": self.kind, "time_ns": self.time_ns, "cpu": cpu, "value": self.value,
            "object": self.object.map(id), "activity": self.activity.map(id)
        });
        if self.kind == "iteration" {
            row["i"] = self.value.into();
        }
        row
    }
}

/// One ordered JSONL export per benchmark boot, shared by all producers.
pub trait BenchTrace: Send + Sync {
    fn record(&self, row: &serde_json::Value) -> Result<(), TraceError>;
    /// Prepare room for a burst before entering a measured interval.
    fn reserve_samples(&self, _cpu: u32, _additional: usize) -> Result<(), TraceError> {
        Ok(())
    }
    fn record_sample(&self, cpu: u32, sample: TraceSample) -> Result<(), TraceError> {
        self.record(&sample.to_row(cpu))
    }
    /// Publish earlier samples on this CPU before a dependent JSON record.
    fn drain_samples(&self, _cpu: u32) {}
    /// Export a frozen ring and include rejected records in the loss count.
    fn drain_cpu(&self, source: &dyn Measurements, cpu: u32);
    /// Publish all complete records before printing the end summary.
    fn finish(&self) -> TraceSummary;
}

#[cfg(target_os = "none")]
pub fn install(r: &mut agent_assembly::Registry) {
    use iface_platform::BootConfig;
    let config = r.require::<Arc<dyn BootConfig>>();
    let force_serial = match config.get("BENCH_TRACE") {
        None | Some("auto" | "disk") => false,
        Some("serial") => true,
        Some(_) => panic!("invalid BENCH_TRACE"),
    };
    if config.get("BENCH_CASE").is_some_and(|case| case.starts_with("q2-")) {
        r.provide(agent_base::profile::InitialWindow { collect_details: false });
    }
    let disk = r.get::<iface_block::ScratchDisk>().map(|scratch| scratch.0.clone());
    let serial = r.require::<Arc<dyn SerialDevice>>().clone();
    r.provide::<Arc<dyn BenchTrace>>(Arc::new(Exporter::with_cpus(
        disk, serial, force_serial, agent_base::smp::count(),
    )));
}

const MAGIC: &[u8; 8] = b"AGOSM5\0\x01";
const HEADER: usize = 16;
const BATCH: usize = 32 * 1024;

// Write sector zero last so a valid header describes a complete payload.
// The payload starts at offset 16 and continues in batches of whole sectors.
struct DiskStream {
    device: Arc<dyn BlockDevice>,
    first: Vec<u8>,
    pending: Vec<u8>,
    next_block: u64,
    length: u64,
}

impl DiskStream {
    fn new(device: Arc<dyn BlockDevice>) -> Self {
        Self {
            device,
            first: Vec::new(),
            pending: Vec::new(),
            next_block: 1,
            length: 0,
        }
    }

    fn invalidate(&mut self) -> Result<(), TraceError> {
        let block = self.device.block_size();
        if !(HEADER..=BATCH).contains(&block)
            || !block.is_power_of_two()
            || self.device.block_count() == 0
        {
            return Err(TraceError::Io);
        }
        self.first.resize(block, 0);
        self.device
            .write_blocks(0, &self.first)
            .map_err(|_| TraceError::Io)
    }

    fn write_pending(&mut self) -> Result<(), TraceError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let block = self.first.len();
        self.pending
            .resize(self.pending.len().next_multiple_of(block), 0);
        self.device
            .write_blocks(self.next_block, &self.pending)
            .map_err(|_| TraceError::Io)?;
        self.next_block += (self.pending.len() / block) as u64;
        self.pending.clear();
        Ok(())
    }

    fn append(&mut self, mut line: &[u8]) -> Result<(), TraceError> {
        let block = self.first.len();
        let capacity = self.device.block_count().saturating_mul(block as u64) - HEADER as u64;
        let new_length = self
            .length
            .checked_add(line.len() as u64)
            .filter(|len| *len <= capacity)
            .ok_or(TraceError::Full)?;
        let first_payload = block - HEADER;
        if self.length < first_payload as u64 {
            let at = HEADER + self.length as usize;
            let n = line.len().min(block - at);
            self.first[at..at + n].copy_from_slice(&line[..n]);
            line = &line[n..];
        }
        while !line.is_empty() {
            let n = line.len().min(BATCH - self.pending.len());
            self.pending.extend_from_slice(&line[..n]);
            line = &line[n..];
            if self.pending.len() == BATCH {
                self.write_pending()?;
            }
        }
        self.length = new_length;
        Ok(())
    }

    fn publish(&mut self) -> Result<(), TraceError> {
        self.write_pending()?;
        self.first[..8].copy_from_slice(MAGIC);
        self.first[8..HEADER].copy_from_slice(&self.length.to_le_bytes());
        self.device
            .write_blocks(0, &self.first)
            .map_err(|_| TraceError::Io)
    }
}

/// Shared benchmark stream backed by the injected scratch disk or console.
pub struct Exporter {
    state: ThreadLock<Option<State>>,
    #[cfg(target_os = "none")]
    available: agent_base::carriers::Event,
    rings: Vec<ThreadLock<Ring>>,
    closed: AtomicBool,
}

struct Ring {
    samples: VecDeque<TraceSample>,
    lost: u64,
}

struct State {
    disk: Option<DiskStream>,
    serial: Arc<dyn SerialDevice>,
    summary: TraceSummary,
    started: bool,
    failed: bool,
    finished: bool,
}

// Only the owner accesses the output stream. Returning the state on drop
// also restores it if a host-side writer unwinds during a callback.
struct StreamLease<'a> {
    exporter: &'a Exporter,
    state: Option<State>,
}

impl Drop for StreamLease<'_> {
    fn drop(&mut self) {
        self.exporter.state.with(|slot| *slot = self.state.take());
        #[cfg(target_os = "none")]
        self.exporter.available.signal();
    }
}

impl Exporter {
    fn with_stream<R>(&self, write: impl FnOnce(&mut State) -> R) -> R {
        loop {
            #[cfg(target_os = "none")]
            let observed = self.available.generation();
            if let Some(state) = self.state.with(Option::take) {
                let mut lease = StreamLease {
                    exporter: self,
                    state: Some(state),
                };
                return write(lease.state.as_mut().unwrap());
            }
            #[cfg(target_os = "none")]
            if self.available.wait(observed) {
                continue;
            }
            core::hint::spin_loop();
        }
    }

    pub fn new(
        disk: Option<Arc<dyn BlockDevice>>,
        serial: Arc<dyn SerialDevice>,
        force_serial: bool,
    ) -> Self {
        Self::with_cpus(disk, serial, force_serial, 1)
    }

    pub fn with_cpus(
        disk: Option<Arc<dyn BlockDevice>>,
        serial: Arc<dyn SerialDevice>,
        force_serial: bool,
        cpus: u32,
    ) -> Self {
        let channel = if disk.is_some() && !force_serial {
            "disk"
        } else {
            "serial"
        };
        let state = ThreadLock::new(Some(State {
            disk: disk.map(DiskStream::new),
            serial,
            summary: TraceSummary {
                channel,
                count: 0,
                lost: 0,
            },
            started: false,
            failed: false,
            finished: false,
        }));
        let rings = (0..cpus)
            .map(|_| {
                ThreadLock::new(Ring {
                    samples: VecDeque::with_capacity(64),
                    lost: 0,
                })
            })
            .collect();
        Self {
            state,
            #[cfg(target_os = "none")]
            available: agent_base::carriers::Event::new(),
            rings,
            closed: AtomicBool::new(false),
        }
    }

    fn export_ring(&self, cpu: u32, state: &mut State) {
        let Some(ring) = self.rings.get(cpu as usize) else {
            return;
        };
        let (pending, lost) = ring.with(|r| (r.samples.len(), core::mem::take(&mut r.lost)));
        state.summary.lost = state.summary.lost.saturating_add(lost);
        for _ in 0..pending {
            let sample = ring
                .with(|r| r.samples.pop_front())
                .expect("single drain under stream lock");
            let _ = state.record(&sample.to_row(cpu));
        }
    }
}

impl State {
    fn start(&mut self) -> Result<(), TraceError> {
        if self.failed {
            return Err(TraceError::Io);
        }
        if !self.started {
            if let Some(disk) = &mut self.disk {
                disk.invalidate()?;
            }
            self.started = true;
        }
        Ok(())
    }

    fn write(&mut self, row: &Value) -> Result<(), TraceError> {
        if row
            .get("kind")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
            || row.get("time_ns").is_some_and(|v| !v.is_u64())
        {
            return Err(TraceError::InvalidRecord);
        }
        self.start()?;
        let mut bytes = serde_json::to_vec(row).map_err(|_| TraceError::InvalidRecord)?;
        bytes.push(b'\n');
        if self.summary.channel == "disk" {
            self.disk.as_mut().unwrap().append(&bytes)
        } else {
            let mut line = b"m5 record ".to_vec();
            line.extend_from_slice(&bytes);
            self.serial.write(&line).map_err(|_| TraceError::Io)
        }
    }

    fn record(&mut self, row: &Value) -> Result<(), TraceError> {
        if self.finished {
            return Err(TraceError::Finished);
        }
        let result = self.write(row);
        match result {
            Ok(()) => self.summary.count += 1,
            Err(err) => {
                self.summary.lost = self.summary.lost.saturating_add(1);
                self.failed |= err == TraceError::Io;
            }
        }
        result
    }
}

impl BenchTrace for Exporter {
    fn record(&self, row: &Value) -> Result<(), TraceError> {
        self.with_stream(|state| state.record(row))
    }

    fn reserve_samples(&self, cpu: u32, additional: usize) -> Result<(), TraceError> {
        self.rings
            .get(cpu as usize)
            .ok_or(TraceError::InvalidRecord)?
            .with(|r| {
                if self.closed.load(Ordering::Acquire) {
                    return Err(TraceError::Finished);
                }
                r.samples
                    .try_reserve_exact(additional)
                    .map_err(|_| TraceError::Full)
            })
    }

    fn record_sample(&self, cpu: u32, sample: TraceSample) -> Result<(), TraceError> {
        let Some(ring) = self.rings.get(cpu as usize) else {
            return self.with_stream(|s| {
                if s.finished {
                    return Err(TraceError::Finished);
                }
                s.summary.lost = s.summary.lost.saturating_add(1);
                Err(TraceError::InvalidRecord)
            });
        };
        ring.with(|r| {
            if self.closed.load(Ordering::Acquire) {
                return Err(TraceError::Finished);
            }
            if sample.kind.is_empty() || r.samples.len() == r.samples.capacity() {
                r.lost = r.lost.saturating_add(1);
                return Err(if sample.kind.is_empty() {
                    TraceError::InvalidRecord
                } else {
                    TraceError::Full
                });
            }
            r.samples.push_back(sample);
            Ok(())
        })
    }

    fn drain_samples(&self, cpu: u32) {
        self.with_stream(|s| {
            if !s.finished {
                self.export_ring(cpu, s);
            }
        });
    }

    fn drain_cpu(&self, source: &dyn Measurements, cpu: u32) {
        self.with_stream(|s| {
          if s.finished { return; }
          loop {
            let batch = source.drain(cpu, 64);
            s.summary.lost = s.summary.lost.saturating_add(batch.lost);
            if batch.records.is_empty() {
                break;
            }
            for r in batch.records {
                let _ = s.record(&json!({
                    "kind": r.kind, "time_ns": r.time_ns, "cpu": r.cpu, "value": r.value,
                    "object": r.object.as_ref().map(ToString::to_string), "activity": r.activity.as_ref().map(ToString::to_string), "cause": r.cause.as_ref().map(ToString::to_string)
                }));
            }
          }
        });
    }

    fn finish(&self) -> TraceSummary {
        self.with_stream(|s| {
            if !s.finished {
                self.closed.store(true, Ordering::Release);
                for cpu in 0..self.rings.len() {
                    self.export_ring(cpu as u32, s);
                }
                let publish = s.start().and_then(|()| {
                    if s.summary.channel == "disk" {
                        s.disk.as_mut().unwrap().publish()?;
                    }
                    Ok(())
                });
                if publish.is_err() && s.summary.channel == "disk" {
                    s.summary.lost = s.summary.lost.saturating_add(s.summary.count);
                    s.summary.count = 0;
                }
                s.finished = true;
            }
            s.summary
        })
    }
}

#[cfg(test)]
mod tests;
