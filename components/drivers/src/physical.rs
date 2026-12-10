//! Explicit raw media roles prevent the ESP or a host data disk becoming
//! swap/scratch merely because firmware enumerated it first.
use agent_assembly::Registry;
use agent_base::storage::{self, Disk};
use alloc::sync::Arc;
use iface_block::{BlockDevice, BlockError, ScratchDisk, ToolVolume};
use iface_platform::BootConfig;

struct Medium {
    disk: &'static Disk,
    read_only: bool,
}
impl Medium {
    fn bounds(&self, first: u64, n: usize) -> Result<(), BlockError> {
        if n % self.block_size() != 0 {
            return Err(BlockError::Alignment);
        }
        if first
            .checked_add((n / self.block_size()) as u64)
            .is_none_or(|end| end > self.block_count())
        {
            return Err(BlockError::Bounds);
        }
        Ok(())
    }
}
impl BlockDevice for Medium {
    fn block_count(&self) -> u64 {
        self.disk.block_count
    }
    fn block_size(&self) -> usize {
        self.disk.block_size
    }
    fn read_blocks(&self, first: u64, data: &mut [u8]) -> Result<(), BlockError> {
        self.bounds(first, data.len())?;
        self.disk
            .read(first, data)
            .then_some(())
            .ok_or(BlockError::Io)
    }
    fn write_blocks(&self, first: u64, data: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        self.bounds(first, data.len())?;
        (self.disk.write(first, data) && self.disk.flush())
            .then_some(())
            .ok_or(BlockError::Io)
    }
}
pub(super) fn install(r: &mut Registry) {
    let config = r.require::<Arc<dyn BootConfig>>();
    let mut chosen = [None; 3];
    for (i, key) in ["PHYSICAL_VOLUME", "PHYSICAL_SCRATCH", "PHYSICAL_TOOLS"]
        .into_iter()
        .enumerate()
    {
        if let Some(s) = config.get(key) {
            let index: usize = s.parse().expect("physical disk ordinal");
            assert!(
                !chosen[..i].contains(&Some(index)),
                "duplicate physical disk role"
            );
            assert!(
                index < storage::disks().len(),
                "physical disk ordinal absent"
            );
            chosen[i] = Some(index);
        }
    }
    for (role, index) in chosen.into_iter().enumerate() {
        let Some(index) = index else { continue };
        let device: Arc<dyn BlockDevice> = Arc::new(Medium {
            disk: &storage::disks()[index],
            read_only: role == 2,
        });
        match role {
            0 => {
                assert!(r.get::<Arc<dyn BlockDevice>>().is_none());
                r.provide(device);
            }
            1 => {
                assert!(r.get::<ScratchDisk>().is_none());
                r.provide(ScratchDisk(device));
            }
            _ => {
                assert!(r.get::<ToolVolume>().is_none());
                r.provide(ToolVolume(device));
            }
        }
    }
}
