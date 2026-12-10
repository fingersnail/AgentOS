//! Optional per-window allocation measurements. Stack collection follows timed allocator work.

#[derive(Clone, Copy)]
pub(crate) enum Path {
    Hit,
    Refill,
    Spill,
    Large,
}

#[cfg(feature = "profiling")]
mod capture;
#[cfg(feature = "profiling")]
pub(crate) use capture::*;

#[cfg(not(feature = "profiling"))]
mod disabled {
    use super::Path;
    #[inline]
    pub(crate) fn start() -> u64 {
        0
    }
    #[inline]
    pub(crate) fn record(_: u64, _: bool, _: Option<usize>, _: Path) {}
}
#[cfg(not(feature = "profiling"))]
pub(crate) use disabled::*;
