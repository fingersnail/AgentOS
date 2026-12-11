use agent_assembly::Registry;
use agent_base::{apic, machine, smp};
use alloc::{sync::Arc, vec};
use iface_block::ScratchDisk;
use probe_sample_frame::{completion, nonce as decode_nonce, Frame, Tail};
use iface_platform::BootConfig;

pub struct Clock {
    overhead: u64,
}

impl Clock {
    pub fn calibrate() -> Self {
        // Subtract the minimum cost of the same two ordered reads, without a
        // payload. Host preemption between the reads must not inflate this cost.
        let overhead = (0..128)
            .map(|_| {
                let begin = apic::tsc();
                apic::tsc() - begin
            })
            .min()
            .unwrap();
        Self { overhead }
    }

    pub fn measure(&self, f: impl FnOnce()) -> u64 {
        let start = apic::tsc();
        f();
        self.elapsed(start, apic::tsc())
    }

    pub fn elapsed(&self, start: u64, end: u64) -> u64 {
        let ticks = end.saturating_sub(start).saturating_sub(self.overhead);
        apic::cycles_ns(ticks)
    }
}

/// The boot carrier stays on its CPU. Reserve its whole recording before
/// entering the workload and encode and write the scratch disk after it exits.
pub fn collect<const F: usize>(r: &Registry, mut observe: impl FnMut() -> [u64; F]) {
    record(r, |rows| {
        for row in rows {
            *row = observe();
        }
    });
}

pub fn record<const F: usize>(r: &Registry, measure: impl FnOnce(&mut [[u64; F]])) {
    record_on(r, smp::current(), measure)
}

pub fn record_on<const F: usize>(r: &Registry, cpu: u32, measure: impl FnOnce(&mut [[u64; F]])) {
    let config = r.require::<Arc<dyn BootConfig>>();
    let nonce = config.get("M8_NONCE").expect("M8_NONCE");
    let count: usize = config
        .get("M8_SAMPLES")
        .expect("M8_SAMPLES")
        .parse()
        .unwrap();
    assert!(count > 0 && count <= 1_000_000 / F && nonce.len() == 32 && nonce.is_ascii());
    let mut rows = vec![[0; F]; count];
    measure(&mut rows);
    let disk = &r.require::<ScratchDisk>().0;
    let mut frame = Frame::new(decode_nonce(nonce), F, count);
    for row in rows {
        for (field, value) in row.into_iter().enumerate() {
            frame.push(field, cpu, value);
        }
    }
    let bytes = frame.finish(disk.block_size(), &[], Tail::None);
    disk.write_blocks(0, &bytes).expect("M8 scratch write");
    let name = r.require::<alloc::string::String>();
    machine::print(format_args!("{}", completion(nonce, name)));
}
