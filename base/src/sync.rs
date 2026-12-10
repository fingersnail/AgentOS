use core::cell::UnsafeCell;
use iface_platform::Locked;
#[cfg(any(target_os = "none", test))]
mod blocking;
#[cfg(target_os = "none")]
pub use blocking::WaitWhileLocked;
#[cfg(target_os = "none")]
pub(crate) use blocking::counts::{
    take_notices as take_wait_notices, write as write_wait_diagnostics,
};
pub(crate) mod adaptive;
pub(crate) mod mcs;
mod service_queue;
pub use service_queue::ServiceQueue;
#[cfg(any(target_os = "none", test))]
mod slot;
#[cfg(target_os = "none")]
pub use slot::InstallSlot;

#[cfg(target_os = "none")]
#[repr(align(64))]
pub(crate) struct CacheLine<T>(pub T);

/// Mask interrupts locally before taking a lock also used by an IRQ handler.
pub(crate) struct IrqGuard {
    #[cfg(target_os = "none")]
    enabled: bool,
    _local: core::marker::PhantomData<*mut ()>,
}

impl IrqGuard {
    #[cfg(target_os = "none")]
    pub(crate) fn was_enabled(&self) -> bool {
        self.enabled
    }
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "none")]
        let enabled = unsafe {
            let flags: usize;
            core::arch::asm!("pushfq", "pop {}", "cli", out(reg) flags);
            flags & (1 << 9) != 0
        };
        Self {
            #[cfg(target_os = "none")]
            enabled,
            _local: core::marker::PhantomData,
        }
    }
}

impl Drop for IrqGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "none")]
        if self.enabled {
            unsafe {
                core::arch::asm!("sti", options(nostack));
            }
        }
    }
}

pub struct RawLock<T, const IRQ_SHARED: bool> {
    queue: adaptive::Adaptive,
    data: UnsafeCell<T>,
}

// The lock serializes access to T, including accesses from the local IRQ path.
unsafe impl<T: Send, const IRQ_SHARED: bool> Sync for RawLock<T, IRQ_SHARED> {}

mod irq;
#[cfg(target_os = "none")]
pub(crate) use irq::irq_lock;
#[cfg(target_os = "none")]
pub use irq::irq_lock_sites;
pub use irq::{IrqLockSite, IrqSpinLock};

/// A thread-context lock. A waiting carrier keeps its incoming interrupt state.
pub type ThreadLock<T> = RawLock<T, false>;

#[cfg(any(target_os = "none", test))]
mod preemption;
#[cfg(target_os = "none")]
static PREEMPTION: [preemption::LocalPreemption; crate::smp::MAX_CPUS] =
    [const { preemption::LocalPreemption::new() }; crate::smp::MAX_CPUS];
#[cfg(target_os = "none")]
#[inline]
pub(crate) fn thread_lock_depth(cpu: usize) -> u32 {
    PREEMPTION[cpu].depth()
}
#[cfg(target_os = "none")]
#[inline]
#[track_caller]
pub(crate) fn pinned_wait(
    cpu: usize,
    ready: impl FnOnce() -> bool,
) -> Result<bool, WaitWhileLocked> {
    blocking::pinned_wait(thread_lock_depth(cpu), ready)
}

/// Called with interrupts masked by a trap gate. Only this CPU updates its depth.
#[cfg(target_os = "none")]
pub(crate) fn admit_switch(vector: u8) -> bool {
    let cpu = crate::smp::current();
    let state = &PREEMPTION[cpu as usize];
    if state.depth() != 0 {
        if state.defer(vector == crate::smp::WAKE_VECTOR) {
            // A timer quantum may arrive without an enqueue to set requested.
            crate::wake::request_carrier(cpu);
        }
        #[cfg(feature = "diagnostics")]
        crate::cpu_measure::deferred(cpu);
        return false;
    }
    if state.resume() {
        #[cfg(feature = "diagnostics")]
        crate::cpu_measure::resumed(cpu, vector);
    }
    true
}

#[cfg(target_os = "none")]
pub(crate) struct NoSwitch(usize, core::marker::PhantomData<*mut ()>);
#[cfg(target_os = "none")]
impl NoSwitch {
    pub(crate) fn new() -> Self {
        // A carrier is pinned once its first instruction has been claimed.
        let cpu = crate::smp::current() as usize;
        PREEMPTION[cpu].enter();
        Self(cpu, core::marker::PhantomData)
    }
}
#[cfg(target_os = "none")]
impl Drop for NoSwitch {
    fn drop(&mut self) {
        if PREEMPTION[self.0].leave() {
            // A trap may have serviced the request since the decrement. If IF
            // is still clear, subsequent lock releases share this posted IPI.
            crate::apic::send_ipi(self.0 as u32, crate::smp::WAKE_VECTOR.into());
        }
    }
}

impl<T> RawLock<T, false> {
    pub const fn new(value: T) -> Self {
        Self::empty_lock(value)
    }
}

impl<T, const IRQ_SHARED: bool> RawLock<T, IRQ_SHARED> {
    const fn empty_lock(value: T) -> Self {
        Self {
            queue: adaptive::Adaptive::new(),
            data: UnsafeCell::new(value),
        }
    }
}

impl<T, const IRQ_SHARED: bool> Locked<T> for RawLock<T, IRQ_SHARED> {
    #[track_caller]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_contention(|value, _| f(value))
    }

    #[track_caller]
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        // The same owner word or MCS tail excludes blocking and try callers.
        let run = || unsafe { f(&mut *self.data.get()) };
        if IRQ_SHARED {
            let _irq = IrqGuard::new();
            self.queue.try_irq(run)
        } else {
            self.queue.try_thread(run)
        }
    }
}

impl<T, const IRQ_SHARED: bool> RawLock<T, IRQ_SHARED> {
    #[track_caller]
    pub(crate) fn with_contention<R>(&self, f: impl FnOnce(&mut T, bool) -> R) -> R {
        let _irq = IRQ_SHARED.then(IrqGuard::new);
        #[cfg(target_os = "none")]
        let stamp = crate::profile::lock_start();
        #[cfg(target_os = "none")]
        let mut acquired = 0;
        let run = |waited| {
            #[cfg(target_os = "none")]
            if stamp != 0 {
                acquired = crate::apic::tsc();
            }
            (unsafe { f(&mut *self.data.get(), waited) }, waited)
        };
        let (result, _waited) = if IRQ_SHARED {
            self.queue.with(run)
        } else {
            self.queue.with_thread(run)
        };
        #[cfg(target_os = "none")]
        if stamp != 0 {
            crate::profile::record_lock(stamp, acquired, _waited);
        }
        #[cfg(all(test, not(target_os = "none")))]
        crate::lock_sites::tests::observe(core::panic::Location::caller());
        result
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{
        sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering::SeqCst},
            mpsc,
        },
        thread,
        time::Duration,
    };

    fn check_try(lock: &(impl Locked<usize> + Sync)) {
        let other = ThreadLock::new(3);
        assert_eq!(
            lock.try_with(|value| {
                assert!(lock.try_with(|_| panic!("recursive admission")).is_none());
                *value += other.try_with(|v| *v).unwrap();
                *value
            }),
            Some(3)
        );
        thread::scope(|scope| {
            let (held, ready) = mpsc::channel();
            let (release, finish) = mpsc::channel();
            scope.spawn(move || {
                lock.with(|_| {
                    held.send(()).unwrap();
                    finish
                        .recv_timeout(Duration::from_secs(3))
                        .expect("try waited for owner");
                })
            });
            ready.recv().unwrap();
            assert!(lock.try_with(|_| panic!("concurrent admission")).is_none());
            release.send(()).unwrap();
        });
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lock.try_with(|_| panic!("unwind a successful try"));
        }));
        assert!(panic.is_err());
        assert_eq!(lock.with(|v| *v), 3);
        assert_eq!(lock.try_with(|v| *v), Some(3));
    }

    #[test]
    fn single_attempt_respects_thread_and_irq_owners_and_restores_the_lock() {
        check_try(&ThreadLock::new(0));
        static SITE: IrqLockSite = IrqLockSite { address: || 0 };
        check_try(&IrqSpinLock::shared(0, &SITE));
    }

    #[test]
    fn unsupported_try_skips_the_callback_and_blocking_acquisition() {
        struct Unsupported;
        impl Locked<()> for Unsupported {
            fn with<R>(&self, _: impl FnOnce(&mut ()) -> R) -> R {
                panic!("blocking fallback");
            }
        }
        assert!(Unsupported.try_with(|_| panic!("called")).is_none());
    }

    #[test]
    fn random_contenders_make_progress_and_exclude_each_other() {
        const THREADS: usize = 8;
        const VISITS: usize = 2000;
        let lock = Arc::new(ThreadLock::new([0; THREADS]));
        let inside = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(THREADS));
        let (tx, rx) = mpsc::channel();
        let mut workers = std::vec::Vec::new();
        for id in 0..THREADS {
            let (lock, inside, barrier, tx) =
                (lock.clone(), inside.clone(), barrier.clone(), tx.clone());
            workers.push(thread::spawn(move || {
                let mut random = id as u32 + 1;
                barrier.wait();
                for _ in 0..VISITS {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    if random & 15 == 0 {
                        thread::yield_now();
                    }
                    lock.with(|counts| {
                        assert!(!inside.swap(true, SeqCst));
                        if random & 31 == 0 {
                            thread::yield_now();
                        }
                        counts[id] += 1;
                        assert!(inside.swap(false, SeqCst));
                    });
                }
                tx.send(id).unwrap();
            }));
        }
        let mut seen = [false; THREADS];
        for _ in 0..THREADS {
            // Bound a lack of progress while low-priority workers share saturated host CPUs.
            seen[rx
                .recv_timeout(Duration::from_secs(300))
                .expect("queued worker starved")] = true;
        }
        for w in workers {
            w.join().unwrap();
        }
        assert_eq!(seen, [true; THREADS]);
        assert_eq!(lock.with(|v| *v), [VISITS; THREADS]);
    }
}
