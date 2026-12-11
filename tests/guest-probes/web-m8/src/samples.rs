//! Record the measurement CPU with each observed value. Export only after
//! every field has its full set of samples.
use agent_assembly::Registry;
use alloc::{string::String, sync::Arc, vec::Vec};
use iface_block::ScratchDisk;
use probe_sample_frame::{self as framing, Tail};
use iface_platform::BootConfig;
use iface_serial::SerialDevice;

pub fn count(r: &Registry) -> usize {
    r.require::<Arc<dyn BootConfig>>()
        .get("M8_SAMPLES")
        .unwrap()
        .parse()
        .unwrap()
}

pub fn nonce(r: &Registry) -> [u8; 16] {
    framing::nonce(r.require::<Arc<dyn BootConfig>>().get("M8_NONCE").unwrap())
}

pub struct Frame<'a> {
    r: &'a Registry,
    frame: framing::Frame,
}

/// The sampler timestamps all four endpoints on the guest clock. The host verifies the
/// rounded per-boot mean from the complete records immediately following it.
pub fn gateway(r: &Registry, calls: &[[u64; 4]]) {
    assert!((1..=1_000_000).contains(&calls.len()));
    let count = calls.len() as u128;
    let mut total = 0u128;
    for &[admitted, sent, first_byte, taken] in calls {
        assert!(0 < admitted && admitted <= sent && sent <= first_byte && first_byte <= taken);
        total += u128::from(sent - admitted) + u128::from(taken - first_byte);
    }
    let mut frame = Frame::new(r, 1, 1);
    frame.push(
        0,
        r.require::<fn() -> u32>()(),
        ((total + count / 2) / count) as u64,
    );
    frame.write(&[], Tail::Gateway(calls));
}

impl<'a> Frame<'a> {
    pub fn new(r: &'a Registry, fields: usize, count: usize) -> Self {
        Self {
            r,
            frame: framing::Frame::new(nonce(r), fields, count),
        }
    }

    pub fn push(&mut self, field: usize, cpu: u32, value: u64) {
        assert!(cpu < 8);
        self.frame.push(field, cpu, value);
    }

    pub fn finish(self) {
        self.write(&[], Tail::None);
    }

    pub(super) fn finish_chunks(self, turns: &[(u64, u64, Vec<u64>)]) {
        self.write(&[], Tail::Chunks(turns));
    }

    pub fn finish_missing(self, missing: &[usize]) {
        self.write(missing, Tail::None);
    }

    fn write(self, missing: &[usize], tail: Tail<'_>) {
        let disk = &self.r.require::<ScratchDisk>().0;
        let sector = disk.block_size();
        let bytes = self.frame.finish(sector, missing, tail);
        assert!(bytes.len() / sector <= disk.block_count() as usize);
        for (i, chunk) in bytes.chunks(sector * 128).enumerate() {
            disk.write_blocks((i * 128) as u64, chunk).unwrap();
        }
        let name = self.r.require::<String>();
        let nonce = self
            .r
            .require::<Arc<dyn BootConfig>>()
            .get("M8_NONCE")
            .unwrap();
        self.r
            .require::<Arc<dyn SerialDevice>>()
            .write(framing::completion(nonce, name).as_bytes())
            .unwrap();
    }
}
