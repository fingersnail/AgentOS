#![no_std]
#![forbid(unsafe_code)]

//! Authenticated client streams over an already opened TCP connection.
extern crate alloc;

use alloc::boxed::Box;
use iface_tcp::{Connection, TcpError};
pub use iface_tcp::{Interest, ReadyWake};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsError {
    Busy,
    InvalidName,
    InvalidCertificate,
    HostnameMismatch,
    UntrustedTime,
    EntropyUnavailable,
    HandshakeFailed,
    PeerClosed,
    Truncated,
    Transport(TcpError),
}

pub trait Tls: Send + Sync {
    /// Transfers ownership of the socket. Verify against the service name used by the caller.
    fn connect(
        &self,
        server_name: &str,
        tcp: Box<dyn Connection>,
    ) -> Result<Box<dyn Session>, TlsError>;
}

pub trait Session: Send {
    /// Required wire direction after Busy, including handshakes and pending records.
    fn busy_interest(&self) -> Interest {
        Interest::ReadOrWrite
    }
    fn notify_ready(&mut self, _interest: Interest, _wake: ReadyWake) -> bool {
        false
    }
    /// Ok after certificate verification and transmission of the client's Finished.
    fn handshake(&mut self) -> Result<(), TlsError>;
    /// An authenticated close_notify yields EOF after all prior bytes have been read.
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TlsError>;
    /// Counts accepted plaintext. Advance by exactly this many bytes on partial writes.
    fn write(&mut self, src: &[u8]) -> Result<usize, TlsError>;
    /// Drive pending ciphertext into the TCP send queue. Retry on Busy.
    fn flush(&mut self) -> Result<(), TlsError>;
    /// Send close_notify and close the transport. Retry on Busy.
    fn close(&mut self) -> Result<(), TlsError>;
}
