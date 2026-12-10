//! Bounded, opt-in capture of transport and scheduler timestamps. No I/O in producers.

pub use iface_measure::tracepoint;

use core::sync::atomic::{AtomicBool, Ordering};

static CLAIM_ATTRIBUTION: AtomicBool = AtomicBool::new(false);

/// Pair running-state samples with the activity's start descriptor in a measurement window.
pub fn set_claim_attribution(enabled: bool) {
    CLAIM_ATTRIBUTION.store(enabled, Ordering::Release);
}

#[inline]
pub fn claim_attribution_enabled() -> bool {
    CLAIM_ATTRIBUTION.load(Ordering::Acquire)
}

pub struct Sample {
    pub name: &'static str,
    pub ns: u64,
    pub a: u64,
    pub b: u64,
}

/// Whether this build can start a timing capture, including one started after boot.
pub const AVAILABLE: bool = cfg!(feature = "diagnostics");

#[cfg(feature = "diagnostics")]
mod capture;
#[cfg(feature = "diagnostics")]
pub use capture::*;

#[cfg(not(feature = "diagnostics"))]
mod disabled {
    use super::Sample;
    use alloc::vec::Vec;
    #[inline]
    pub fn start(_: usize) {}
    #[inline]
    pub fn finish() -> (Vec<Sample>, usize) {
        (Vec::new(), 0)
    }
    #[inline]
    pub fn active() -> bool {
        false
    }
    #[inline]
    pub fn now() -> u64 {
        0
    }
    #[inline]
    pub fn mark(_: &'static str, _: u64, _: u64) {}
    #[inline]
    pub fn at(_: u64, _: &'static str, _: u64, _: u64) {}
}
#[cfg(not(feature = "diagnostics"))]
pub use disabled::*;
