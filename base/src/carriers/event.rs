use super::{local, yield_now};
use crate::{
    apic, smp,
    sync::{IrqGuard, WaitWhileLocked},
    wake,
};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use iface_platform::Locked;

/// A generation is sampled before inspecting a device or other shared condition.
/// An interrupt can signal without taking a scheduler lock or allocating.
pub struct Event {
    generation: AtomicU64,
    waiters: AtomicU32,
}

#[derive(Clone, Copy)]
pub(super) struct Wait {
    generation: *const AtomicU64,
    pub(super) observed: u64,
    pub(super) deadline: u64,
}
// A worker registers only while its wait() call borrows the Event. The local
// scheduler reads the record under its lock and removes it before wait returns.
// An unstarted (movable) carrier cannot have a wait record.
unsafe impl Send for Wait {}
impl Wait {
    pub(super) fn ready(self) -> bool {
        (unsafe { (*self.generation).load(SeqCst) } != self.observed)
            || self.deadline != u64::MAX && apic::tsc() >= self.deadline
    }
}

impl Event {
    pub const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(SeqCst)
    }

    #[cfg(feature = "diagnostics")]
    pub fn waiting_on(&self, cpu: u32) -> bool {
        self.waiters.load(SeqCst) & (1 << cpu) != 0
    }

    pub fn signal(&self) -> u64 {
        self.publish().0
    }

    /// Count vCPUs with a registered wait when the generation was advanced.
    pub fn signal_waiters(&self) -> u32 {
        self.publish().1.count_ones()
    }

    fn publish(&self) -> (u64, u32) {
        let (generation, waiting) = super::registration::publish(&self.waiters, || {
            self.generation.fetch_add(1, SeqCst).wrapping_add(1)
        });
        if waiting == 0 {
            return (generation, waiting);
        }
        let mut cpus = waiting;
        let mut notify = 0;
        let here = smp::current();
        while cpus != 0 {
            let cpu = cpus.trailing_zeros();
            cpus &= cpus - 1;
            if wake::request_carrier(cpu) && (cpu != here || !apic::in_irq(here)) {
                notify |= 1 << cpu;
            }
        }
        if notify != 0 {
            wake::notify(notify);
        }
        (generation, waiting)
    }

    /// Wait for a generation change. Callers recheck their condition after waking.
    /// A ready probe in a pinned context, or a call with interrupts masked,
    /// returns false (no park). An unready wait under a thread lock is a kernel
    /// assertion failure. Use `try_wait` to return the error across a lock scope.
    #[track_caller]
    pub fn wait(&self, observed: u64) -> bool {
        self.try_wait(observed)
            .unwrap_or_else(|error| crate::machine::abort_wait(error))
    }

    #[track_caller]
    pub fn try_wait(&self, observed: u64) -> Result<bool, WaitWhileLocked> {
        self.wait_until(observed, u64::MAX)
    }

    #[track_caller]
    pub fn wait_for_ms(&self, observed: u64, timeout_ms: u32) -> bool {
        let cycles = u128::from(apic::timer_rates_hz().0) * u128::from(timeout_ms) / 1000;
        self.wait_until(
            observed,
            apic::tsc().saturating_add(cycles.min(u64::MAX as u128) as u64),
        )
        .unwrap_or_else(|error| crate::machine::abort_wait(error))
    }

    /// Park with an absolute deadline on the platform's monotonic clock.
    /// As with wait(), recheck the condition after returning.
    #[track_caller]
    pub fn wait_until_ns(&self, observed: u64, deadline_ns: u64) -> bool {
        self.wait_until(observed, apic::deadline_tsc(deadline_ns))
            .unwrap_or_else(|error| crate::machine::abort_wait(error))
    }

    #[track_caller]
    fn wait_until(&self, observed: u64, deadline: u64) -> Result<bool, WaitWhileLocked> {
        let condition = Wait {
            generation: &self.generation,
            observed,
            deadline,
        };
        let irq = IrqGuard::new();
        let cpu = smp::current();
        if crate::sync::pinned_wait(cpu as usize, || condition.ready())? || !irq.was_enabled() {
            return Ok(false);
        }
        if condition.ready() {
            return Ok(true);
        }
        self.waiters.fetch_or(1 << cpu, SeqCst);
        if condition.ready() {
            return Ok(true);
        }
        apic::wait_timer_at(deadline);
        let worker = local().with(|s| {
            if s.current == 0 {
                return false;
            }
            s.slots[s.current - 1].as_mut().unwrap().waiting = Some(condition);
            true
        });
        if worker {
            yield_now();
            // A switch can be deferred by a surrounding kernel operation.
            // In that case its record was never consumed by the scheduler.
            local().with(|s| s.slots[s.current - 1].as_mut().unwrap().waiting = None);
        } else {
            wake::idle(cpu, wake::IdleSite::Event, || condition.ready());
        }
        Ok(true)
    }
}
