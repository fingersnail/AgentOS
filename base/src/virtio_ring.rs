pub(super) fn crossed(event: u16, old: u16, new: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

/// Completion affinity is a locality hint, independent of the ring kick.
/// Require a sustained run of empty-to-busy transitions on one CPU before
/// paying for a masked MSI-X table update (five MMIO writes and two reads).
#[derive(Default)]
pub(super) struct BlockAffinity {
    last: u32,
    streak: u8,
}

impl BlockAffinity {
    const MIN_RUN: u8 = 8;

    pub(super) fn observe(&mut self, cpu: u32) -> bool {
        if self.last != cpu {
            self.last = cpu;
            self.streak = 0;
        }
        self.streak = self.streak.saturating_add(1);
        // Keep checking the actual destination after the threshold. Notifications
        // are sent outside the queue lock and can arrive in a different order.
        self.streak >= Self::MIN_RUN
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockAffinity, crossed};

    #[test]
    fn block_affinity_ignores_interleaved_bursts_and_follows_a_stable_owner() {
        let mut affinity = BlockAffinity::default();
        for i in 0..1024 {
            assert!(!affinity.observe(i % 4));
        }
        for cpu in [0, 2, 0] {
            for _ in 1..BlockAffinity::MIN_RUN {
                assert!(!affinity.observe(cpu));
            }
            for _ in 0..512 {
                assert!(affinity.observe(cpu));
            }
        }
    }

    #[test]
    fn notification_threshold_including_wrap() {
        assert!(crossed(0, 0, 1));
        assert!(!crossed(1, 0, 1));
        assert!(crossed(u16::MAX, u16::MAX - 1, 1));
        assert!(crossed(0, u16::MAX - 1, 1));
        assert!(!crossed(1, u16::MAX - 1, 1));
        assert!(!crossed(4, 5, 5));
    }
}
