use super::mcs::Mcs;
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::*},
};

pub struct Adaptive {
    owner: AtomicUsize, // stack address used only as a hint, never dereferenced
    priority: AtomicBool,
    queue: Mcs,
}

struct Release<'a>(&'a AtomicUsize);
impl Drop for Release<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.store(0, core::sync::atomic::Ordering::Release);
    }
}

impl Adaptive {
    pub const fn new() -> Self {
        Self {
            owner: AtomicUsize::new(0),
            priority: AtomicBool::new(false),
            queue: Mcs::new(),
        }
    }

    #[inline]
    pub(crate) fn with_thread<R>(&self, f: impl FnOnce(bool) -> R) -> R {
        #[cfg(target_os = "none")]
        let pin = super::NoSwitch::new();
        #[cfg(target_os = "none")]
        let pv_cpu = crate::kvm_wait::enabled().then_some(pin.0 as u32);
        #[cfg(not(target_os = "none"))]
        let pv_cpu = None;
        // The guard already identified and pinned this CPU. Its ID can also
        // identify the MCS predecessor for KVM's directed yield.
        self.queue.with_cpu(pv_cpu, f)
    }

    #[inline]
    pub(super) fn try_thread<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        #[cfg(target_os = "none")]
        let _pin = super::NoSwitch::new();
        self.queue.try_with(f)
    }

    #[inline]
    fn try_owner(&self, marker: usize) -> Option<Release<'_>> {
        if self.priority.load(Acquire) {
            return None;
        }
        self.owner
            .compare_exchange(0, marker, Acquire, Relaxed)
            .ok()?;
        Some(Release(&self.owner))
    }

    #[inline]
    pub(super) fn try_irq<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let marker = 0u8;
        let _guard = self.try_owner((&raw const marker).addr())?;
        Some(f())
    }

    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(bool) -> R) -> R {
        #[cfg(target_os = "none")]
        let pv = crate::kvm_wait::enabled();
        #[cfg(not(target_os = "none"))]
        let pv = false;
        let marker = 0u8;
        let me = (&raw const marker).addr();
        if let Some(_guard) = self.try_owner(me) {
            return f(false);
        }
        let mut delay = 1usize;
        for attempt in 0..16 {
            for _ in 0..delay {
                spin_loop();
            }
            if self.priority.load(Acquire) {
                break;
            }
            let owner = self.owner.load(Relaxed);
            if owner == 0 && self.owner.compare_exchange(0, me, Acquire, Relaxed).is_ok() {
                let _guard = Release(&self.owner);
                return f(true);
            }
            // Two bounded opportunities before joining the queue. KVM decides
            // whether the identified holder can use the donated timeslice.
            #[cfg(target_os = "none")]
            if owner != 0 && attempt % 8 == 7 && crate::wake::owner_yield_enabled() {
                crate::kvm_wait::yield_to_owner(owner);
            }
            #[cfg(not(target_os = "none"))]
            let _ = attempt;
            delay = (delay * 2).min(64);
        }
        // Only the running queue head closes the fast path. New arrivals can
        // use an idle lock while the next head is descheduled. Once the head
        // publishes priority, at most the already-started fast attempts pass.
        self.queue.with(pv, |_| {
            self.priority.store(true, SeqCst);
            loop {
                let owner = self.owner.load(Relaxed);
                if owner == 0 {
                    if self.owner.compare_exchange(0, me, Acquire, Relaxed).is_ok() {
                        break;
                    }
                } else {
                    for _ in 0..16 {
                        spin_loop();
                    }
                    #[cfg(target_os = "none")]
                    if pv {
                        crate::kvm_wait::yield_to_stack(owner);
                    }
                }
            }
            let _guard = Release(&self.owner);
            self.priority
                .store(false, core::sync::atomic::Ordering::Release);
            f(true)
        })
    }
}
