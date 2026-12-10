pub(crate) const PAGE: usize = 4096;

pub(crate) struct Frames<const WORDS: usize> {
    free: [u64; WORDS],
    available: usize,
    cursor: usize,
    limit: usize,
    // A complete search found no run of this many pages. Taking pages can
    // only shorten existing runs. Returning pages can join adjacent runs.
    missing_run: usize,
    // These verified zero pages are also free in the bitmap. Ordinary extent
    // allocation can consume them without fragmenting a contiguous request.
    clean: [usize; 32],
    clean_len: usize,
}

impl<const WORDS: usize> Frames<WORDS> {
    pub(crate) const fn empty() -> Self {
        Self {
            free: [0; WORDS],
            available: 0,
            cursor: 0,
            limit: 0,
            missing_run: usize::MAX,
            clean: [0; 32],
            clean_len: 0,
        }
    }

    pub(crate) fn free_pages(&self) -> usize {
        self.available
    }

    pub(crate) fn take_heap_extent(&mut self, required: usize, batch: usize, reserve: usize) -> Option<(usize, usize)> {
        let available = self.free_pages().saturating_sub(reserve);
        if required > available || required == 0 {
            return None;
        }
        let preferred = batch.max(required);
        if preferred <= available && preferred > required && let Some(at) = self.take(preferred) {
            return Some((at, preferred));
        }
        self.take(required).map(|at| (at, required))
    }

    pub(crate) fn largest_free_pages(&self) -> usize {
        let mut largest = 0;
        let mut run = 0;
        for page in 0..self.limit {
            if self.free[page / 64] & (1 << (page % 64)) != 0 {
                run += 1;
                largest = largest.max(run);
            } else {
                run = 0;
            }
        }
        largest
    }

    pub(crate) fn physical_end(&self) -> usize {
        self.free
            .iter()
            .rposition(|word| *word != 0)
            .map_or(0, |w| {
                (w * 64 + 64 - self.free[w].leading_zeros() as usize) * PAGE
            })
    }

    /// Only whole available pages can be allocated. Any reserved byte removes
    /// its whole page. Arithmetic is clipped to the direct map before rounding.
    pub(crate) fn mark(&mut self, base: u64, length: u64, available: bool) {
        let limit = (WORDS * 64 * PAGE) as u64;
        let start = base.min(limit) as usize;
        let end = base.saturating_add(length).min(limit) as usize;
        if start == end {
            return;
        }
        let (first, last) = if available {
            (start.div_ceil(PAGE), end / PAGE)
        } else {
            (start / PAGE, end.div_ceil(PAGE))
        };
        if first >= last {
            return;
        }
        if available {
            self.limit = self.limit.max(last);
        }
        if !available && self.clean_len != 0 {
            let mut n = 0;
            for i in 0..self.clean_len {
                let at = self.clean[i];
                if !(first..last).contains(&(at / PAGE)) {
                    self.clean[n] = at;
                    n += 1;
                }
            }
            self.clean_len = n;
        }
        let before = self.available;
        for w in first / 64..=(last - 1) / 64 {
            let lo = first.saturating_sub(w * 64);
            let hi = (last - w * 64).min(64);
            let mask = (u64::MAX << lo) & (u64::MAX >> (64 - hi));
            if available {
                self.available += (!self.free[w] & mask).count_ones() as usize;
                self.free[w] |= mask;
            } else {
                self.available -= (self.free[w] & mask).count_ones() as usize;
                self.free[w] &= !mask;
            }
        }
        if available && self.available > before {
            self.missing_run = usize::MAX;
        }
        #[cfg(target_os = "none")]
        crate::memory::FREE_PAGES.store(self.available, core::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn release_zeroed(&mut self, at: usize) {
        self.mark(at as u64, PAGE as u64, true);
        if self.clean_len < self.clean.len() {
            self.clean[self.clean_len] = at;
            self.clean_len += 1;
        }
    }

    pub(crate) fn take_zeroed(&mut self) -> Option<usize> {
        self.clean_len = self.clean_len.checked_sub(1)?;
        let at = self.clean[self.clean_len];
        self.mark(at as u64, PAGE as u64, false);
        Some(at)
    }

    pub(crate) fn take(&mut self, count: usize) -> Option<usize> {
        #[cfg(target_os = "none")]
        let _sample = crate::profile::enter(crate::profile::Service::Frames);
        if count == 0 || count > self.available || count >= self.missing_run {
            return None;
        }
        let start = self.find_run(self.cursor, self.limit, count).or_else(|| {
            // Include the tail of a physically contiguous run across the cursor;
            // the end of physical memory never joins page zero.
            self.find_run(0, self.limit.min(self.cursor + count - 1), count)
        });
        let Some(start) = start else {
            self.missing_run = count;
            return None;
        };
        self.cursor = (start + count) % self.limit;
        self.mark((start * PAGE) as u64, (count * PAGE) as u64, false);
        Some(start * PAGE)
    }

    pub(crate) fn take_in(&mut self, start: usize, end: usize, count: usize) -> Option<usize> {
        if count == 0 || count > self.available || count >= self.missing_run {
            return None;
        }
        let first = self.find_run(start.div_ceil(PAGE), self.limit.min(end / PAGE), count)?;
        self.mark((first * PAGE) as u64, (count * PAGE) as u64, false);
        Some(first * PAGE)
    }

    fn find_run(&self, first: usize, end: usize, count: usize) -> Option<usize> {
        if end.saturating_sub(first) < count {
            return None;
        }
        let mut run = 0;
        for index in first / 64..end.div_ceil(64) {
            let lo = first.saturating_sub(index * 64);
            let hi = (end - index * 64).min(64);
            let mut word = self.free[index] >> lo;
            let mut bit = lo;
            while bit < hi {
                if word & 1 == 0 {
                    run = 0;
                    let skip = (word.trailing_zeros() as usize).min(hi - bit);
                    word = word.checked_shr(skip as u32).unwrap_or(0);
                    bit += skip;
                } else {
                    let ones = (word.trailing_ones() as usize).min(hi - bit);
                    if run + ones >= count {
                        return Some(index * 64 + bit - run);
                    }
                    bit += ones;
                    run += ones;
                    word = word.checked_shr(ones as u32).unwrap_or(0);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_extent_misses_expire_only_when_new_pages_are_freed() {
        let mut f = Frames::<4>::empty();
        for i in (2..254).step_by(2) {
            f.mark((i * PAGE) as u64, PAGE as u64, true);
        }
        // A failed restricted search says nothing about the rest of memory.
        assert_eq!(f.take_in(0, 2 * PAGE, 1), None);
        assert_eq!(f.take(1), Some(2 * PAGE));
        assert_eq!(f.take(4), None);
        assert_eq!(f.take(3), None);
        assert_eq!(f.missing_run, 3);
        f.mark((6 * PAGE) as u64, PAGE as u64, true);
        for _ in 0..128 {
            assert_eq!(f.take_heap_extent(4, 8, 0), None);
        }
        assert_eq!(f.take(1), Some(4 * PAGE));
        assert_eq!(f.missing_run, 3);
        // Join two isolated pages across the word boundary.
        f.release_zeroed(63 * PAGE);
        assert_eq!(f.take(3), Some(62 * PAGE));
        assert_eq!(f.take_zeroed(), None);
    }

    #[test]
    fn ordinary_extent_and_dirty_return_invalidate_zero_certificate() {
        let mut f = Frames::<1>::empty();
        f.mark(PAGE as u64, (3 * PAGE) as u64, true);
        assert_eq!(f.take(3), Some(PAGE));
        for at in [PAGE, 2 * PAGE, 3 * PAGE] {
            f.release_zeroed(at);
        }
        assert_eq!(f.take_zeroed(), Some(3 * PAGE));
        assert_eq!(f.take(2), Some(PAGE));
        f.mark(PAGE as u64, (2 * PAGE) as u64, true);
        assert_eq!(f.take_zeroed(), None);
        assert_eq!(f.free_pages(), 2);
    }
    #[test]
    fn usable_rounds_in_reserved_rounds_out_and_run_crosses_words() {
        let mut f = Frames::<2>::empty();
        f.mark(1, u64::MAX, true);
        f.mark((60 * PAGE + 1) as u64, 1, false);
        assert_eq!((f.free_pages(), f.physical_end()), (126, 128 * PAGE));
        assert_eq!(f.largest_free_pages(), 67);
        assert_eq!(f.take(64), Some(61 * PAGE));
        assert_eq!(f.take(60), None);
        assert_eq!(f.take(59), Some(PAGE));
        assert_eq!(f.free_pages(), 3);
    }
}

#[cfg(test)]
mod heap_headroom_tests {
    use super::*;

    #[test]
    fn user_growth_leaves_reap_capacity_available_to_kernel_allocations() {
        let mut pool = Frames::<2>::empty();
        pool.mark(PAGE as u64, (24 * PAGE) as u64, true);
        assert_eq!(pool.take_heap_extent(2, 8, 12).unwrap().1, 8);
        assert_eq!(pool.take_heap_extent(3, 8, 12).unwrap().1, 3);
        assert!(pool.take_heap_extent(2, 8, 12).is_none());
        assert_eq!(pool.free_pages(), 13);
        assert_eq!(pool.take_heap_extent(13, 8, 0).unwrap().1, 13);
        assert_eq!(pool.free_pages(), 0);
    }
}
