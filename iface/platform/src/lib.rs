#![no_std]
#![forbid(unsafe_code)]

//! Injectable layer-zero capabilities for host and bare-metal callers.

extern crate alloc;

pub mod parameters;
pub mod user_memory;

use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};

pub type CpuId = u32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformError {
    Unavailable,
    Busy,
    InvalidCpu,
    InvalidVector,
    InvalidInterval,
}

/// Parameters for the monotonic clock, fixed after boot calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscClock {
    epoch_tsc: u64,
    frequency_hz: core::num::NonZeroU64,
    multiplier: u64,
}

impl TscClock {
    pub fn new(epoch_tsc: u64, frequency_hz: core::num::NonZeroU64) -> Self {
        Self {
            epoch_tsc,
            frequency_hz,
            multiplier: Self::multiplier_for(frequency_hz),
        }
    }

    pub fn epoch_tsc(self) -> u64 {
        self.epoch_tsc
    }

    pub fn frequency_hz(self) -> core::num::NonZeroU64 {
        self.frequency_hz
    }

    /// Fixed-point multiplier for nanoseconds per tick. Zero selects wide division.
    pub fn multiplier_for(frequency_hz: core::num::NonZeroU64) -> u64 {
        let hz = frequency_hz.get();
        if (1_000_000_001..=1 << 63).contains(&hz) {
            ((1_000_000_000u128 << 64) / u128::from(hz)) as u64
        } else {
            0
        }
    }

    pub fn nanoseconds(self, tsc: u64) -> u64 {
        let ticks = tsc.saturating_sub(self.epoch_tsc);
        let hz = self.frequency_hz.get();
        let multiplier = self.multiplier;
        if multiplier != 0 {
            // Rounding down the reciprocal leaves q at most one below the true
            // quotient. The remainder fits in u64 because it is less than 2*hz.
            let q = ((u128::from(ticks) * u128::from(multiplier)) >> 64) as u64;
            let remainder = ticks
                .wrapping_mul(1_000_000_000)
                .wrapping_sub(q.wrapping_mul(hz));
            return q + u64::from(remainder >= hz);
        }
        let ns = u128::from(ticks) * 1_000_000_000 / u128::from(hz);
        ns.min(u128::from(u64::MAX)) as u64
    }
}

pub trait Clock: Send + Sync {
    fn now_ns(&self) -> u64;
    fn tsc_parameters(&self) -> Option<TscClock> {
        None
    }
}

/// Consistent byte counts. The total counts live heap allocations once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryUsage {
    pub kernel_image_bytes: u64,
    pub heap_allocated_bytes: u64,
    pub heap_reserved_bytes: u64,
    pub frame_bytes: u64,
    pub used_bytes: u64,
}

pub trait MemoryAccounting: Send + Sync {
    fn snapshot(&self) -> MemoryUsage;
    /// Total bytes managed by the frame allocator, when known.
    fn capacity_bytes(&self) -> Option<u64> {
        None
    }
}

pub trait UtcClock: Send + Sync {
    /// UTC seconds since 1970-01-01, or Unavailable without a trusted time.
    fn unix_seconds(&self) -> Result<u64, PlatformError>;
}

/// Immutable boot settings supplied by the host. Values may contain credentials.
pub trait BootConfig: Send + Sync {
    fn get(&self, name: &str) -> Option<&str>;

    fn profile(&self) -> Option<parameters::Profile> {
        self.get("profile").and_then(parameters::Profile::parse)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SwitchError {
    InvalidName(String),
    InvalidValue(String),
    Unknown(String),
    ConflictingDefault(String),
}

/// Components register an agentos.* boolean parameter during assembly.
/// Snapshot values are zero or one and include the complete parameter name.
pub trait MechanismSwitches: Send + Sync {
    fn register(&self, name: &str, default: bool) -> Result<bool, SwitchError>;
    fn enabled(&self, name: &str) -> Result<bool, SwitchError>;
    fn overrides(&self) -> Result<BTreeMap<String, u8>, SwitchError>;
    fn effective(&self) -> Result<BTreeMap<String, u8>, SwitchError>;
}

/// Named, immutable binary files supplied by the host at boot.
pub trait BootFiles: Send + Sync {
    /// Unique names in ascending ASCII order.
    fn names(&self) -> Vec<&str>;
    /// Borrow the exact bytes, including an empty slice for a present empty file.
    fn get(&self, name: &str) -> Option<&[u8]>;
}

pub trait Entropy: Send + Sync {
    /// Success fills the whole destination with cryptographic random bytes.
    /// On failure callers must discard the entire destination.
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError>;
}

pub trait Locked<T> {
    #[track_caller]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R;

    /// Attempt exclusive access once. On success, run the closure exactly once
    /// and release the lock before returning its result. Contention (including
    /// reentry) or an unsupported provider returns `None` immediately, without
    /// calling the closure, spinning, sleeping, or entering a waiter queue.
    /// The closure follows the same nonblocking rules as `with`.
    #[track_caller]
    fn try_with<R>(&self, _f: impl FnOnce(&mut T) -> R) -> Option<R> {
        None
    }
}

/// Schedules kernel work. To interrupt user execution on an online CPU, the
/// native platform provides `agent_base::wake::preempt(cpu)`. This signal
/// needs no carrier slot or allocation and is safe under locks or with local
/// interrupts masked. It returns the current or next user entry to the kernel.
pub trait Carriers: Send + Sync {
    /// Account for one queued job on a reusable carrier until it finishes or is
    /// cancelled. Platforms without this facility use ordinary dispatch.
    fn acquire_work_ticket(&self) -> Option<WorkTicket> {
        None
    }

    /// A step owns its saved inputs. Returning releases the stack, including
    /// when the step has registered a wait with the activity dispatcher.
    fn dispatch(&self, cpu: CpuId, step: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError>;
    /// The step has no affinity. An awake CPU with spare capacity can start it
    /// immediately. Idle CPUs may steal unstarted work. A resumed stack stays on its CPU.
    fn dispatch_any(
        &self,
        preferred: CpuId,
        step: Box<dyn FnOnce() + Send>,
    ) -> Result<(), PlatformError> {
        self.dispatch(preferred, step)
    }
    /// Start a movable device service. It may wait for hardware for the lifetime
    /// of the device. A work drain waits only for work submitted by that service.
    fn dispatch_service(
        &self,
        preferred: CpuId,
        service: Box<dyn FnOnce() + Send>,
    ) -> Result<(), PlatformError> {
        self.dispatch_any(preferred, service)
    }
}

/// One platform-accounted job. Ownership follows the queued closure across CPUs.
#[must_use = "retain the ticket until the job has finished or cancellation has released its work"]
pub struct WorkTicket {
    cpu: CpuId,
    release: fn(CpuId),
}

impl WorkTicket {
    /// The provider has already accounted for this job on `cpu`.
    pub fn new(cpu: CpuId, release: fn(CpuId)) -> Self {
        Self { cpu, release }
    }
}

impl Drop for WorkTicket {
    fn drop(&mut self) {
        (self.release)(self.cpu);
    }
}

#[cfg(test)]
mod work_ticket_tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn cancellation_and_completion_return_the_ticket_to_its_original_cpu() {
        static RELEASED: AtomicU32 = AtomicU32::new(0);
        let job = |cpu| {
            let ticket = WorkTicket::new(cpu, |owner| {
                RELEASED.fetch_add(1 << owner, Ordering::SeqCst);
            });
            move || drop(ticket)
        };
        let cancelled = job(2);
        let completed = job(5);
        assert_eq!(RELEASED.load(Ordering::SeqCst), 0);
        drop(cancelled);
        assert_eq!(RELEASED.load(Ordering::SeqCst), 4);
        completed();
        assert_eq!(RELEASED.load(Ordering::SeqCst), 36);
    }

    #[test]
    fn dispatch_only_provider_has_no_work_ticket() {
        struct Ordinary;
        impl Carriers for Ordinary {
            fn dispatch(
                &self,
                _: CpuId,
                step: Box<dyn FnOnce() + Send>,
            ) -> Result<(), PlatformError> {
                step();
                Ok(())
            }
        }
        assert!(Ordinary.acquire_work_ticket().is_none());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerMode {
    OneShot,
    Periodic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Interrupt {
    pub cpu: CpuId,
    pub vector: u8,
}

pub type InterruptHandler = fn(Interrupt);

pub trait Interrupts: Send + Sync {
    /// Deliver one callback per occurrence of this vector on the receiving
    /// CPU's reserved interrupt worker, after hardware acknowledgement. Calls
    /// from the same source on that CPU are delivered in order.
    fn register(&self, vector: u8, callback: InterruptHandler) -> Result<(), PlatformError>;
    fn arm(&self, cpu: CpuId, interval_ns: u64, mode: TimerMode) -> Result<(), PlatformError>;
    fn disarm(&self, cpu: CpuId) -> Result<(), PlatformError>;
    /// Replace the absolute wake on this CPU. u64::MAX cancels it.
    /// Older implementations continue to deliver their usual periodic interrupts.
    fn wake_at(&self, _cpu: CpuId, _absolute_ns: u64) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[cfg(test)]
mod tsc_clock_tests {
    use super::TscClock;

    #[test]
    fn conversion_is_monotonic_across_epoch_rounding_and_overflow() {
        let clock = TscClock::new(800, 2_500_000_000u64.try_into().unwrap());
        assert_eq!(
            [799, 800, 801, 802, 803, 805, 2_500_000_800].map(|tsc| clock.nanoseconds(tsc)),
            [0, 0, 0, 0, 1, 2, 1_000_000_000]
        );
        let slow = TscClock::new(800, 1u64.try_into().unwrap());
        assert_eq!(slow.nanoseconds(u64::MAX), u64::MAX);
    }

    #[test]
    fn fixed_point_and_fallback_match_wide_division() {
        fn check(ticks: u64, hz: u64) {
            let clock = TscClock::new(0, hz.try_into().unwrap());
            let wide = u128::from(ticks) * 1_000_000_000 / u128::from(hz);
            assert_eq!(
                clock.nanoseconds(ticks),
                wide.min(u128::from(u64::MAX)) as u64
            );
        }
        let mut random = 17u64;
        for hz in [
            1,
            999_999_999,
            1_000_000_000,
            1_000_000_001,
            2_500_000_000,
            (1 << 63) - 1,
            1 << 63,
            (1 << 63) + 1,
            u64::MAX,
        ] {
            for ticks in [
                0,
                1,
                hz - 1,
                hz,
                hz.saturating_add(1),
                u64::MAX - 1,
                u64::MAX,
            ] {
                check(ticks, hz);
            }
            for _ in 0..4096 {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                check(random, hz);
                check(random.rotate_left(17), random.max(1));
            }
        }
        for hz in [1, 1_000_000_000, (1 << 63) + 1, u64::MAX] {
            assert_eq!(TscClock::multiplier_for(hz.try_into().unwrap()), 0);
        }
    }
}
