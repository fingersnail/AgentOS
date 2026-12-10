#![no_std]
#![forbid(unsafe_code)]

//! Block-addressed I/O for the swap and scratch devices.
extern crate alloc;
use alloc::sync::Arc;
use core::num::NonZeroUsize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockError {
    Bounds,
    Alignment,
    ReadOnly,
    NotReady,
    Io,
}

/// One aligned write starting at a logical block on the same device.
#[derive(Clone, Copy)]
pub struct BlockWrite<'a> {
    pub first: u64,
    pub bytes: &'a [u8],
}

/// One aligned read with its own destination in a scatter-read call.
pub struct BlockRead<'a> {
    pub first: u64,
    pub bytes: &'a mut [u8],
}

pub trait BlockDevice: Send + Sync {
    fn block_size(&self) -> usize;
    fn block_count(&self) -> u64;
    /// The buffer length is an integral number of blocks.
    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError>;
    /// Each destination receives the blocks starting at its own sector.
    fn read_batch(
        &self,
        reads: &mut [BlockRead<'_>],
        _depth: NonZeroUsize,
    ) -> Result<(), BlockError> {
        for read in reads {
            self.read_blocks(read.first, read.bytes)?;
        }
        Ok(())
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError>;
    /// Submit a group of ordinary writes. On success all are ready for readback.
    /// Overlapping entries are applied in order. Earlier writes can be visible on error.
    fn write_batch(&self, writes: &[BlockWrite<'_>]) -> Result<(), BlockError> {
        for write in writes {
            self.write_blocks(write.first, write.bytes)?;
        }
        Ok(())
    }
}

/// Independent scratch device for measurements and raw I/O scenarios.
pub struct ScratchDisk(pub Arc<dyn BlockDevice>);

/// Optional read-only medium containing the Linux tool catalog and its file pages.
pub struct ToolVolume(pub Arc<dyn BlockDevice>);

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    extern crate std;
    use std::sync::Mutex;

    struct Medium(Mutex<Vec<u8>>);

    impl BlockDevice for Medium {
        fn block_size(&self) -> usize {
            1
        }
        fn block_count(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
        fn read_blocks(&self, first: u64, out: &mut [u8]) -> Result<(), BlockError> {
            let bytes = self.0.lock().unwrap();
            let tail = bytes.get(first as usize..).ok_or(BlockError::Bounds)?;
            out.copy_from_slice(tail.get(..out.len()).ok_or(BlockError::Bounds)?);
            Ok(())
        }
        fn write_blocks(&self, first: u64, input: &[u8]) -> Result<(), BlockError> {
            let mut bytes = self.0.lock().unwrap();
            let tail = bytes.get_mut(first as usize..).ok_or(BlockError::Bounds)?;
            tail.get_mut(..input.len())
                .ok_or(BlockError::Bounds)?
                .copy_from_slice(input);
            Ok(())
        }
    }

    #[test]
    fn ordinary_batch_preserves_overlap_order_and_reports_write_errors() {
        let disk = Medium(Mutex::new(alloc::vec![0; 16]));
        disk.write_batch(&[
            BlockWrite {
                first: 3,
                bytes: &[1, 2, 3],
            },
            BlockWrite {
                first: 4,
                bytes: &[9],
            },
        ])
        .unwrap();
        disk.write_batch(&[]).unwrap();
        let mut bytes = [0; 3];
        disk.read_blocks(3, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 9, 3]);
        assert_eq!(
            disk.write_batch(&[BlockWrite {
                first: 16,
                bytes: &[2]
            }]),
            Err(BlockError::Bounds)
        );
    }
}
