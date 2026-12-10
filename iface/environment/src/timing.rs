//! Guest-clock spans for environment and program-stream execution phases.
//! When `AGENT_STREAM_TIMING` is set at compile time, [`scope`] reads the
//! supplied clock on entry and again when the span is dropped. [`drain`]
//! returns the phase name, start timestamp, and end timestamp from the ring.
//! With timing disabled, each span skips both clock reads and the ring write.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub const ENABLED: bool = option_env!("AGENT_STREAM_TIMING").is_some();

macro_rules! phases {
    ($($name:ident),+) => {
        #[derive(Clone, Copy)]
        #[repr(usize)]
        pub enum Phase { $($name),+ }
        pub const NAMES: &[&str] = &[$(stringify!($name)),+];
    };
}

phases!(
    Table,
    Reconcile,
    CreateObject,
    UpdateObject,
    ProviderWrite,
    EventDelivery,
    Signal,
    Dispatch,
    Measurement,
    BindFrame,
    Enter,
    Boundary,
    ActivityRead,
    Attach,
    ProgramRead,
    Snapshot,
    CommitAndDeliver,
    CallSetup,
    Return,
    Wait,
    Pin,
    BorrowBytes,
    PinnedCompute,
    Generate,
    Graph,
    ProviderCreate,
    InspectRetainedBlocks,
    ReceiveMissingEvent,
    RunRepairHandler,
    SlotRead
);

struct Slot {
    sequence: AtomicUsize,
    phase: AtomicUsize,
    begin: AtomicU64,
    end: AtomicU64,
}

const CAPACITY: usize = 4096;
static NEXT: AtomicUsize = AtomicUsize::new(0);
static SLOTS: [Slot; CAPACITY] = [const {
    Slot {
        sequence: AtomicUsize::new(0),
        phase: AtomicUsize::new(0),
        begin: AtomicU64::new(0),
        end: AtomicU64::new(0),
    }
}; CAPACITY];

pub struct Span<F: Fn() -> u64> {
    clock: F,
    phase: Phase,
    begin: u64,
}

#[inline(always)]
pub fn scope<F: Fn() -> u64>(phase: Phase, clock: F) -> Span<F> {
    let begin = if ENABLED { clock() } else { 0 };
    Span {
        clock,
        phase,
        begin,
    }
}

impl<F: Fn() -> u64> Drop for Span<F> {
    #[inline(always)]
    fn drop(&mut self) {
        if ENABLED {
            let end = (self.clock)();
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let slot = &SLOTS[sequence % CAPACITY];
            slot.phase.store(self.phase as usize, Ordering::Relaxed);
            slot.begin.store(self.begin, Ordering::Relaxed);
            slot.end.store(end, Ordering::Relaxed);
            slot.sequence.store(sequence + 1, Ordering::Release);
        }
    }
}

pub fn cursor() -> usize {
    NEXT.load(Ordering::Acquire)
}

/// Diagnostic scenarios read between iterations. An unfinished publication
/// on the other vCPU is picked up by the next drain. Overwrite invalidates
/// the observation instead of silently charging lost spans to another phase.
pub fn drain(cursor: &mut usize) -> Vec<(&'static str, u64, u64)> {
    let end = self::cursor();
    assert!(end - *cursor <= CAPACITY, "phase trace overflow");
    let mut spans = Vec::with_capacity(end - *cursor);
    while *cursor < end {
        let slot = &SLOTS[*cursor % CAPACITY];
        if slot.sequence.load(Ordering::Acquire) != *cursor + 1 {
            break;
        }
        let phase = slot.phase.load(Ordering::Relaxed);
        spans.push((
            NAMES[phase],
            slot.begin.load(Ordering::Relaxed),
            slot.end.load(Ordering::Relaxed),
        ));
        assert_eq!(slot.sequence.load(Ordering::Acquire), *cursor + 1);
        *cursor += 1;
    }
    spans
}
