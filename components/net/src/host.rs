//! Host assembly for the same nonblocking iface-tcp contract as the guest.
use alloc::boxed::Box;
use iface_platform::Locked;
use iface_tcp::{Connection, Endpoint, Listener, Tcp, TcpError};
use std::{
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    sync::Mutex,
    time::Duration,
};

#[derive(Default)]
pub struct HostLock<T>(pub Mutex<T>);
impl<T> Locked<T> for HostLock<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

pub struct HostTcp;
fn address(e: Endpoint) -> SocketAddrV4 {
    SocketAddrV4::new(e.address.into(), e.port)
}
fn error(e: std::io::Error) -> TcpError {
    match e.kind() {
        ErrorKind::WouldBlock | ErrorKind::Interrupted => TcpError::Busy,
        ErrorKind::BrokenPipe | ErrorKind::NotConnected => TcpError::Closed,
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => TcpError::Reset,
        ErrorKind::ConnectionRefused => TcpError::Refused,
        ErrorKind::AddrInUse => TcpError::AddressInUse,
        ErrorKind::TimedOut => TcpError::TimedOut,
        _ => TcpError::Io,
    }
}
struct Socket(TcpStream, Endpoint);
impl Socket {
    fn open(stream: TcpStream) -> Result<Box<dyn Connection>, TcpError> {
        stream.set_nodelay(true).map_err(error)?;
        stream.set_nonblocking(true).map_err(error)?;
        let SocketAddr::V4(peer) = stream.peer_addr().map_err(error)? else {
            return Err(TcpError::InvalidEndpoint);
        };
        Ok(Box::new(Self(
            stream,
            Endpoint {
                address: peer.ip().octets(),
                port: peer.port(),
            },
        )))
    }
}
impl Connection for Socket {
    fn peer(&self) -> Endpoint {
        self.1
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        self.0.read(dst).map_err(error)
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        self.0.write(src).map_err(error)
    }
    fn close(&mut self) -> Result<(), TcpError> {
        self.0.shutdown(Shutdown::Write).map_err(error)
    }
}
pub struct HostListener(pub TcpListener);
impl Listener for HostListener {
    fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError> {
        match self.0.accept() {
            Ok((s, _)) => Socket::open(s).map(Some),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(error(e)),
        }
    }
}
impl Tcp for HostTcp {
    fn connect(&self, remote: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        Socket::open(
            TcpStream::connect_timeout(&address(remote).into(), Duration::from_secs(3))
                .map_err(error)?,
        )
    }
    fn listen(&self, local: Endpoint, backlog: usize) -> Result<Box<dyn Listener>, TcpError> {
        if backlog == 0 {
            return Err(TcpError::InvalidEndpoint);
        }
        let l = TcpListener::bind(address(local)).map_err(error)?;
        l.set_nonblocking(true).map_err(error)?;
        Ok(Box::new(HostListener(l)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_accepted_and_outgoing_streams_with_nodelay() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let outgoing =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(3))
                .unwrap();
        let (accepted, _) = listener.accept().unwrap();
        for stream in [accepted, outgoing] {
            let probe = stream.try_clone().unwrap();
            let _connection = Socket::open(stream).unwrap();
            assert!(probe.nodelay().unwrap());
        }
    }
}
