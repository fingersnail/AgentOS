//! Optional trace-build recorder. Subject IDs join work across carriers and
//! model requests. Normal carrier flushes batch the serial writes.
use agent_assembly::Registry;
#[cfg(target_os = "none")]
use agent_base::carriers::yield_now as wait_for_export;
use agent_base::sync::ThreadLock;
use alloc::{string::String, sync::Arc, vec::Vec};
#[cfg(not(target_os = "none"))]
use core::hint::spin_loop as wait_for_export;
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use iface_block::{BlockDevice, ScratchDisk};
use iface_object::{CommitProbe, ObjectId, TurnProbe};
use iface_platform::{BootConfig, BootFiles, Clock, CpuId, Locked};
use iface_serial::SerialDevice;

struct Sample {
    phase: &'static str,
    id: u128,
    related: u128,
    begin: u64,
    end: u64,
    value: u64,
    cpu: CpuId,
}
pub(super) struct Recorder {
    clock: Arc<dyn Clock>,
    cpu: fn() -> CpuId,
    serial: Arc<dyn SerialDevice>,
    scratch: Option<TraceDisk>,
    detail: bool,
    samples: ThreadLock<Vec<Sample>>,
    wake_capture: Option<WakeCapture>,
    replaying: AtomicBool,
    lost: AtomicU64,
    physical: [AtomicU64; 3],
    logical: [AtomicU64; 3],
}

// Each boot has one timing window. Reserve all deferred storage at install.
// An overflow row goes straight to serial, never through a probed block device.
struct WakeCapture {
    window: ThreadLock<Window>,
    overflow_exported: AtomicU64,
    drained: AtomicBool,
}

struct Window {
    rows: Option<Vec<Sample>>,
    recorded: usize,
}

enum Route {
    Buffered,
    Synchronous(Sample),
    Live(Sample),
}

impl Window {
    fn route(&mut self, row: Sample, active: bool) -> Route {
        let Some(rows) = self.rows.as_mut().filter(|_| active) else {
            return Route::Live(row);
        };
        self.recorded += 1;
        if rows.len() == rows.capacity() {
            return Route::Synchronous(row);
        }
        rows.push(row);
        Route::Buffered
    }
}

impl WakeCapture {
    fn new(capacity: usize) -> Self {
        Self {
            window: ThreadLock::new(Window {
                rows: Some(Vec::with_capacity(capacity)),
                recorded: 0,
            }),
            overflow_exported: AtomicU64::new(0),
            drained: AtomicBool::new(false),
        }
    }
}

// A diagnostic runner can provide a fresh, labelled scratch volume. Component
// rows then use block I/O, while the serial markers retain their causal order
// relative to the worker and the replay's volume samples.
struct TraceDisk {
    device: Arc<dyn BlockDevice>,
    next_sector: AtomicU64,
}

impl TraceDisk {
    fn open(registry: &Registry) -> Option<Self> {
        if registry
            .get::<Arc<dyn BootConfig>>()?
            .get("TURN_TRACE_SCRATCH")
            != Some("1")
        {
            return None;
        }
        let device = registry.require::<ScratchDisk>().0.clone();
        let mut label = alloc::vec![0; device.block_size()];
        device
            .read_blocks(0, &mut label)
            .expect("trace scratch header");
        assert!(
            label.starts_with(b"agent-turn-trace-v1\n"),
            "unlabelled trace disk"
        );
        Some(Self {
            device,
            next_sector: AtomicU64::new(1),
        })
    }

    fn write(&self, block: String) -> String {
        let size = self.device.block_size();
        let length = block.len();
        let sectors = length.div_ceil(size);
        let capacity = self.device.block_count();
        let Ok(first) = self
            .next_sector
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(sectors as u64).filter(|&end| end <= capacity)
            })
        else {
            return block;
        };
        let mut bytes = block.into_bytes();
        bytes.resize(sectors * size, 0);
        if self.device.write_blocks(first, &bytes).is_err() {
            // A failed request may already have written some sectors. Leave
            // its reservation alone and publish the intact rows on serial.
            bytes.truncate(length);
            return String::from_utf8(bytes).expect("original trace string");
        }
        alloc::format!("agent.trace-block {} {length}\n", first * size as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::ram::Ram;
    use iface_block::BlockError;

    struct Scratch(Ram);

    impl BlockDevice for Scratch {
        fn block_size(&self) -> usize {
            self.0.block_size()
        }
        fn block_count(&self) -> u64 {
            3
        }
        fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
            self.0.read_blocks(first, dst)
        }
        fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
            self.0.write_blocks(first, src)?;
            if first == 1 {
                Err(BlockError::Io)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn wake_window_retains_original_rows_and_routes_overflow_to_serial() {
        let row = |value| Sample {
            phase: "schedule",
            id: 1,
            related: 2,
            begin: 3,
            end: 4,
            value,
            cpu: 5,
        };
        let mut window = Window {
            rows: Some(Vec::with_capacity(2)),
            recorded: 0,
        };
        assert!(matches!(window.route(row(0), false), Route::Live(_)));
        assert!(matches!(window.route(row(1), true), Route::Buffered));
        assert!(matches!(window.route(row(2), true), Route::Buffered));
        assert!(matches!(window.route(row(3), true), Route::Synchronous(r) if r.value == 3));
        let rows = window.rows.take().unwrap();
        assert_eq!((rows[0].value, rows[1].value, window.recorded), (1, 2, 3));
        assert!(matches!(window.route(row(4), true), Route::Live(_)));
        assert_eq!(window.recorded, 3);
    }

    #[test]
    fn scratch_reports_only_successful_writes_and_preserves_inline_rows() {
        let disk = TraceDisk {
            device: Arc::new(Scratch(Ram(agent_base::sync::ThreadLock::new(Vec::new())))),
            next_sector: AtomicU64::new(1),
        };
        let rows = "agent.turn first\nagent.turn second\n";
        assert_eq!(disk.write(rows.into()), rows);
        let next = "agent.turn next\n";
        assert_eq!(disk.write(next.into()), "agent.trace-block 256 16\n");
        let mut stored = [0; 128];
        disk.device.read_blocks(2, &mut stored).unwrap();
        assert_eq!(&stored[..next.len()], next.as_bytes());
        assert_eq!(disk.write(rows.into()), rows);
    }
}

impl Recorder {
    fn push(&self, row: Sample) -> Option<usize> {
        let row = if let Some(capture) = &self.wake_capture {
            match capture
                .window
                .with(|w| w.route(row, agent_base::timing::active()))
            {
                Route::Buffered => return None,
                Route::Synchronous(row) => {
                    self.write_rows(core::slice::from_ref(&row), None);
                    capture.overflow_exported.fetch_add(1, Ordering::Release);
                    return None;
                }
                Route::Live(row) => row,
            }
        } else {
            row
        };
        // Leaf timings can arrive in bursts between two carrier flushes.
        // Grow on demand while keeping both diagnostic modes bounded.
        let limit = if self.detail { 131_072 } else { 16_384 };
        self.samples.with(|rows| {
            if rows.len() < limit {
                rows.push(row);
            } else {
                self.lost.fetch_add(1, Ordering::Relaxed);
            }
            Some(rows.len())
        })
    }

    fn flush(&self) {
        if let Some(capture) = &self.wake_capture {
            if agent_base::timing::active() {
                return;
            }
            self.drain_capture(capture);
        }
        let rows = self.samples.with(core::mem::take);
        self.write_rows(&rows, self.scratch.as_ref());
    }

    // The wake fixture emits an explicit finish span after closing the timing
    // window. If a worker is already draining, the fixture waits for its export.
    fn drain_capture(&self, capture: &WakeCapture) {
        if capture.drained.load(Ordering::Acquire) {
            return;
        }
        let (recorded, rows) = capture.window.with(|w| {
            if w.recorded == 0 || agent_base::timing::active() {
                return (0, None);
            }
            (w.recorded, w.rows.take())
        });
        if recorded == 0 {
            return;
        }
        if let Some(rows) = rows {
            let fallback = recorded - rows.len();
            let buffered = self.write_rows(&rows, self.scratch.as_ref());
            // A producer reserves its overflow row under the window lock and
            // releases that lock before printing. Include every such producer.
            while capture.overflow_exported.load(Ordering::Acquire) < fallback as u64 {
                wait_for_export();
            }
            let exported = buffered + capture.overflow_exported.load(Ordering::Acquire) as usize;
            assert_eq!(recorded, exported);
            let receipt = alloc::format!(
                "d52 value turn_capture_recorded {recorded}\nd52 value turn_capture_exported {exported}\nd52 value turn_capture_fallback {fallback}\n"
            );
            self.serial.write(receipt.as_bytes()).unwrap();
            capture.drained.store(true, Ordering::Release);
        } else {
            while !capture.drained.load(Ordering::Acquire) {
                wait_for_export();
            }
        }
    }

    fn write_rows(&self, rows: &[Sample], scratch: Option<&TraceDisk>) -> usize {
        let mut exported = 0;
        for chunk in rows.chunks(64) {
            let mut block = String::new();
            for r in chunk {
                writeln!(
                    block,
                    "agent.turn {} {:x} {:x} {} {} {} {}",
                    r.phase, r.id, r.related, r.begin, r.end, r.value, r.cpu
                )
                .unwrap();
            }
            if let Some(disk) = scratch {
                block = disk.write(block);
            }
            self.serial.write(block.as_bytes()).unwrap();
            exported += chunk.len();
        }
        exported
    }
}
impl CommitProbe for Recorder {
    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }
    fn record(&self, phase: &'static str, begin: u64, units: u64) {
        // Only leaf work and lock acquisition are charged. The host joins
        // nested spans to the mutation on this carrier before adding costs.
        if matches!(
            phase,
            "encode"
                | "page_hash"
                | "seal_hash"
                | "index"
                | "row"
                | "manifest_bytes"
                | "dirty_pages"
                | "lease_conflict"
                | "lease_wait"
                | "store_wait"
                | "registry_wait"
                | "notify"
        ) {
            self.push(Sample {
                phase,
                id: 0,
                related: 0,
                begin,
                end: self.clock.now_ns(),
                value: units,
                cpu: (self.cpu)(),
            });
        }
    }
    fn commit_timing(&self) -> bool {
        self.detail && self.replaying.load(Ordering::Relaxed)
    }
    fn turns(&self) -> Option<&dyn TurnProbe> {
        Some(self)
    }
}
impl TurnProbe for Recorder {
    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }
    fn span(
        &self,
        phase: &'static str,
        subject: &ObjectId,
        related: Option<&ObjectId>,
        begin: u64,
        end: u64,
        value: u64,
    ) {
        // Keep optimistic object-version conflicts in the structural Q1
        // timing artifact. The normal turn recorder batches these spans as
        // `m4 demo` rows, which the gateway timing collector intentionally
        // does not retain.
        if phase == "object_version_conflict" {
            let row = serde_json::json!({
                "kind": "object-version-conflict",
                "object": subject,
                "expected": begin,
                "actual": end,
            });
            let mut line = alloc::format!("terminal-timing {}\n", row);
            self.serial.write(line.as_bytes()).unwrap();
            line.clear();
            return;
        }
        if matches!(phase, "publish" | "inbox") && subject.kind != "q1.event" {
            return;
        }
        // Emit the five-segment recording for comparisons using this probe set and transport.
        if !self.detail
            && matches!(
                phase,
                "mutation"
                    | "timer"
                    | "timer_ready"
                    | "timer_dispatch"
                    | "carrier_entry"
                    | "ready_carrier_entry"
            )
        {
            return;
        }
        if self.detail && phase == "publish" {
            self.replaying.store(true, Ordering::Relaxed);
        }
        if phase == "mutation" && !self.replaying.load(Ordering::Relaxed) {
            return;
        }
        let sample = Sample {
            phase,
            id: subject.random,
            related: related.map_or(0, |r| r.random),
            begin,
            end,
            value,
            cpu: (self.cpu)(),
        };
        let Some(count) = self.push(sample) else {
            return;
        };
        if matches!(phase, "finish" | "suspend") || (phase == "owner" && count >= 256) {
            self.flush();
        }
    }
    fn allocation(&self, class: &'static str, physical: u64, logical: u64) {
        let i = match class {
            "blob" => 0,
            "row" => 1,
            _ => 2,
        };
        self.physical[i].fetch_add(physical, Ordering::Relaxed);
        self.logical[i].fetch_add(logical, Ordering::Relaxed);
    }
    fn volume_sample(&self, allocated: u64) {
        self.flush();
        let mut out = alloc::format!("agent.volume {allocated}");
        for counters in [&self.physical, &self.logical] {
            for v in counters {
                write!(out, " {}", v.load(Ordering::Relaxed)).unwrap();
            }
        }
        writeln!(out, " {}", self.lost.load(Ordering::Relaxed)).unwrap();
        // Timestamp immediately before serial handoff to align guest spans
        // with the optional host-side vCPU scheduler sampler.
        if self.detail {
            writeln!(out, "agent.clock {}", self.clock.now_ns()).unwrap();
        }
        self.serial.write(out.as_bytes()).unwrap();
    }
}
pub(super) fn install(
    registry: &Registry,
    clock: &Arc<dyn Clock>,
    cpu: fn() -> CpuId,
    serial: &Arc<dyn SerialDevice>,
) -> Option<Arc<Recorder>> {
    let files = registry.get::<Arc<dyn BootFiles>>()?;
    let options = files.get("q1-trace.json")?;
    // Replay plans also use this filename. Only the wake fixture supplies
    // this small options object, so large replay inputs need no second parse.
    let defer = options.len() <= 128
        && serde_json::from_slice::<serde_json::Value>(options)
            .ok()
            .is_some_and(|v| v.get("defer_turn_output").and_then(|v| v.as_bool()) == Some(true));
    Some(Arc::new(Recorder {
        clock: clock.clone(),
        cpu,
        serial: serial.clone(),
        scratch: TraceDisk::open(registry),
        detail: registry
            .get::<Arc<dyn BootConfig>>()
            .is_some_and(|cfg| cfg.get("TURN_PROFILE_COSTS") == Some("1")),
        samples: ThreadLock::new(Vec::new()),
        wake_capture: defer.then(|| WakeCapture::new(4096)),
        replaying: AtomicBool::new(false),
        lost: AtomicU64::new(0),
        physical: Default::default(),
        logical: Default::default(),
    }))
}
