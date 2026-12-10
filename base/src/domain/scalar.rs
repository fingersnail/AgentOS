use iface_domain::{FINISH, ScalarGuard};

const LIMIT: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Call {
    pub number: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Guard {
    pub address: usize,
    pub expected: u64,
    pub width: usize,
}

/// Fixed supervisor-stack data for the current CPU's LSTAR entry. A zero
/// call count disables the entire table, including after a failed replacement.
#[repr(C)]
#[derive(Default)]
pub(super) struct Table {
    pub call_count: usize,
    pub guard_count: usize,
    pub calls: [Call; LIMIT],
    pub guards: [Guard; LIMIT],
}

impl Table {
    pub fn install(
        &mut self,
        calls: &[(u64, u64)],
        guards: &[ScalarGuard<'_>],
        alias: impl Fn(usize) -> Option<usize>,
    ) {
        self.call_count = 0;
        if calls.is_empty() || calls.len() > LIMIT || guards.len() > LIMIT {
            return;
        }
        for (i, &(number, value)) in calls.iter().enumerate() {
            if number == FINISH || self.calls[..i].iter().any(|c| c.number == number) {
                return;
            }
            self.calls[i] = Call { number, value };
        }
        for (out, guard) in self.guards.iter_mut().zip(guards) {
            let (word, expected, width) = match *guard {
                ScalarGuard::U64(word, expected) => (word.as_ptr().addr(), expected, 8),
                ScalarGuard::I32(word, expected) => {
                    (word.as_ptr().addr(), u64::from(expected as u32), 4)
                }
            };
            let Some(address) = alias(word) else { return };
            *out = Guard {
                address,
                expected,
                width,
            };
        }
        self.guard_count = guards.len();
        self.call_count = calls.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

    #[test]
    fn authorization_is_replaced_and_rechecked_against_live_words() {
        let pending = AtomicU64::new(0);
        let group = AtomicI32::new(i32::MIN);
        let guards = [
            ScalarGuard::U64(&pending, 0),
            ScalarGuard::I32(&group, i32::MIN),
        ];
        let mut t = Table::default();
        t.install(&[(39, 17), (186, 23)], &guards, Some);
        // Read the same ABI fields as the LSTAR stub, on host addresses.
        let reply = |table: &Table, number| {
            let call = table.calls[..table.call_count]
                .iter()
                .find(|c| c.number == number)?;
            for guard in &table.guards[..table.guard_count] {
                let observed = match guard.width {
                    4 => u64::from(group.load(Ordering::Acquire) as u32),
                    8 => pending.load(Ordering::Acquire),
                    _ => unreachable!(),
                };
                if observed != guard.expected {
                    return None;
                }
            }
            Some(call.value)
        };
        assert_eq!(t.guards[0].address, pending.as_ptr().addr());
        assert_eq!(t.guards[1].address, group.as_ptr().addr());
        assert_eq!(reply(&t, 39), Some(17));
        assert_eq!(reply(&t, 186), Some(23));
        assert_eq!(reply(&t, 38), None);
        pending.store(1 << 50, Ordering::Release);
        assert_eq!(reply(&t, 39), None);
        pending.store(0, Ordering::Release);
        group.store(-1, Ordering::Release);
        assert_eq!(reply(&t, 39), None);
        t.install(&[(39, 24)], &[], Some);
        assert_eq!(reply(&t, 39), Some(24));
        t.install(&[], &[], Some);
        assert_eq!(reply(&t, 39), None);
    }

    #[test]
    fn invalid_grant_discards_all_entries_including_previous_run() {
        let pending = AtomicU64::new(0);
        let guard = ScalarGuard::U64(&pending, 0);
        let mut table = Table::default();
        for calls in [&[(1, 0), (1, 1)][..], &[(FINISH, 9)], &[(1, 0); LIMIT + 1]] {
            table.install(&[(7, 0)], &[], Some);
            table.install(calls, &[], Some);
            assert_eq!(table.call_count, 0);
        }
        table.install(&[(0, 0)], &[guard; LIMIT + 1], Some);
        assert_eq!(table.call_count, 0);
        table.install(&[(0, 0)], &[guard], |_| None);
        assert_eq!(table.call_count, 0);
    }
}
