use core::sync::atomic::{AtomicU8, Ordering};

const QUEUED: u8 = 1;
const READY: u8 = 2;

#[derive(Default)]
pub(super) struct PollState(AtomicU8);

impl PollState {
    /// Exactly one caller dispatches the carrier. Admissions and completed
    /// writes mark readiness even when that carrier is already polling.
    pub fn reserve(&self, ready: bool) -> bool {
        let flags = if ready { QUEUED | READY } else { QUEUED };
        self.0.fetch_or(flags, Ordering::AcqRel) & QUEUED == 0
    }

    pub fn begin(&self) {
        self.0.fetch_and(!READY, Ordering::AcqRel);
    }

    /// Release ownership and take any notification that raced with the poll.
    pub fn release(&self) -> bool {
        self.0.swap(0, Ordering::AcqRel) & READY != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_at_handoff_requests_one_more_poll() {
        let state = PollState::default();
        assert!(state.reserve(true));
        state.begin();
        // Both completions arrive after the final empty poll, before release.
        assert!(!state.reserve(true));
        assert!(!state.reserve(true));
        assert!(state.release());
        assert!(state.reserve(false));
        state.begin();
        // A timer tick alone needs no second carrier.
        assert!(!state.reserve(false));
        assert!(!state.release());
        assert!(state.reserve(true));
        state.begin();
        assert!(!state.release());
    }
}
