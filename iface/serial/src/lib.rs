#![no_std]
#![forbid(unsafe_code)]

//! Byte-oriented console device.

extern crate alloc;
pub type ReadyWake = alloc::boxed::Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialError {
    Busy,
    Io,
}

pub trait SerialDevice: Send + Sync {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError>;
    fn try_read(&self) -> Result<Option<u8>, SerialError>;

    /// After an empty read, wake once when input is available. The caller
    /// retries the read after waking. False selects the polling fallback.
    fn notify_readable(&self, _wake: ReadyWake) -> bool {
        false
    }
}
