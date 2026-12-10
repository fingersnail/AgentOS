use agent_base::sync::ThreadLock;
use alloc::vec::Vec;
use iface_block::{BlockDevice, BlockError};
use iface_platform::Locked;

/// In-memory block device for unit tests only. Production boots use the
/// supplied device solely as a reclaimable swap area.
pub(crate) struct Ram(pub(crate) ThreadLock<Vec<u8>>);

impl Ram {
    fn span(&self, first: u64, len: usize) -> Result<core::ops::Range<usize>, BlockError> {
        if !len.is_multiple_of(self.block_size()) {
            return Err(BlockError::Alignment);
        }
        let end = first
            .checked_add((len / self.block_size()) as u64)
            .ok_or(BlockError::Bounds)?;
        if end > self.block_count() {
            return Err(BlockError::Bounds);
        }
        Ok(first as usize * self.block_size()..end as usize * self.block_size())
    }
}

impl BlockDevice for Ram {
    fn block_size(&self) -> usize {
        128
    }

    fn block_count(&self) -> u64 {
        131072
    }

    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        let range = self.span(first, dst.len())?;
        self.0.with(|data| {
            dst.fill(0);
            if range.start < data.len() {
                let available = &data[range.start..range.end.min(data.len())];
                dst[..available.len()].copy_from_slice(available);
            }
        });
        Ok(())
    }

    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        let range = self.span(first, src.len())?;
        self.0.with(|data| {
            if data.len() < range.end {
                data.resize(range.end, 0);
            }
            data[range].copy_from_slice(src);
        });
        Ok(())
    }
}
