//! Count measurement-provider locks on the executing CPU inside audited windows.
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

#[repr(align(64))]
struct Row {
    windows: AtomicU32,
    count: AtomicU64,
}

static ROWS: [Row; crate::MAX_ALLOCATION_CPUS] = [const {
    Row {
        windows: AtomicU32::new(0),
        count: AtomicU64::new(0),
    }
}; crate::MAX_ALLOCATION_CPUS];

/// The caller stays on this CPU throughout the measured section.
pub struct Window(u32);

impl Window {
    pub fn open(cpu: u32) -> Self {
        ROWS[cpu as usize].windows.fetch_add(1, Relaxed);
        Self(cpu)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        ROWS[self.0 as usize].windows.fetch_sub(1, Relaxed);
    }
}

pub fn count(cpu: u32) -> u64 {
    ROWS[cpu as usize].count.load(Relaxed)
}

#[inline]
pub fn acquiring(cpu: u32) {
    let row = &ROWS[cpu as usize];
    if row.windows.load(Relaxed) != 0 {
        row.count.fetch_add(1, Relaxed);
    }
}
