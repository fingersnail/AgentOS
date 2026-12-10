use iface_block::{BlockDevice, BlockError};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface};
use iface_measure::{Batch, Measurements, Record};
use iface_platform::{Clock, Entropy, Locked, PlatformError};
use std::ops::Range;
use std::{vec, vec::Vec};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct HostLock<T>(Mutex<T>);

impl<T> HostLock<T> {
    pub fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
}

impl<T> Locked<T> for HostLock<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

#[derive(Default)]
pub struct Host {
    ids: AtomicU64,
    time: AtomicU64,
}

impl Entropy for Host {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        for chunk in bytes.chunks_mut(8) {
            let value = self.ids.fetch_add(1, Ordering::Relaxed) + 1;
            chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

impl Clock for Host {
    fn now_ns(&self) -> u64 {
        self.time.fetch_add(1, Ordering::Relaxed)
    }
}

impl KernelInterface for Host {
    fn invoke(&self, _: &CallContext, _: Call) -> Result<CallOutcome, CallError> {
        Err(CallError::UnknownInterface)
    }
}

// These mechanism tests run with measurement collection disabled.
impl Measurements for Host {
    fn enable(&self, enabled: bool) {
        assert!(!enabled);
    }
    fn record(&self, _: Record) {}
    fn drain(&self, _: u32, _: usize) -> Batch {
        Batch {
            records: vec![],
            lost: 0,
        }
    }
}

const BLOCK_SIZE: usize = 512;
const BLOCK_COUNT: usize = 1024;
pub struct RamDisk(Mutex<Vec<u8>>);

impl RamDisk {
    pub fn new() -> Self {
        Self(Mutex::new(vec![0; BLOCK_SIZE * BLOCK_COUNT]))
    }

    fn range(first: u64, len: usize) -> Result<Range<usize>, BlockError> {
        if !len.is_multiple_of(BLOCK_SIZE) {
            return Err(BlockError::Alignment);
        }
        let first = usize::try_from(first).map_err(|_| BlockError::Bounds)?;
        let start = first.checked_mul(BLOCK_SIZE).ok_or(BlockError::Bounds)?;
        let end = start.checked_add(len).ok_or(BlockError::Bounds)?;
        if end > BLOCK_COUNT * BLOCK_SIZE {
            return Err(BlockError::Bounds);
        }
        Ok(start..end)
    }
}

impl BlockDevice for RamDisk {
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }
    fn block_count(&self) -> u64 {
        BLOCK_COUNT as u64
    }
    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        let range = Self::range(first, dst.len())?;
        dst.copy_from_slice(&self.0.lock().unwrap()[range]);
        Ok(())
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        let range = Self::range(first, src.len())?;
        self.0.lock().unwrap()[range].copy_from_slice(src);
        Ok(())
    }
}
