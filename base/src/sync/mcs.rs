//! Each waiter spins on its own stack node and hands the lock directly to its successor.
use core::{
    hint::spin_loop,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering::*},
};

struct Node {
    next: AtomicPtr<Node>,
    waiting: AtomicBool,
    cpu: u32,
}

// A try holder publishes a tag in the same tail as ordinary holders. The
// first queued successor consumes its release signal. This lets the try
// holder unlock even if the enqueuer has not yet published a next pointer.
const TRY_OWNER: *mut Node = ptr::without_provenance_mut(1);
pub struct Mcs {
    tail: AtomicPtr<Node>,
    try_released: AtomicBool,
}
impl Mcs {
    pub const fn new() -> Self {
        Self {
            tail: AtomicPtr::new(ptr::null_mut()),
            try_released: AtomicBool::new(false),
        }
    }

    pub(super) fn try_with<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        self.tail
            .compare_exchange(ptr::null_mut(), TRY_OWNER, Acquire, Relaxed)
            .ok()?;
        let _release = TryRelease(self);
        Some(f())
    }

    pub fn with<R>(&self, pv: bool, f: impl FnOnce(bool) -> R) -> R {
        #[cfg(target_os = "none")]
        let cpu = pv.then(crate::smp::current);
        #[cfg(not(target_os = "none"))]
        let cpu = pv.then_some(0);
        self.with_cpu(cpu, f)
    }

    pub(super) fn with_cpu<R>(&self, pv_cpu: Option<u32>, f: impl FnOnce(bool) -> R) -> R {
        let cpu = pv_cpu.unwrap_or(0);
        let node = Node {
            next: AtomicPtr::new(ptr::null_mut()),
            waiting: AtomicBool::new(true),
            cpu,
        };
        let addr = ptr::from_ref(&node).cast_mut();
        let prev = self.tail.swap(addr, AcqRel);
        if prev == TRY_OWNER {
            while !self.try_released.load(Acquire) {
                spin_loop();
            }
            self.try_released.store(false, Relaxed);
        } else if !prev.is_null() {
            // The predecessor cannot retire before we link to it. Copy its CPU
            // before publishing our link, then only touch our own node.
            let predecessor = unsafe { (*prev).cpu };
            unsafe { (*prev).next.store(addr, Release) };
            // Only our predecessor writes this node. Recheck after each PAUSE
            // so a handoff cannot leave the queue waiting out a backoff batch.
            // Inspect the hypervisor's preemption hint less frequently.
            let mut pauses = 0u8;
            while node.waiting.load(Acquire) {
                spin_loop();
                pauses = pauses.wrapping_add(1);
                if pv_cpu.is_some() && pauses == 0 {
                    #[cfg(target_os = "none")]
                    crate::kvm_wait::yield_to(predecessor);
                    #[cfg(not(target_os = "none"))]
                    let _ = predecessor;
                }
            }
        }
        let _guard = Handoff {
            lock: self,
            node: &node,
        };
        f(!prev.is_null())
    }
}

struct TryRelease<'a>(&'a Mcs);

impl Drop for TryRelease<'_> {
    fn drop(&mut self) {
        if self
            .0
            .tail
            .compare_exchange(TRY_OWNER, ptr::null_mut(), Release, Relaxed)
            .is_err()
        {
            self.0.try_released.store(true, Release);
        }
    }
}

struct Handoff<'a> {
    lock: &'a Mcs,
    node: &'a Node,
}
impl Drop for Handoff<'_> {
    fn drop(&mut self) {
        let mut next = self.node.next.load(Acquire);
        if next.is_null() {
            let addr = ptr::from_ref(self.node).cast_mut();
            if self
                .lock
                .tail
                .compare_exchange(addr, ptr::null_mut(), Release, Relaxed)
                .is_ok()
            {
                return;
            }
            // A successor has exchanged the tail but hasn't published its link yet.
            loop {
                next = self.node.next.load(Acquire);
                if !next.is_null() {
                    break;
                }
                spin_loop();
            }
        }
        // The successor cannot leave its stack frame until it observes this store.
        unsafe { (*next).waiting.store(false, Release) };
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn try_owner_hands_off_to_a_regular_waiter_and_allows_reuse() {
        let lock = Mcs::new();
        let visits = core::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|threads| {
            lock.try_with(|| {
                for _ in 0..2 {
                    threads.spawn(|| {
                        lock.with(false, |_| {
                            visits.fetch_add(1, Relaxed);
                        })
                    });
                }
                while lock.tail.load(Acquire) == TRY_OWNER {
                    std::thread::yield_now();
                }
                assert!(
                    lock.try_with(|| panic!("attempt bypassed waiter"))
                        .is_none()
                );
                assert_eq!(visits.load(Relaxed), 0);
            })
            .unwrap();
        });
        assert_eq!(lock.try_with(|| visits.load(Relaxed)), Some(2));
    }
}
