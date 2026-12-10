use crate::sync::ThreadLock;
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_platform::Locked;

/// Concurrent allocation failures may share a completed cache drain.
pub(crate) struct ReclaimPass {
    completed: AtomicUsize,
    lock: ThreadLock<()>,
}

impl ReclaimPass {
    pub(crate) const fn new() -> Self {
        Self {
            completed: AtomicUsize::new(0),
            lock: ThreadLock::new(()),
        }
    }

    pub(crate) fn run(&self, drain: impl FnOnce()) {
        self.run_after(self.completed.load(Ordering::Acquire), drain);
    }

    fn run_after(&self, observed: usize, drain: impl FnOnce()) {
        self.lock.with(|_| {
            if self.completed.load(Ordering::Relaxed) == observed {
                drain();
                self.completed
                    .store(observed.wrapping_add(1), Ordering::Release);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn failed_allocations_share_one_finished_pass_and_a_later_failure_can_drain_again() {
        let pass = ReclaimPass::new();
        let observed = pass.completed.load(Ordering::Relaxed);
        let start = Barrier::new(8);
        let drained = AtomicUsize::new(0);
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    start.wait();
                    pass.run_after(observed, || {
                        drained.fetch_add(1, Ordering::Relaxed);
                    });
                    assert_eq!(drained.load(Ordering::Relaxed), 1);
                });
            }
        });
        pass.run(|| {
            drained.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(drained.load(Ordering::Relaxed), 2);
    }
}
