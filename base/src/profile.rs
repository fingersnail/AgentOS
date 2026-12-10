//! Per-CPU service timing over caller-defined measurement windows.

/// Initial sampling policy for workloads that mark their own window boundaries.
pub struct InitialWindow {
    pub collect_details: bool,
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Service {
    Alloc,
    Free,
    Grow,
    Frames,
    Clock,
    Switch,
    RemoteWake,
    Read,
    Write,
}

#[cfg(feature = "profiling")]
mod capture;
#[cfg(feature = "profiling")]
pub use capture::*;

#[cfg(not(feature = "profiling"))]
mod disabled {
    use super::Service;
    pub struct Span;
    #[inline]
    pub fn enter(_: Service) -> Span {
        Span
    }
    #[inline]
    pub(crate) fn lock_start() -> u64 {
        0
    }
    #[inline]
    #[track_caller]
    pub(crate) fn record_lock(_: u64, _: u64, _: bool) {}
    #[inline]
    pub fn advance(_: &str, _: bool) {}
    #[inline]
    pub fn finish(_: &str) {}
}
#[cfg(not(feature = "profiling"))]
pub use disabled::*;
