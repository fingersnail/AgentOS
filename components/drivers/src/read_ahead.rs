//! Sequential reads on the immutable virtio tool volume share one DMA-sized window.
use crate::block_requests::{CHUNK, SECTOR};
use agent_base::sync::ThreadLock;
use alloc::{sync::Arc, vec::Vec};
use core::num::NonZeroUsize;
use iface_block::{BlockDevice, BlockError, BlockRead, BlockWrite};
use iface_platform::Locked;

struct Window {
    first: u64,
    next: Option<u64>,
    // The reader doing I/O owns the buffer until completion. Other callers
    // can issue demand reads immediately, including from this same range.
    bytes: Option<Vec<u8>>,
}

enum Read {
    Hit,
    Demand,
    Ahead(Vec<u8>),
}

pub(super) struct ReadAhead {
    disk: Arc<dyn BlockDevice>,
    window: ThreadLock<Window>,
}

impl ReadAhead {
    pub(super) fn new(disk: Arc<dyn BlockDevice>) -> Self {
        Self {
            disk,
            window: ThreadLock::new(Window {
                first: 0,
                next: None,
                bytes: Some(Vec::new()),
            }),
        }
    }
}

impl BlockDevice for ReadAhead {
    fn block_size(&self) -> usize {
        self.disk.block_size()
    }

    fn block_count(&self) -> u64 {
        self.disk.block_count()
    }

    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        let remaining = self.block_count().saturating_sub(first);
        let sectors = (dst.len() / SECTOR) as u64;
        if sectors == 0
            || !dst.len().is_multiple_of(SECTOR)
            || dst.len() >= CHUNK
            || sectors > remaining
        {
            return self.disk.read_blocks(first, dst);
        }
        let read = self.window.with(|window| {
            let sequential = window.next.replace(first + sectors) == Some(first);
            if let Some(bytes) = &window.bytes
                && let Some(offset) = first.checked_sub(window.first)
                && offset < (CHUNK / SECTOR) as u64
            {
                let start = offset as usize * SECTOR;
                if let Some(data) = bytes.get(start..start + dst.len()) {
                    dst.copy_from_slice(data);
                    return Read::Hit;
                }
            }
            if sequential
                && remaining > sectors
                && let Some(bytes) = window.bytes.take()
            {
                return Read::Ahead(bytes);
            }
            Read::Demand
        });
        let mut bytes = match read {
            Read::Hit => return Ok(()),
            Read::Demand => return self.disk.read_blocks(first, dst),
            Read::Ahead(bytes) => bytes,
        };
        let length = remaining.min((CHUNK / SECTOR) as u64) as usize * SECTOR;
        bytes.clear();
        if bytes.try_reserve_exact(length).is_ok() {
            bytes.resize(length, 0);
            if self.disk.read_blocks(first, &mut bytes).is_err() {
                bytes.clear();
            }
        }
        let filled = !bytes.is_empty();
        if filled {
            dst.copy_from_slice(&bytes[..dst.len()]);
        }
        self.window.with(|window| {
            window.first = first;
            window.bytes = Some(bytes);
        });
        if filled {
            Ok(())
        } else {
            // A speculative sector can be unreadable even when every sector
            // in the caller's range is good. Return the exact demand result.
            self.disk.read_blocks(first, dst)
        }
    }

    fn read_batch(
        &self,
        reads: &mut [BlockRead<'_>],
        depth: NonZeroUsize,
    ) -> Result<(), BlockError> {
        self.disk.read_batch(reads, depth)
    }

    fn write_blocks(&self, first: u64, bytes: &[u8]) -> Result<(), BlockError> {
        self.disk.write_blocks(first, bytes)
    }

    fn write_batch(&self, writes: &[BlockWrite<'_>]) -> Result<(), BlockError> {
        self.disk.write_batch(writes)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use alloc::vec;
    use std::sync::Mutex;

    struct Volume {
        count: u64,
        bad_sector: Option<u64>,
        requests: Mutex<Vec<(u64, u64)>>,
    }

    impl BlockDevice for Volume {
        fn block_size(&self) -> usize {
            SECTOR
        }
        fn block_count(&self) -> u64 {
            self.count
        }
        fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
            if !dst.len().is_multiple_of(SECTOR) {
                return Err(BlockError::Alignment);
            }
            let n = (dst.len() / SECTOR) as u64;
            let end = first
                .checked_add(n)
                .filter(|&end| end <= self.count)
                .ok_or(BlockError::Bounds)?;
            self.requests.lock().unwrap().push((first, n));
            if self.bad_sector.is_some_and(|s| (first..end).contains(&s)) {
                dst.fill(0xff);
                return Err(BlockError::Io);
            }
            for (sector, data) in (first..end).zip(dst.chunks_mut(SECTOR)) {
                data.fill(sector as u8);
            }
            Ok(())
        }
        fn write_blocks(&self, _: u64, _: &[u8]) -> Result<(), BlockError> {
            Err(BlockError::ReadOnly)
        }
    }

    #[test]
    fn sequential_reads_share_immutable_bytes_and_stop_at_end_of_volume() {
        let disk = Arc::new(Volume {
            count: 20,
            bad_sector: None,
            requests: Mutex::default(),
        });
        let volume = ReadAhead::new(disk.clone());
        let mut page = [0; SECTOR * 4];
        for first in [6, 10, 14, 16, 12, 1] {
            volume.read_blocks(first, &mut page).unwrap();
            for (i, data) in page.chunks(SECTOR).enumerate() {
                assert!(data.iter().all(|b| *b == first as u8 + i as u8));
            }
        }
        assert_eq!(*disk.requests.lock().unwrap(), [(6, 4), (10, 10), (1, 4)]);
        assert_eq!(
            volume.read_blocks(u64::MAX, &mut page),
            Err(BlockError::Bounds)
        );
        assert_eq!(
            volume.read_blocks(1, &mut page[..3]),
            Err(BlockError::Alignment)
        );
        assert_eq!(volume.read_blocks(20, &mut []), Ok(()));
        assert_eq!(volume.write_blocks(0, &page), Err(BlockError::ReadOnly));
    }

    #[test]
    fn failing_speculative_tail_preserves_demand_results() {
        let disk = Arc::new(Volume {
            count: 512,
            bad_sector: Some(6),
            requests: Mutex::default(),
        });
        let volume = ReadAhead::new(disk.clone());
        let mut buf = [0; SECTOR];
        for block in [3, 4, 5] {
            volume.read_blocks(block, &mut buf).unwrap();
            assert_eq!(buf, [block as u8; SECTOR]);
        }
        assert_eq!(volume.read_blocks(6, &mut buf), Err(BlockError::Io));
        volume.read_blocks(8, &mut buf).unwrap();
        assert_eq!(buf, [8; SECTOR]);
        assert_eq!(
            *disk.requests.lock().unwrap(),
            vec![
                (3, 1),
                (4, 128),
                (4, 1),
                (5, 128),
                (5, 1),
                (6, 128),
                (6, 1),
                (8, 1)
            ]
        );
    }
}
