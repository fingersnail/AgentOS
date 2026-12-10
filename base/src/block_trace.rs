//! Opt-in block timeline. The measured path only appends fixed-size records.
//! Export happens after the scenario, over a separate QEMU debug console.

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Event {
    Begin = 1,
    Stage,
    Notify,
    Used,
    Irq,
    Resume = 7,
    Yield,
    IrqWait,
}

#[cfg(feature = "diagnostics")]
mod capture;
#[cfg(feature = "diagnostics")]
pub use capture::*;

#[cfg(not(feature = "diagnostics"))]
mod disabled {
    use super::Event;
    #[inline]
    pub fn stamp() -> u64 {
        0
    }
    #[inline]
    pub fn begin(_: u16, _: u32) -> u64 {
        0
    }
    #[inline]
    pub fn record(_: u64, _: u16, _: Event, _: u64, _: u64) {}
}
#[cfg(not(feature = "diagnostics"))]
pub use disabled::*;
