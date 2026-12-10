#![no_std]
#![forbid(unsafe_code)]

//! Nonblocking IPv4 TCP service for client and server transports.
extern crate alloc;
use alloc::boxed::Box;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Endpoint {
    pub address: [u8; 4],
    pub port: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TcpError {
    Busy,
    InvalidEndpoint,
    Exhausted,
    AddressInUse,
    Refused,
    Reset,
    TimedOut,
    Closed,
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interest {
    Read,
    Write,
    ReadOrWrite,
}

/// A one-shot wake. It may run synchronously during registration.
pub type ReadyWake = Box<dyn FnOnce() + Send>;

pub trait Connection: Send {
    fn peer(&self) -> Endpoint;
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError>;
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError>;
    fn close(&mut self) -> Result<(), TcpError>;
    /// True if armed or already fired. Legacy transports can decline registration.
    fn notify_ready(&mut self, _interest: Interest, _wake: ReadyWake) -> bool {
        false
    }
}

pub trait Listener: Send {
    fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError>;

    /// Wake once when accept can make progress or the listener closes or fails.
    /// Registration may fire synchronously. False selects the polling fallback.
    fn notify_ready(&mut self, _wake: ReadyWake) -> bool {
        false
    }
}

/// Transport-wide counts across all IPv4 TCP sockets.
pub trait TcpStatus: Send + Sync {
    fn established(&self) -> usize;
}

pub trait Tcp: Send + Sync {
    fn connect(&self, remote: Endpoint) -> Result<Box<dyn Connection>, TcpError>;
    fn listen(&self, local: Endpoint, backlog: usize) -> Result<Box<dyn Listener>, TcpError>;
}
