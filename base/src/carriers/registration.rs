use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

#[inline]
pub(super) fn publish(waiters: &AtomicU32, advance: impl FnOnce() -> u64) -> (u64, u32) {
    // Clear only registrations preceding this advance. A waiter registering
    // in between can still park on the old generation. Include it in this
    // wake, while preserving any registrations already on the new generation.
    let earlier = waiters.swap(0, SeqCst);
    let generation = advance();
    (generation, earlier | waiters.load(SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU64;

    #[test]
    fn registration_across_publication_reaches_the_next_wake() {
        let waiters = AtomicU32::new(1);
        let generation = AtomicU64::new(0);
        let advance = || generation.fetch_add(1, SeqCst) + 1;
        let first = publish(&waiters, || {
            waiters.fetch_or(2, SeqCst);
            let next = advance();
            // The first CPU consumed the event and registered again, and a
            // third CPU joined it, before the original publisher returned.
            waiters.fetch_or(1 | 4, SeqCst);
            next
        });
        assert_eq!((first.0, first.1 & 3), (1, 3));
        let second = publish(&waiters, advance);
        assert_eq!((second.0, second.1 & 5), (2, 5));
        assert_eq!(publish(&waiters, advance), (3, 0));
    }
}
