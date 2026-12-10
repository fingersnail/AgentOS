//! Per-activity ordinary stores in an otherwise shared atomic step.
use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
use iface_object::{AtomicOperand, PAGE_SIZE};

use iface_stream::{ExecuteError, mixed::{MixedMemory, PageMarks, WordUpdate}};

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
struct Bytes {
    mask: u64,
    value: u64,
}

impl Bytes {
    fn merge(self, shared: u64) -> u64 {
        (shared & !self.mask) | self.value
    }
}

type Page = Box<[Bytes]>;

#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct MixedPages {
    pages: BTreeMap<(usize, usize), Page>,
}

fn last_byte(start: usize, width: usize) -> Result<usize, ExecuteError> {
    if !matches!(width, 1 | 8 | 16) {
        return Err(ExecuteError::InvalidView);
    }
    start
        .checked_add(width - 1)
        .ok_or(ExecuteError::InvalidView)
}

impl MixedPages {
    /// Called outside native entry, after the store's full range and permissions are checked.
    pub fn prepare_store(
        &mut self,
        buffer: usize,
        start: usize,
        width: usize,
    ) -> Result<usize, ExecuteError> {
        let end = last_byte(start, width)?;
        let count = self.pages.len();
        for page in start / PAGE_SIZE..=end / PAGE_SIZE {
            self.pages
                .entry((buffer, page))
                .or_insert_with(|| vec![Bytes::default(); PAGE_SIZE / 8].into_boxed_slice());
        }
        Ok(self.pages.len() - count)
    }

    fn overlay(&self, buffer: usize, offset: usize) -> Bytes {
        self.pages
            .get(&(buffer, offset / PAGE_SIZE))
            .map_or(Bytes::default(), |page| page[offset % PAGE_SIZE / 8])
    }
}

impl MixedMemory for MixedPages {
    /// The caller retries the same instruction on false. No byte has changed in that case.
    fn store(&mut self, buffer: usize, start: usize, src: &[u8]) -> Result<bool, ExecuteError> {
        let end = last_byte(start, src.len())?;
        if !(start / PAGE_SIZE..=end / PAGE_SIZE).all(|p| self.pages.contains_key(&(buffer, p))) {
            return Ok(false);
        }
        for (n, byte) in src.iter().enumerate() {
            let pos = start + n;
            let word =
                &mut self.pages.get_mut(&(buffer, pos / PAGE_SIZE)).unwrap()[pos % PAGE_SIZE / 8];
            let shift = (pos % 8) * 8;
            let mask = 0xff << shift;
            word.mask |= mask;
            word.value = (word.value & !mask) | (u64::from(*byte) << shift);
        }
        Ok(true)
    }

    /// Read each intersecting shared word once, even for unaligned SIMD accesses.
    fn load(
        &self,
        operand: AtomicOperand<'_>,
        buffer: usize,
        start: usize,
        out: &mut [u8],
    ) -> Result<(), ExecuteError> {
        last_byte(start, out.len())?;
        let mut done = 0;
        while done < out.len() {
            let pos = start + done;
            let within = pos % 8;
            let shared = operand.load(pos / 8).ok_or(ExecuteError::InvalidView)?;
            let bytes = self.overlay(buffer, pos).merge(shared).to_le_bytes();
            let count = (out.len() - done).min(8 - within);
            out[done..done + count].copy_from_slice(&bytes[within..within + count]);
            done += count;
        }
        Ok(())
    }

    /// Return the merged previous word and whether this instruction published a write.
    /// A compare mismatch leaves all earlier ordinary stores private.
    fn update(
        &mut self,
        word: &AtomicU64,
        buffer: usize,
        offset: usize,
        op: WordUpdate,
    ) -> (u64, bool) {
        let overlay = self.overlay(buffer, offset);
        let mut shared = word.load(SeqCst);
        loop {
            let previous = overlay.merge(shared);
            let next = match op {
                WordUpdate::Add(value) => previous.wrapping_add(value),
                WordUpdate::Swap(value) => value,
                WordUpdate::CompareExchange { expected, replacement } if expected == previous => replacement,
                WordUpdate::CompareExchange { .. } => return (previous, false),
            };
            match word.compare_exchange(shared, next, SeqCst, SeqCst) {
                Ok(_) => {
                    if overlay.mask != 0 {
                        self.pages.get_mut(&(buffer, offset / PAGE_SIZE)).unwrap()
                            [offset % PAGE_SIZE / 8] = Bytes::default();
                    }
                    return (previous, true);
                }
                Err(now) => shared = now,
            }
        }
    }

}

impl MixedPages {
    /// Publish pending bytes into the latest word, preserving concurrent changes to clean lanes.
    pub fn publish(
        &mut self,
        operands: &[AtomicOperand<'_>],
        mut written: impl FnMut(usize, usize),
    ) -> Result<(), ExecuteError> {
        // Validate every partial final page before publishing any earlier one.
        for (&(buffer, page), words) in &self.pages {
            let shared = operands
                .get(buffer)
                .and_then(|op| op.writable())
                .ok_or(ExecuteError::InvalidView)?;
            let available = shared.len().saturating_sub(page * (PAGE_SIZE / 8));
            if words
                .get(available..)
                .is_some_and(|tail| tail.iter().any(|b| b.mask != 0))
            {
                return Err(ExecuteError::InvalidView);
            }
        }
        for (&(buffer, page), words) in &self.pages {
            let shared = operands
                .get(buffer)
                .and_then(|op| op.writable())
                .ok_or(ExecuteError::InvalidView)?;
            let mut touched = false;
            for (index, bytes) in words.iter().enumerate().filter(|(_, b)| b.mask != 0) {
                let word = shared
                    .get(page * (PAGE_SIZE / 8) + index)
                    .ok_or(ExecuteError::InvalidView)?;
                let _ = word.try_update(SeqCst, SeqCst, |old| Some(bytes.merge(old)));
                touched = true;
            }
            if touched {
                written(buffer, page);
            }
        }
        self.pages.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_store_waits_for_both_pages_and_reuses_them() {
        let mut pages = MixedPages::default();
        let start = 1024 * PAGE_SIZE - 4;
        assert_eq!(pages.prepare_store(2, start, 1), Ok(1));
        assert_eq!(pages.store(2, start, &[0x55; 8]), Ok(false));
        assert_eq!(pages.overlay(2, start).mask, 0);
        assert_eq!(pages.prepare_store(2, start, 8), Ok(1));
        assert_eq!(pages.store(2, start, &[0x55; 8]), Ok(true));
        assert_eq!(pages.prepare_store(2, start, 8), Ok(0));
        assert_eq!(pages.pages.len(), 2);
        assert_eq!(pages.overlay(2, start).value, 0x5555_5555_0000_0000);
        assert_eq!(pages.overlay(2, start + 4).value, 0x5555_5555);
        assert_eq!(
            pages.prepare_store(2, usize::MAX, 16),
            Err(ExecuteError::InvalidView)
        );
    }

    #[test]
    fn sparse_atomic_pages_drain_and_reuse_the_same_allocations() {
        let length = 1usize << 30;
        let last_page = length / PAGE_SIZE - 1;
        let mut dirty = SharedWrites::default();
        dirty.prepare([length, 0].into_iter());
        let size = dirty.heap_bytes();
        let allocations = (dirty.maps[0].bits.as_ptr(), dirty.maps[0].changed.as_ptr());
        for _ in 0..3 {
            dirty.mark(0, 1);
            dirty.mark(0, last_page);
            dirty.mark(0, 1);
            assert_eq!(dirty.maps[0].changed.len(), 2);
            let mut pages = vec![];
            dirty.drain(|i, p| pages.push((i, p)));
            assert_eq!(pages, [(0, 1), (0, last_page)]);
            dirty.drain(|_, _| panic!("duplicate dirty page"));
            dirty.prepare([length, 0].into_iter());
            assert_eq!(dirty.heap_bytes(), size);
            assert_eq!(
                (dirty.maps[0].bits.as_ptr(), dirty.maps[0].changed.as_ptr()),
                allocations
            );
        }
    }

    #[test]
    fn successful_rmw_alone_consumes_the_callers_mask() {
        let shared = [AtomicU64::new(0x1000)];
        let op = AtomicOperand::new(&shared, true);
        let mut a = MixedPages::default();
        let mut b = MixedPages::default();
        for (pages, byte) in [(&mut a, 1), (&mut b, 2)] {
            pages.prepare_store(0, 0, 1).unwrap();
            assert!(pages.store(0, 0, &[byte]).unwrap());
        }
        assert_eq!(
            a.update(&shared[0], 0, 0, WordUpdate::CompareExchange { expected: 1, replacement: 3 }),
            (0x1001, false)
        );
        shared[0].fetch_add(0x100, SeqCst);
        assert_eq!(
            a.update(&shared[0], 0, 0, WordUpdate::Add(4)),
            (0x1101, true)
        );
        assert_eq!(shared[0].load(SeqCst), 0x1105);
        let mut bytes = [0; 8];
        b.load(op, 0, 0, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 0x1102);
        a.publish(&[op], |_, _| panic!("already published"))
            .unwrap();
        let mut writes = vec![];
        b.publish(&[op], |i, p| writes.push((i, p))).unwrap();
        assert_eq!(writes, [(0, 0)]);
        assert_eq!(shared[0].load(SeqCst), 0x1102);
    }
}

/// One bit per potentially written page. A nonzero bitmap word has exactly one
/// entry in `changed`; resetting a sparse window visits only these words.
#[derive(Default, Debug, Eq, PartialEq)]
struct Bitmap {
    bits: Vec<u64>,
    changed: Vec<usize>,
}

impl Clone for Bitmap {
    fn clone(&self) -> Self {
        let mut changed = Vec::with_capacity(self.bits.len());
        changed.extend_from_slice(&self.changed);
        Self {
            bits: self.bits.clone(),
            changed,
        }
    }
}

#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct SharedWrites {
    maps: Vec<Bitmap>,
}

impl SharedWrites {
    pub fn prepare(&mut self, lengths: impl ExactSizeIterator<Item = usize>) {
        self.maps.resize_with(lengths.len(), Bitmap::default);
        for (map, bytes) in self.maps.iter_mut().zip(lengths) {
            debug_assert!(map.changed.is_empty());
            let words = bytes.div_ceil(PAGE_SIZE).div_ceil(64);
            map.bits.resize(words, 0);
            if map.changed.capacity() < words {
                map.changed.reserve_exact(words);
            }
        }
    }

    pub fn drain(&mut self, mut visit: impl FnMut(usize, usize)) {
        for (buffer, map) in self.maps.iter_mut().enumerate() {
            for index in map.changed.drain(..) {
                let mut bits = core::mem::take(&mut map.bits[index]);
                while bits != 0 {
                    visit(buffer, index * 64 + bits.trailing_zeros() as usize);
                    bits &= bits - 1;
                }
            }
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.maps.capacity() * size_of::<Bitmap>()
            + self
                .maps
                .iter()
                .map(|m| {
                    m.bits.capacity() * size_of::<u64>() + m.changed.capacity() * size_of::<usize>()
                })
                .sum::<usize>()
    }
}

impl PageMarks for SharedWrites {
    fn contains_page(&self, buffer: usize, page: usize) -> bool {
        self.maps
            .get(buffer)
            .is_some_and(|m| page / 64 < m.bits.len())
    }

    fn mark(&mut self, buffer: usize, page: usize) {
        let map = &mut self.maps[buffer];
        let index = page / 64;
        if map.bits[index] == 0 {
            debug_assert!(map.changed.len() < map.changed.capacity());
            map.changed.push(index);
        }
        map.bits[index] |= 1 << (page % 64);
    }
}
