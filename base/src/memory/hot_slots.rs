//! One immediately reusable slot per size class on each CPU. A cached slot
//! remains charged to the magazines until drained. The tag carries its exact
//! padded charge, so cross-CPU frees and differently sized requests balance.
use crate::heap::{
    UNIT,
    cache::{CLASSES, Magazine, width},
};
use core::{
    alloc::Layout,
    ptr,
    sync::atomic::{AtomicPtr, Ordering::*},
};

pub(super) struct HotSlots([AtomicPtr<u8>; CLASSES]);
const FROZEN: *mut u8 = ptr::without_provenance_mut(1);

fn tag(layout: Layout) -> usize {
    layout.size().saturating_sub(1) / UNIT
}

fn mask(class: usize) -> usize {
    width(class).min(crate::frames::PAGE) - 1
}

impl HotSlots {
    pub const fn new() -> Self {
        Self([const { AtomicPtr::new(ptr::null_mut()) }; CLASSES])
    }

    pub fn take(&self, class: usize, layout: Layout) -> Option<*mut u8> {
        let slot = &self.0[class];
        let old = slot.load(Relaxed);
        if old.is_null() || old == FROZEN || old.addr() & mask(class) != tag(layout) {
            return None;
        }
        slot.compare_exchange(old, ptr::null_mut(), Acquire, Relaxed)
            .ok()
            .map(|p| p.map_addr(|n| n & !mask(class)))
    }

    // A different request can map to the same size class. Exchange the
    // previous charge under the magazine lock on this miss, so one unusual
    // size cannot keep all later requests on the slow path.
    pub fn take_resized(
        &self,
        magazine: &mut Magazine,
        class: usize,
        layout: Layout,
    ) -> Option<*mut u8> {
        let p = self.0[class].swap(ptr::null_mut(), AcqRel);
        if p.is_null() {
            return None;
        }
        let mask = mask(class);
        let charge = ((p.addr() & mask) + 1) * UNIT;
        magazine.resize(Layout::from_size_align(charge, 1).unwrap(), layout);
        Some(p.map_addr(|n| n & !mask))
    }

    pub fn put(&self, class: usize, layout: Layout, p: *mut u8) -> bool {
        let tagged = p.map_addr(|n| n | tag(layout));
        self.0[class]
            .compare_exchange(ptr::null_mut(), tagged, Release, Relaxed)
            .is_ok()
    }

    // The caller holds this lane's magazine lock. Slow operations wait on
    // that lock while snapshots freeze the remaining lanes in CPU order.
    pub fn frozen<R>(&self, measure: impl FnOnce(usize) -> R) -> R {
        let saved: [_; CLASSES] = core::array::from_fn(|i| self.0[i].swap(FROZEN, AcqRel));
        let free = saved
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.is_null())
            .map(|(c, p)| (1 + (p.addr() & mask(c))) * UNIT)
            .sum();
        let result = measure(free);
        for (slot, p) in self.0.iter().zip(saved) {
            slot.store(p, Release);
        }
        result
    }

    pub fn drain(&self, magazine: &mut Magazine, class: usize) {
        let p = self.0[class].swap(ptr::null_mut(), AcqRel);
        if !p.is_null() {
            let mask = mask(class);
            let charge = ((p.addr() & mask) + 1) * UNIT;
            let layout = Layout::from_size_align(charge, 1).unwrap();
            // The successful exchange exclusively removed this slot from the
            // cache. Its original allocation has the alignment of this class.
            unsafe { magazine.put(class, p.map_addr(|n| n & !mask), layout) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::{FreeList, cache::class};

    #[repr(align(64))]
    struct Block([u8; 64]);

    #[test]
    fn occupied_and_frozen_slots_keep_the_pointer_and_charge() {
        let slots = HotSlots::new();
        let mut magazine = Magazine::new();
        let small = Layout::from_size_align(33, 1).unwrap();
        let large = Layout::from_size_align(56, 1).unwrap();
        let c = class(small).unwrap();
        assert_eq!(Some(c), class(large));
        let mut first = Block([0; 64]);
        let mut second = Block([0; 64]);
        let p = first.0.as_mut_ptr();
        let q = second.0.as_mut_ptr();
        assert_eq!(slots.take_resized(&mut magazine, c, large), None);
        assert!(slots.put(c, small, p));
        assert!(!slots.put(c, large, q));
        slots.frozen(|charge| {
            assert_eq!(charge, FreeList::size(small).unwrap());
            assert_eq!(slots.take(c, small), None);
            assert!(!slots.put(c, large, q));
        });
        assert_eq!(slots.take(c, large), None);
        assert_eq!(slots.take_resized(&mut magazine, c, large), Some(p));
        let delta = FreeList::size(large).unwrap() - FreeList::size(small).unwrap();
        assert_eq!(magazine.live, delta as isize);
        assert!(slots.put(c, large, q));
        slots.drain(&mut magazine, c);
        assert_eq!(magazine.get(c, large), Some(q));
        assert_eq!(magazine.live, delta as isize);
        assert_eq!(slots.take_resized(&mut magazine, c, small), None);
    }

    #[test]
    fn concurrent_returns_transfer_ownership_once() {
        extern crate std;
        let slots = HotSlots::new();
        let layout = Layout::from_size_align(64, 64).unwrap();
        let c = class(layout).unwrap();
        let mut first = Block([0; 64]);
        let mut second = Block([0; 64]);
        let start = std::sync::Barrier::new(2);
        let give = |block: &mut Block| {
            start.wait();
            slots.put(c, layout, block.0.as_mut_ptr())
        };
        let (a, b) = std::thread::scope(|scope| {
            let peer = scope.spawn(|| give(&mut first));
            let b = give(&mut second);
            (peer.join().unwrap(), b)
        });
        assert_ne!(a, b);
        let (accepted, rejected) = if a {
            (&mut first, &mut second)
        } else {
            (&mut second, &mut first)
        };
        assert_eq!(slots.take(c, layout), Some(accepted.0.as_mut_ptr()));
        assert!(slots.put(c, layout, rejected.0.as_mut_ptr()));
        assert_eq!(slots.take(c, layout), Some(rejected.0.as_mut_ptr()));
        assert_eq!(slots.take(c, layout), None);
    }
}
