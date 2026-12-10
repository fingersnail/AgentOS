#![no_std]
#![forbid(unsafe_code)]

//! Packet-oriented network device.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkError {
    Oversize,
    BufferTooSmall,
    Busy,
    Io,
}

pub trait NetworkDevice: Send + Sync {
    /// Sample before polling. A device interrupt changing queue readiness advances this counter.
    fn generation(&self) -> u64;
    fn mac_address(&self) -> [u8; 6];
    fn mtu(&self) -> usize;
    /// Number of complete outgoing frames the device can queue at once, when known.
    fn tx_queue_capacity(&self) -> Option<usize> {
        None
    }
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError>;
    fn receive(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError>;

    /// During a bounded protocol poll, notifications may wait until flush_notifications.
    /// Standalone callers use transmit and receive for immediate device visibility.
    fn transmit_deferred(&self, frame: &[u8]) -> Result<(), NetworkError> {
        self.transmit(frame)
    }
    fn receive_deferred(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        self.receive(dst)
    }
    fn flush_notifications(&self) {}
}
