#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;
use alloc::{format, sync::Arc, vec::Vec};
use iface_block::ScratchDisk;
use probe_sample_frame::{self as m8, Frame, Tail};
use iface_object::ObjectId;
use iface_platform::BootConfig;
use iface_serial::SerialDevice;

mod calls;
mod claim;
mod context;
mod events;
mod queue;
mod semantic;
mod steps;
mod storage;
pub use calls::install_call_observer;
pub use events::{EventLockCounts, unobserved};
pub use storage::StorageTraffic;

/// The original workload keys are accepted when replaying an existing boot file.
pub fn sample_nonce(config: &dyn BootConfig) -> Option<&str> {
    config.get("probe.samples.nonce").or_else(|| config.get("M8_NONCE"))
}

pub fn install(r: &mut Registry) {
    r.scenario("m8-agent-call", calls::run);
    r.scenario("m8-unobserved-event", |r| {
        let meter = r.require::<iface_measure::AllocationMeter>();
        unobserved(r, |cpu| meter.snapshot().per_cpu()[cpu as usize].allocations);
    });
    r.scenario("m8-claim", claim::run);
    r.scenario("m8-event-wake", events::wake);
    r.scenario("m8-event-queue", queue::run);
    r.scenario("m8-context", context::run);
    r.scenario("m8-step", steps::run);
    r.scenario("m8-cached-object", storage::cached_object);
    r.scenario("m8-matcher", semantic::matcher);
    r.scenario("m8-organizer", semantic::organizer);
}

fn object(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

// One preallocated ring for the scenario thread. Export only after the window.
struct Samples<'a, const F: usize> {
    registry: &'a Registry,
    nonce: &'a str,
    count: usize,
    cpu: fn() -> u32,
    rows: Vec<(u32, [u64; F])>,
}

impl<'a, const F: usize> Samples<'a, F> {
    fn new(r: &'a Registry) -> Self {
        let cfg = r.require::<Arc<dyn BootConfig>>();
        let count = cfg.get("probe.samples.count").or_else(|| cfg.get("M8_SAMPLES")).unwrap().parse().unwrap();
        Self {
            registry: r,
            nonce: sample_nonce(cfg.as_ref()).unwrap(),
            count,
            cpu: *r.require(),
            rows: Vec::with_capacity(count),
        }
    }

    fn push(&mut self, values: [u64; F]) {
        self.push_on((self.cpu)(), values);
    }

    fn push_on(&mut self, cpu: u32, values: [u64; F]) {
        assert!(self.rows.len() < self.count);
        self.rows.push((cpu, values));
    }

    fn finish(self, name: &str) {
        let disk = &self.registry.require::<ScratchDisk>().0;
        let sector = disk.block_size();
        let mut frame = Frame::new(m8::nonce(self.nonce), F, self.rows.len());
        for (cpu, values) in self.rows {
            for (field, value) in values.into_iter().enumerate() {
                frame.push(field, cpu, value);
            }
        }
        let bytes = frame.finish(sector, &[], Tail::None);
        assert!(bytes.len() / sector <= disk.block_count() as usize);
        for (i, chunk) in bytes.chunks(sector * 16).enumerate() {
            disk.write_blocks((i * 16) as u64, chunk).unwrap();
        }
        self.registry
            .require::<Arc<dyn SerialDevice>>()
            .write(m8::completion(self.nonce, name).as_bytes())
            .unwrap();
    }
}
