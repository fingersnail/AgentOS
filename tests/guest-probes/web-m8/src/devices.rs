use agent_assembly::Registry;
use alloc::{format, sync::Arc};
use iface_measure::{BlockDeviceCounts, BlockIoMeter, MAX_BLOCK_DEVICES};
use iface_serial::SerialDevice;

pub struct Window([BlockDeviceCounts; MAX_BLOCK_DEVICES]);

#[derive(Debug)]
pub struct Traffic {
    pub reads: u64,
    pub writes: u64,
    pub waits: u64,
}

impl Window {
    pub fn start(r: &Registry) -> Self {
        Self(
            r.require::<BlockIoMeter>()
                .snapshot()
                .map(|d| d.expect("missing M8 block device")),
        )
    }

    pub fn end(self, r: &Registry, scope: &str) -> [Traffic; MAX_BLOCK_DEVICES] {
        let end = Self::start(r);
        let traffic = core::array::from_fn(|i| {
            let (a, b) = (self.0[i], end.0[i]);
            Traffic {
                reads: b.reads.submissions - a.reads.submissions,
                writes: b.writes.submissions - a.writes.submissions,
                waits: (b.reads.waits - a.reads.waits) + (b.writes.waits - a.writes.waits),
            }
        });
        r.require::<Arc<dyn SerialDevice>>()
            .write(
                format!(
                    "m8 block-window {scope} before={:?} after={:?}\n",
                    self.0, end.0
                )
                .as_bytes(),
            )
            .unwrap();
        traffic
    }
}
