use core::{
    alloc::Layout,
    mem::{align_of, size_of},
    ptr,
};

#[repr(C)]
struct Node {
    len: usize,
    next: *mut Node,
}

// A free extent stores its list header in its first bytes. All sizes and bases
// are multiples of UNIT, so even the smallest alignment gap fits a header.
pub(crate) const UNIT: usize = size_of::<Node>();
pub(crate) struct FreeList {
    head: *mut Node,
    // A live free extent from the last insertion, under the same depot lock.
    last_return: *mut Node,
    // An exhausted search also rules out larger, more strictly aligned requests.
    failed_fit: Option<(usize, usize)>,
    // A full trim removed every free extent containing a page of this alignment.
    trimmed_page: Option<usize>,
    pub(crate) allocated: usize,
    pub(crate) reserved: usize,
}

unsafe impl Send for FreeList {}

impl FreeList {
    pub(crate) const fn empty() -> Self {
        Self {
            head: ptr::null_mut(),
            last_return: ptr::null_mut(),
            failed_fit: None,
            trimmed_page: None,
            allocated: 0,
            reserved: 0,
        }
    }

    pub(crate) fn size(layout: Layout) -> Option<usize> {
        layout.size().max(1).checked_next_multiple_of(UNIT)
    }

    /// Caller owns the complete aligned extent and has exclusive list access.
    #[cfg(test)]
    pub(crate) unsafe fn grow(&mut self, start: *mut u8, len: usize) {
        unsafe { self.insert(start, len) };
        self.reserved += len;
    }

    /// The caller has obtained a fresh extent large enough for this layout.
    /// Allocate from it directly after a failed free-list search.
    pub(crate) unsafe fn allocate_growth(
        &mut self,
        start: *mut u8,
        len: usize,
        layout: Layout,
    ) -> *mut u8 {
        let size = Self::size(layout).unwrap();
        let padding = start.addr().wrapping_neg() & (layout.align().max(UNIT) - 1);
        assert!(padding <= len && size <= len - padding);
        unsafe {
            let result = start.add(padding);
            if padding != 0 {
                self.insert(start, padding);
            }
            let used = padding + size;
            if used != len {
                self.insert(start.add(used), len - used);
            }
            self.reserved += len;
            self.allocated += size;
            result
        }
    }

    unsafe fn insert(&mut self, start: *mut u8, len: usize) {
        let prev = if self.last_return.addr() < start.addr() {
            self.last_return
        } else {
            ptr::null_mut()
        };
        unsafe { self.insert_after(prev, start, len) };
    }

    /// `prev` is null or a free extent preceding the returned storage.
    /// The merged extent is the starting point for the next sorted return.
    unsafe fn insert_after(&mut self, mut prev: *mut Node, start: *mut u8, len: usize) -> *mut Node {
        debug_assert!(len >= UNIT && len % UNIT == 0 && start.addr() % UNIT == 0);
        unsafe {
            let node = start.cast::<Node>();
            let mut link = if prev.is_null() { &raw mut self.head } else { &raw mut (*prev).next };
            while !(*link).is_null() && (*link).addr() < node.addr() {
                prev = *link;
                link = &raw mut (*prev).next;
            }
            let next = *link;
            node.write(Node { len, next });
            if !next.is_null() && node.addr() + len == next.addr() {
                (*node).len += (*next).len;
                (*node).next = (*next).next;
            }
            let extent = if !prev.is_null() && prev.addr() + (*prev).len == node.addr() {
                (*prev).len += (*node).len;
                (*prev).next = (*node).next;
                prev
            } else {
                *link = node;
                node
            };
            self.last_return = extent;
            self.note_free_extent(extent.addr(), (*extent).len);
            extent
        }
    }

    fn note_free_extent(&mut self, start: usize, len: usize) {
        let fits = |size: usize, align: usize| {
            let padding = start.wrapping_neg() & (align - 1);
            size <= len.saturating_sub(padding)
        };
        if self.failed_fit.is_some_and(|(size, align)| fits(size, align)) {
            self.failed_fit = None;
        }
        if self.trimmed_page.is_some_and(|page| fits(page, page)) {
            self.trimmed_page = None;
        }
    }

    pub(crate) unsafe fn allocate(&mut self, layout: Layout) -> *mut u8 {
        let Some(size) = Self::size(layout) else {
            return ptr::null_mut();
        };
        let align = layout.align().max(UNIT);
        if self.failed_fit.is_some_and(|(bytes, alignment)| size >= bytes && align >= alignment) {
            return ptr::null_mut();
        }
        unsafe {
            let mut link = &raw mut self.head;
            while !(*link).is_null() {
                let node = *link;
                let start = node.addr();
                let end = start + (*node).len;
                let padding = start.wrapping_neg() & (align - 1);
                if size <= (*node).len && padding <= (*node).len - size {
                    if self.last_return == node {
                        self.last_return = ptr::null_mut();
                    }
                    let aligned = start + padding;
                    let allocation = node.cast::<u8>().add(padding);
                    // Both residual extents belong at this link in the sorted
                    // list. Their neighbours were already coalesced on free.
                    let mut next = (*node).next;
                    if aligned + size < end {
                        let tail = allocation.add(size).cast::<Node>();
                        tail.write(Node {
                            len: end - aligned - size,
                            next,
                        });
                        next = tail;
                    }
                    if aligned > start {
                        node.write(Node {
                            len: aligned - start,
                            next,
                        });
                    } else {
                        *link = next;
                    }
                    self.allocated += size;
                    return allocation;
                }
                link = &raw mut (*node).next;
            }
            self.failed_fit = Some((size, align));
            ptr::null_mut()
        }
    }

    /// The caller owns a raw heap allocation at `addr`. Both layouts have its original alignment.
    pub(crate) unsafe fn resize_in_place(&mut self, addr: *mut u8, old: Layout, new: Layout) -> bool {
        let old_size = Self::size(old).unwrap();
        let Some(new_size) = Self::size(new) else {
            return false;
        };
        if new_size == old_size {
            return true;
        }
        unsafe {
            if new_size < old_size {
                let returned = old_size - new_size;
                self.insert(addr.add(new_size), returned);
                self.allocated -= returned;
                return true;
            }
            let end = addr.addr() + old_size;
            let extra = new_size - old_size;
            let mut link = if !self.last_return.is_null() && self.last_return.addr() < end {
                &raw mut (*self.last_return).next
            } else {
                &raw mut self.head
            };
            while !(*link).is_null() && (*link).addr() < end {
                link = &raw mut (**link).next;
            }
            let node = *link;
            if node.is_null() || node.addr() != end || (*node).len < extra {
                return false;
            }
            let remaining = (*node).len - extra;
            let next = (*node).next;
            if remaining == 0 {
                *link = next;
            } else {
                let tail = node.cast::<u8>().add(extra).cast::<Node>();
                tail.write(Node { len: remaining, next });
                *link = tail;
            }
            if self.last_return == node {
                self.last_return = ptr::null_mut();
            }
            self.allocated += extra;
            true
        }
    }

    pub(crate) unsafe fn release(&mut self, addr: *mut u8, layout: Layout) {
        unsafe {
            let size = Self::size(layout).unwrap();
            self.insert(addr, size);
            self.allocated -= size;
        }
    }

    /// Return many disjoint slots at once, using an allocation-free merge sort.
    /// The normal free path never scans an address-ordered list for each small slot.
    pub(crate) unsafe fn release_bulk(
        &mut self,
        slots: impl Iterator<Item = (*mut u8, usize)>,
    ) -> usize {
        unsafe fn merge(mut a: *mut Node, mut b: *mut Node) -> *mut Node {
            let mut head = ptr::null_mut();
            let mut link = &raw mut head;
            unsafe {
                while !a.is_null() && !b.is_null() {
                    let first = if a.addr() < b.addr() { &mut a } else { &mut b };
                    let node = *first;
                    *first = (*node).next;
                    *link = node;
                    link = &raw mut (*node).next;
                }
                *link = if a.is_null() { b } else { a };
            }
            head
        }
        let mut runs = [ptr::null_mut::<Node>(); usize::BITS as usize];
        let mut total = 0;
        unsafe {
            for (p, len) in slots {
                let mut run = p.cast::<Node>();
                run.write(Node {
                    len,
                    next: ptr::null_mut(),
                });
                total += len;
                for slot in &mut runs {
                    if slot.is_null() {
                        *slot = run;
                        break;
                    }
                    run = merge(core::mem::replace(slot, ptr::null_mut()), run);
                }
            }
            if total != 0 {
                let mut sorted = runs.into_iter().fold(ptr::null_mut(), |a, b| merge(a, b));
                let mut prev = ptr::null_mut();
                while !sorted.is_null() {
                    let next = (*sorted).next;
                    prev = self.insert_after(prev, sorted.cast(), (*sorted).len);
                    sorted = next;
                }
                self.allocated -= total;
            }
        }
        total
    }

    /// Detach free, whole pages before donating them to the physical pool.
    pub(crate) fn trim_pages(&mut self, page: usize, mut donate: impl FnMut(usize, usize)) {
        debug_assert!(page.is_power_of_two());
        if self.trimmed_page.is_some_and(|previous| previous <= page) {
            return;
        }
        self.last_return = ptr::null_mut();
        unsafe {
            let mut link = &raw mut self.head;
            while !(*link).is_null() {
                let node = *link;
                let base = node.addr();
                let end = base + (*node).len;
                let first = base.next_multiple_of(page);
                let last = end & !(page - 1);
                if first >= last {
                    link = &raw mut (*node).next;
                    continue;
                }
                let next = (*node).next;
                if base < first {
                    (*node).len = first - base;
                    link = &raw mut (*node).next;
                }
                if last < end {
                    let tail = (last as *mut u8).cast::<Node>();
                    tail.write(Node {
                        len: end - last,
                        next,
                    });
                    *link = tail;
                    link = &raw mut (*tail).next;
                } else {
                    *link = next;
                }
                self.reserved -= last - first;
                donate(first, last - first);
            }
        }
        self.trimmed_page = Some(page);
    }
}

pub(crate) mod cache;
pub(crate) mod reclaim;

const _: () = assert!(UNIT.is_power_of_two() && UNIT >= align_of::<Node>());

#[cfg(test)]
mod tests {
    use super::*;
    #[repr(align(4096))]
    struct Arena([u8; 8192]);

    #[test]
    fn resize_reuses_only_adjacent_space_and_returns_the_shrunk_tail() {
        let mut arena = Arena([0; 8192]);
        let start = arena.0.as_mut_ptr();
        let layout = |size| Layout::from_size_align(size, UNIT).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            let first = heap.allocate_growth(start, 8192, layout(2048));
            let guard = heap.allocate(layout(1024));
            first.write_bytes(0x53, 2048);
            assert!(!heap.resize_in_place(first, layout(2048), layout(4096)));
            assert_eq!(heap.allocated, 3072);
            heap.release(guard, layout(1024));
            assert!(heap.resize_in_place(first, layout(2048), layout(4090)));
            assert!(heap.resize_in_place(first, layout(4090), layout(4096)));
            assert_eq!(heap.allocate(layout(4096)), start.add(4096));
            assert!(!heap.resize_in_place(first, layout(4096), layout(8192)));
            heap.release(start.add(4096), layout(4096));
            assert!(heap.resize_in_place(first, layout(4096), layout(8192)));
            assert_eq!((heap.allocated, heap.reserved), (8192, 8192));
            assert!(core::slice::from_raw_parts(first, 2048).iter().all(|&b| b == 0x53));
            assert!(heap.resize_in_place(first, layout(8192), layout(2048)));
            assert_eq!(heap.allocated, 2048);
            assert_eq!(heap.allocate(layout(6144)), start.add(2048));
            heap.release(first, layout(2048));
            heap.release(start.add(2048), layout(6144));
            assert_eq!(heap.allocate(layout(8192)), start);
        }
    }

    #[test]
    fn last_return_survives_coalescing_and_retires_before_reuse_or_page_donation() {
        let mut arena = Arena([0; 8192]);
        let base = arena.0.as_mut_ptr();
        let slot = Layout::from_size_align(UNIT, UNIT).unwrap();
        let page = Layout::from_size_align(4096, 4096).unwrap();
        let all = Layout::from_size_align(8192, 4096).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            assert_eq!(heap.allocate_growth(base, 8192, all), base);
            heap.release(base.add(4 * UNIT), slot);
            heap.release(base.add(2 * UNIT), slot);
            heap.release(base.add(3 * UNIT), slot);
            assert_eq!(heap.last_return.cast::<u8>(), base.add(2 * UNIT));
            let joined = Layout::from_size_align(3 * UNIT, UNIT).unwrap();
            let reused = heap.allocate(joined);
            assert_eq!(reused, base.add(2 * UNIT));
            assert!(heap.last_return.is_null());
            reused.write_bytes(0x5a, joined.size());
            heap.release(base.add(4096), page);
            heap.trim_pages(4096, |at, len| assert_eq!((at, len), (base.addr() + 4096, 4096)));
            assert_eq!(heap.reserved, 4096);
            assert!(heap.last_return.is_null());
            heap.release(base.add(8 * UNIT), slot);
            assert_eq!(heap.allocate(slot), base.add(8 * UNIT));
            assert_eq!(heap.allocated, 4096);
        }
    }
    #[test]
    fn returning_isolated_cached_slots_keeps_a_failed_page_search() {
        let mut arena = Arena([0; 8192]);
        let start = arena.0.as_mut_ptr();
        let page = Layout::from_size_align(4096, 4096).unwrap();
        let all = Layout::from_size_align(8192, 4096).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            assert_eq!(heap.allocate_growth(start, 8192, all), start);
            assert!(heap.allocate(page).is_null());
            let holes = (0..8192).step_by(2 * UNIT).map(|i| (start.add(i), UNIT));
            assert_eq!(heap.release_bulk(holes), 4096);
            assert_eq!(heap.failed_fit, Some((4096, 4096)));
            heap.trim_pages(4096, |_, _| panic!("noncontiguous fragments"));
            assert_eq!(heap.trimmed_page, Some(4096));
            let gaps = (UNIT..4096).step_by(2 * UNIT).map(|i| (start.add(i), UNIT));
            heap.release_bulk(gaps);
            assert_eq!(heap.trimmed_page, None);
            assert_eq!(heap.allocate(page), start);
            heap.release(start, page);
            let mut donated = 0;
            heap.trim_pages(4096, |at, len| {
                assert_eq!((at, len), (start.addr(), 4096));
                donated += len;
            });
            assert_eq!((donated, heap.reserved, heap.allocated), (4096, 4096, 2048));
        }
    }

    #[test]
    fn an_empty_large_page_trim_still_allows_a_smaller_page_and_a_later_return() {
        let mut arena = Arena([0; 8192]);
        let start = arena.0.as_mut_ptr();
        let part = Layout::from_size_align(1024, 1024).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            let first = heap.allocate_growth(start, 2048, part);
            heap.trim_pages(4096, |_, _| panic!("no whole 4 KiB page"));
            heap.trim_pages(1024, |at, len| assert_eq!((at, len), (start.addr() + 1024, 1024)));
            assert_eq!(heap.reserved, 1024);
            heap.release(first, part);
            heap.trim_pages(1024, |at, len| assert_eq!((at, len), (start.addr(), 1024)));
            assert_eq!((heap.reserved, heap.allocated), (0, 0));
        }
    }
    #[test]
    fn a_failed_fit_preserves_smaller_or_less_aligned_requests_and_newly_coalesced_space() {
        let mut arena = Arena([0; 8192]);
        let first = arena.0.as_mut_ptr();
        let strict = Layout::from_size_align(512, 1024).unwrap();
        let loose = Layout::from_size_align(512, UNIT).unwrap();
        let tiny = Layout::from_size_align(UNIT, 1024).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            heap.grow(first.add(UNIT), 1024);
            assert!(heap.allocate(strict).is_null());
            let at = heap.allocate(tiny);
            assert_eq!(at, first.add(1024));
            heap.release(at, tiny);
            let at = heap.allocate(loose);
            assert_eq!(at, first.add(UNIT));
            heap.release(at, loose);
            assert!(heap.allocate(strict).is_null());
            // The new extent alone cannot fit strict. Its union with the
            // previous free extent supplies a 512-byte aligned placement.
            heap.grow(first.add(1024 + UNIT), 512 - UNIT);
            let at = heap.allocate(strict);
            assert_eq!(at, first.add(1024));
            assert!(heap.allocate(strict).is_null());
            heap.release_bulk(core::iter::once((at, strict.size())));
            assert_eq!(heap.allocate(strict), at);
        }
    }

    #[test]
    fn fresh_extent_supplies_the_request_and_returns_both_alignment_gaps() {
        let mut arena = Arena([0; 8192]);
        let p = arena.0.as_mut_ptr();
        let page = Layout::from_size_align(4096, 4096).unwrap();
        let aligned = Layout::from_size_align(24, 1024).unwrap();
        let mut heap = FreeList::empty();
        unsafe {
            // The first page exactly fits and creates no free-list entry.
            let first = heap.allocate_growth(p, 4096, page);
            assert_eq!(first, p);
            assert!(heap.allocate(aligned).is_null());
            // Leave a prefix and suffix belonging to the new extent.
            let second = heap.allocate_growth(p.add(4096 + UNIT), 4096 - UNIT, aligned);
            assert_eq!(second, p.add(5120));
            assert_eq!((heap.allocated, heap.reserved), (4096 + 32, 8192 - UNIT));
            heap.release(first, page);
            heap.release(second, aligned);
            heap.grow(p.add(4096), UNIT);
            assert_eq!(heap.allocate(Layout::from_size_align(8192, 1).unwrap()), p);
        }
    }
    #[test]
    fn aligned_split_and_out_of_order_free_coalesce() {
        let mut arena = Arena([0; 8192]);
        let mut heap = FreeList::empty();
        let small = Layout::from_size_align(3, 1).unwrap();
        let large = Layout::from_size_align(57, 4096).unwrap();
        unsafe {
            heap.grow(arena.0.as_mut_ptr(), arena.0.len());
            let a = heap.allocate(small);
            let b = heap.allocate(large);
            let c = heap.allocate(small);
            assert_eq!(heap.allocated, 2 * UNIT + FreeList::size(large).unwrap());
            assert_eq!(a, arena.0.as_mut_ptr());
            assert_eq!(b, a.add(4096));
            assert_eq!(c, a.add(UNIT));
            heap.release(c, small);
            heap.release(a, small);
            heap.release(b, large);
            assert_eq!((heap.allocated, heap.reserved), (0, arena.0.len()));
            assert_eq!(heap.allocate(Layout::from_size_align(8192, 1).unwrap()), a);
            assert!(heap.allocate(small).is_null());
        }
    }
}
