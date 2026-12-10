use super::Event;
use crate::{apic::LocalCpu, sync::IrqSpinLock};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_platform::{Clock, Locked};

static ENABLED: AtomicBool = AtomicBool::new(false);
static IDS: AtomicU64 = AtomicU64::new(1);
static DATA: IrqSpinLock<(Vec<[u64; 4]>, u64)> =
    crate::sync::irq_lock!((Vec::new(), 0), crate::virtio::handle_irq);

pub(crate) fn start() {
    DATA.with(|state| state.0 = Vec::with_capacity(512 * 1024));
    ENABLED.store(true, Ordering::Release);
}

pub fn stamp() -> u64 {
    if ENABLED.load(Ordering::Relaxed) {
        LocalCpu.now_ns()
    } else {
        0
    }
}

pub fn begin(device: u16, op: u32) -> u64 {
    let ns = stamp();
    if ns == 0 {
        return 0;
    }
    let id = IDS.fetch_add(1, Ordering::Relaxed);
    record(ns, device, Event::Begin, id, op.into());
    id
}

pub fn record(ns: u64, device: u16, event: Event, a: u64, b: u64) {
    if ns == 0 {
        return;
    }
    let tag = u64::from(crate::smp::current()) << 24 | u64::from(device) << 8 | event as u64;
    DATA.with(|(rows, lost)| {
        if rows.len() == rows.capacity() {
            *lost += 1;
        } else {
            rows.push([ns, tag, a, b]);
        }
    });
}

pub(crate) fn export() {
    if !ENABLED.swap(false, Ordering::AcqRel) {
        return;
    }
    let (rows, lost) = DATA.with(core::mem::take);
    let header = [
        u64::from_le_bytes(*b"BLKLOG01"),
        rows.len() as u64,
        lost,
        32,
    ];
    for words in [core::slice::from_ref(&header), &rows] {
        crate::machine::debug_words(0xe9, words);
    }
}
