//! Per-CPU bins keep a compact stack of addresses. Only the unbounded depot
//! writes a next pointer into a freed slot.
use super::FreeList;
use core::{alloc::Layout, ptr};

pub(crate) const CLASSES: usize = 13; // 16 bytes through 64 KiB
const HIGH: usize = 256;
const PAGE: usize = 4096;

pub(crate) fn class(layout: Layout) -> Option<usize> {
    let bound = layout.size().max(layout.align()).max(16);
    (bound <= width(CLASSES - 1) && layout.align() <= PAGE)
        .then(|| bound.next_power_of_two().trailing_zeros() as usize - 4)
}
pub(crate) fn width(class: usize) -> usize {
    16 << class
}
// Small, frequently exchanged slots benefit from larger batches. Bound the
// retained medium objects by bytes, including on CPUs receiving remote frees.
pub(crate) fn high(class: usize) -> usize {
    HIGH.min((256 * 1024) / width(class))
}

struct Slots {
    head: *mut u8,
    count: usize,
}
// The enclosing CPU or depot lock owns all reachable slots exclusively.
unsafe impl Send for Slots {}
impl Slots {
    const fn empty() -> Self {
        Self {
            head: ptr::null_mut(),
            count: 0,
        }
    }
    unsafe fn push(&mut self, ptr: *mut u8) {
        unsafe {
            ptr.cast::<*mut u8>().write(self.head);
        }
        self.head = ptr;
        self.count += 1;
    }
    fn pop(&mut self) -> Option<*mut u8> {
        let ptr = core::ptr::NonNull::new(self.head)?.as_ptr();
        self.head = unsafe { ptr.cast::<*mut u8>().read() };
        self.count -= 1;
        Some(ptr)
    }
}

#[repr(align(64))]
pub(crate) struct Magazine {
    bins: [LocalSlots; CLASSES],
    // Cross-CPU frees can give one CPU a negative balance. The sum is live bytes.
    pub(crate) live: isize,
}
struct LocalSlots {
    addresses: [*mut u8; HIGH],
    count: usize,
}
// Every stored pointer denotes a free slot, exclusively owned by its magazine.
unsafe impl Send for LocalSlots {}
impl LocalSlots {
    const fn empty() -> Self {
        Self {
            addresses: [ptr::null_mut(); HIGH],
            count: 0,
        }
    }
    fn push(&mut self, addr: *mut u8) {
        self.addresses[self.count] = addr;
        self.count += 1;
    }
    fn pop(&mut self) -> Option<*mut u8> {
        self.count = self.count.checked_sub(1)?;
        Some(self.addresses[self.count])
    }
}
impl Magazine {
    pub(crate) const fn new() -> Self {
        Self {
            bins: [const { LocalSlots::empty() }; CLASSES],
            live: 0,
        }
    }
    pub(crate) fn get(&mut self, c: usize, layout: Layout) -> Option<*mut u8> {
        let ptr = self.bins[c].pop()?;
        self.live = self
            .live
            .wrapping_add(FreeList::size(layout).unwrap() as isize);
        Some(ptr)
    }
    pub(crate) unsafe fn put(&mut self, c: usize, ptr: *mut u8, layout: Layout) -> bool {
        self.live = self
            .live
            .wrapping_sub(FreeList::size(layout).unwrap() as isize);
        self.bins[c].push(ptr);
        self.bins[c].count >= high(c)
    }
    pub(crate) fn resize(&mut self, old: Layout, new: Layout) {
        self.live = self
            .live
            .wrapping_sub(FreeList::size(old).unwrap() as isize)
            .wrapping_add(FreeList::size(new).unwrap() as isize);
    }
}

pub(crate) struct Depot {
    bins: [Slots; CLASSES],
    pub(crate) raw: FreeList,
    pooled: usize,
}
impl Depot {
    pub(crate) const fn new() -> Self {
        Self {
            bins: [const { Slots::empty() }; CLASSES],
            raw: FreeList::empty(),
            pooled: 0,
        }
    }
    pub(crate) fn large_live(&self) -> usize {
        self.raw.allocated - self.pooled
    }
    pub(crate) fn refill(
        &mut self,
        mag: &mut Magazine,
        c: usize,
        mut acquire: impl FnMut(&mut FreeList, Layout) -> *mut u8,
    ) {
        let size = width(c);
        let batch = high(c) / 2;
        if self.bins[c].count != 0 {
            let count = batch.min(self.bins[c].count);
            #[cfg(all(target_os = "none", feature = "workload-trace"))]
            crate::heap_traffic::transfer(c, count, false);
            for _ in 0..count {
                mag.bins[c].push(self.bins[c].pop().unwrap());
            }
            return;
        }
        for count in [batch, 1] {
            let size_class = Layout::from_size_align(size * count, size.min(PAGE)).unwrap();
            let base = acquire(&mut self.raw, size_class);
            if !base.is_null() {
                #[cfg(all(target_os = "none", feature = "workload-trace"))]
                crate::heap_traffic::transfer(c, count, false);
                self.pooled += count * size;
                for i in 0..count {
                    unsafe {
                        mag.bins[c].push(base.add(i * size));
                    }
                }
                return;
            }
        }
    }
    pub(crate) fn spill(&mut self, mag: &mut Magazine, c: usize, keep: usize) {
        #[cfg(all(target_os = "none", feature = "workload-trace"))]
        crate::heap_traffic::transfer(c, mag.bins[c].count.saturating_sub(keep), true);
        while mag.bins[c].count > keep {
            unsafe {
                self.bins[c].push(mag.bins[c].pop().unwrap());
            }
        }
    }
    pub(crate) fn drain(&mut self) {
        let cached = self
            .bins
            .iter_mut()
            .enumerate()
            .flat_map(|(c, bin)| core::iter::from_fn(move || bin.pop().map(|p| (p, width(c)))));
        self.pooled -= unsafe { self.raw.release_bulk(cached) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[repr(align(4096))]
    struct Arena([u8; 32768]);

    #[test]
    fn central_free_slots_preserve_lifo_across_partial_spills_and_refills() {
        let mut arena = Arena([0; 32768]);
        // Users may overwrite every byte of a returned slot.
        for c in [0, 1, 3, 5] {
            let bytes = width(c);
            let mut bin = Slots::empty();
            let mut stack = [ptr::null_mut(); 64];
            for (i, p) in stack.iter_mut().enumerate() {
                *p = unsafe { arena.0.as_mut_ptr().add(i * bytes) };
                unsafe { bin.push(*p) };
            }
            for p in stack[11..].iter().rev() {
                assert_eq!(bin.pop(), Some(*p));
                unsafe { p.write_bytes(0xa5, bytes) };
            }
            for &p in &stack[11..35] {
                unsafe { bin.push(p) };
            }
            for p in stack[..35].iter().rev() {
                assert_eq!(bin.pop(), Some(*p));
                unsafe { p.write_bytes(0x5a, bytes) };
            }
            assert_eq!(bin.pop(), None);
            assert!(bin.head.is_null());
        }
    }

    #[test]
    fn partial_spills_refill_a_magazine_and_reclaim_every_slot() {
        let mut arena = Arena([0; 32768]);
        let mut depot = Depot::new();
        unsafe { depot.raw.grow(arena.0.as_mut_ptr(), arena.0.len()) };
        let mut a = Magazine::new();
        let mut b = Magazine::new();
        let layout = Layout::from_size_align(32, 32).unwrap();
        let c = class(layout).unwrap();
        let mut allocated = [ptr::null_mut(); HIGH / 2 * 3];
        for group in allocated.chunks_mut(high(c) / 2) {
            depot.refill(&mut a, c, |raw, l| unsafe { raw.allocate(l) });
            for p in group {
                *p = a.get(c, layout).unwrap();
            }
        }
        for &p in &allocated {
            if unsafe { b.put(c, p, layout) } {
                depot.spill(&mut b, c, high(c) / 2);
            }
        }
        depot.spill(&mut b, c, 0);
        depot.refill(&mut a, c, |_, _| panic!("depots still own free slots"));
        for _ in 0..7 {
            unsafe { b.put(c, a.get(c, layout).unwrap(), layout) };
        }
        depot.spill(&mut b, c, 0);
        depot.refill(&mut b, c, |_, _| panic!("depot still owns the spilled slots"));
        assert_eq!(b.bins[c].count, high(c) / 2);

        let mut returned = allocated.map(|_| ptr::null_mut());
        for p in &mut returned {
            *p = a
                .get(c, layout)
                .or_else(|| b.get(c, layout))
                .unwrap_or_else(|| {
                    depot.refill(&mut a, c, |_, _| panic!("lost a free slot"));
                    a.get(c, layout).unwrap()
                });
        }
        allocated.sort_unstable();
        returned.sort_unstable();
        assert_eq!(allocated, returned);
        for p in returned {
            if unsafe { a.put(c, p, layout) } {
                depot.spill(&mut a, c, high(c) / 2);
            }
        }
        depot.spill(&mut a, c, 0);
        depot.drain();
        assert_eq!(
            (a.live + b.live, depot.pooled, depot.raw.allocated),
            (0, 0, 0)
        );
    }

    #[test]
    fn medium_slots_preserve_alignment_live_bytes_and_reclaim() {
        let mut arena = Arena([0; 32768]);
        let origin = arena.0.as_mut_ptr();
        let mut depot = Depot::new();
        unsafe { depot.raw.grow(origin, arena.0.len()) };
        let mut producer = Magazine::new();
        let mut consumer = Magazine::new();
        let layout = Layout::from_size_align(7904, PAGE).unwrap();
        let c = class(layout).unwrap();
        assert!(class(Layout::from_size_align(7904, 8192).unwrap()).is_none());
        assert!(class(Layout::from_size_align(65537, 8).unwrap()).is_none());
        assert_eq!(high(CLASSES - 1), 4);
        depot.refill(&mut producer, c, |raw, l| unsafe { raw.allocate(l) });
        let ptr = producer.get(c, layout).unwrap();
        assert_eq!(ptr.addr() % PAGE, 0);
        assert_eq!(depot.large_live().wrapping_add_signed(producer.live), 7904);
        unsafe { consumer.put(c, ptr, layout) };
        assert_eq!(producer.live + consumer.live, 0);
        depot.spill(&mut consumer, c, 0);
        depot.drain();
        assert_eq!(depot.raw.allocated, 0);
    }
    #[test]
    fn cross_cpu_free_accounting_alignment_and_page_reclaim() {
        let mut arena = Arena([0; 32768]);
        let start = arena.0.as_mut_ptr();
        let mut d = Depot::new();
        unsafe {
            d.raw.grow(start, arena.0.len());
        }
        let mut a = Magazine::new();
        let mut b = Magazine::new();
        let request = Layout::from_size_align(41, 64).unwrap();
        let c = class(request).unwrap();
        d.refill(&mut a, c, |raw, l| unsafe { raw.allocate(l) });
        let p = a.get(c, request).unwrap();
        assert_eq!(p.addr() % 64, 0);
        assert_eq!(d.large_live() as isize + a.live + b.live, 48);
        let resized = Layout::from_size_align(57, 64).unwrap();
        assert_eq!(class(resized), Some(c));
        b.resize(request, resized);
        assert_eq!(d.large_live() as isize + a.live + b.live, 64);
        unsafe {
            b.put(c, p, resized);
        }
        assert_eq!(a.live + b.live, 0);
        assert_eq!(b.get(c, request), Some(p));
        for m in [&mut a, &mut b] {
            d.spill(m, c, 0);
        }
        d.drain();
        let mut returned = 0;
        d.raw.trim_pages(4096, |base, len| {
            assert!(!(base..base + len).contains(&p.addr()));
            returned += len;
        });
        assert_eq!(returned, arena.0.len() - 4096);
        unsafe {
            b.put(c, p, request);
        }
        d.spill(&mut b, c, 0);
        d.drain();
        d.raw.trim_pages(4096, |_, len| returned += len);
        assert_eq!(
            (returned, d.raw.allocated, d.raw.reserved),
            (arena.0.len(), 0, 0)
        );
    }
}
