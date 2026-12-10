//! Per-CPU nesting and deferred carrier switches.
use core::sync::atomic::{
    AtomicU8, AtomicU32,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
    compiler_fence,
};

const NONE: u8 = 0;
const DEFERRED: u8 = 1;
const IPI_POSTED: u8 = 2;

#[repr(align(64))]
pub(super) struct LocalPreemption {
    depth: AtomicU32,
    pending: AtomicU8,
}

impl LocalPreemption {
    pub(super) const fn new() -> Self {
        Self {
            depth: AtomicU32::new(0),
            pending: AtomicU8::new(NONE),
        }
    }

    pub(super) fn depth(&self) -> u32 {
        self.depth.load(Acquire)
    }

    // Only this CPU changes its nesting depth. An interrupt may itself take
    // nested guards, but releases them before returning. A carrier can be
    // switched away between the load and store only at depth zero, and resumes
    // on the same CPU at depth zero. The IRQ's pending request lives separately.
    #[inline]
    pub(super) fn enter(&self) {
        self.depth.store(self.depth.load(Relaxed) + 1, Relaxed);
        compiler_fence(SeqCst);
    }

    /// True if the outermost unlock must send the deferred self-IPI.
    #[inline]
    pub(super) fn leave(&self) -> bool {
        let remaining = self.depth.load(Relaxed) - 1;
        self.depth.store(remaining, Release);
        // An IRQ can admit the switch between lowering depth and posting the IPI.
        remaining == 0
            && self.pending.load(Relaxed) == DEFERRED
            && self
                .pending
                .compare_exchange(DEFERRED, IPI_POSTED, Relaxed, Relaxed)
                .is_ok()
    }

    /// Called by the local interrupt handler with switching pinned. A wake
    /// arriving in a new critical section consumes the previous doorbell.
    pub(super) fn defer(&self, delivered_wake: bool) -> bool {
        match self.pending.load(Relaxed) {
            NONE => (),
            IPI_POSTED if delivered_wake => (),
            _ => return false,
        }
        self.pending.store(DEFERRED, Relaxed);
        true
    }

    /// Called with interrupts masked and depth zero when a switch is admitted.
    pub(super) fn resume(&self) -> bool {
        if self.pending.load(Relaxed) == NONE {
            return false;
        }
        self.pending.store(NONE, Relaxed);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_unlock_and_interrupted_doorbell() {
        let local = LocalPreemption::new();
        local.enter();
        local.enter();
        assert!(local.defer(false));
        assert!(!local.defer(false));
        assert!(!local.leave());
        assert_eq!(local.depth(), 1);
        assert!(local.leave());
        assert_eq!(local.depth(), 0);

        local.enter();
        assert!(!local.defer(false)); // the original wake is still posted
        assert!(local.defer(true)); // it arrived while this new guard was held
        assert!(local.leave());
        assert!(local.resume());
        assert!(!local.resume());

        local.enter();
        assert!(!local.leave());
    }
}
