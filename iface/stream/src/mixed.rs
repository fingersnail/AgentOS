//! Borrowed memory operations available at a verified mixed native entry.
use core::sync::atomic::AtomicU64;
use iface_object::AtomicOperand;

use crate::ExecuteError;

#[derive(Clone, Copy)]
pub enum WordUpdate {
    Add(u64),
    Swap(u64),
    CompareExchange { expected: u64, replacement: u64 },
}

/// These operations run inside native entry without allocating or taking locks.
pub trait MixedMemory {
    fn load(
        &self, operand: AtomicOperand<'_>, buffer: usize, start: usize, out: &mut [u8],
    ) -> Result<(), ExecuteError>;
    /// False requests preparation outside entry. The store has had no effect.
    fn store(&mut self, buffer: usize, start: usize, src: &[u8]) -> Result<bool, ExecuteError>;
    /// Merge pending bytes in the same atomic operation. A compare mismatch
    /// leaves them private. Return the previous value and whether a write occurred.
    fn update(&mut self, word: &AtomicU64, buffer: usize, offset: usize, op: WordUpdate) -> (u64, bool);
}

/// Page marks are reserved by the caller before native entry.
pub trait PageMarks {
    fn contains_page(&self, buffer: usize, page: usize) -> bool;
    fn mark(&mut self, buffer: usize, page: usize);
}

/// Optional diagnostic timestamps from the store leaf, in host-independent guest TSC ticks.
#[derive(Default)]
pub struct RetryTicks {
    pub retry: bool,
    pub stopped: u64,
    pub resumed: u64,
}

pub struct MixedAccess<'a, 'words> {
    pub operands: &'a [AtomicOperand<'words>],
    pub views: &'a [crate::View],
    pub pages: &'a mut dyn MixedMemory,
    pub written: &'a mut dyn PageMarks,
    pub timing: Option<&'a mut RetryTicks>,
    pub missing: Option<(usize, usize, usize)>,
}
