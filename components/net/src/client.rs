//! HTTP/1.1 with per-origin pooling over TCP or authenticated TLS.
mod dns;
mod secure;
use crate::http::{ClientResponse, origin, owned_client_request};
use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::net::Ipv4Addr;
use iface_http::{
    Error, ExchangeObserver, ExchangeOptions, HttpClient, Request, ResponsePart, ResponseStream, TransferFailure,
};
use iface_platform::{Clock, Entropy, Locked};
use iface_tcp::{Connection, Endpoint, Tcp, TcpError};
use iface_tls::Tls;

pub(crate) const READ_SIZE: usize = 4096;

pub(crate) fn transport(e: TcpError) -> Error {
    match e {
        TcpError::Busy => Error::Busy,
        TcpError::TimedOut => Error::Timeout,
        TcpError::Closed => Error::Closed,
        _ => Error::Transport,
    }
}

fn transfer_error(
    observer: Option<&dyn ExchangeObserver>,
    error: TcpError,
    written: usize,
    fallback: TransferFailure,
) -> Error {
    if let Some(observer) = observer {
        let failure = match error {
            TcpError::TimedOut => TransferFailure::Timeout,
            TcpError::Reset => TransferFailure::Reset,
            TcpError::Closed => TransferFailure::Closed,
            TcpError::Refused => TransferFailure::Connect,
            _ => fallback,
        };
        observer.request_transfer(written as u64, Some(failure));
    }
    transport(error)
}

fn lookup_error(observer: Option<&dyn ExchangeObserver>, error: Error) -> Error {
    if let Some(observer) = observer {
        let failure = if error == Error::Timeout {
            TransferFailure::Timeout
        } else {
            TransferFailure::Connect
        };
        observer.request_transfer(0, Some(failure));
    }
    error
}

/// Only the bytes accepted by TCP are removed from a pending message.
/// HTTP requests can carry an owned body. WebSocket and DNS frames use one part.
pub(crate) struct WriteBuffer<const N: usize = 1> {
    parts: [Vec<u8>; N],
    position: usize,
}

impl WriteBuffer {
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        let [bytes] = self.parts;
        bytes
    }

    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            parts: [bytes],
            position: 0,
        }
    }
}

impl<const N: usize> WriteBuffer<N> {
    pub(crate) fn flush(&mut self, socket: &mut dyn Connection) -> Result<bool, Error> {
        self.write(socket).map_err(transport)
    }

    fn write(&mut self, socket: &mut dyn Connection) -> Result<bool, TcpError> {
        let mut skip = self.position;
        for part in &self.parts {
            if skip >= part.len() {
                skip -= part.len();
                continue;
            }
            let remaining = &part[skip..];
            skip = 0;
            match socket.write(remaining) {
                Ok(0) | Err(TcpError::Busy) => return Ok(false),
                Ok(n) if n <= remaining.len() => {
                    self.position += n;
                    if n < remaining.len() {
                        return Ok(false);
                    }
                }
                Ok(_) => return Err(TcpError::Io),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}

impl WriteBuffer<2> {
    fn send_request(&mut self, socket: &mut dyn Connection) -> Result<bool, TcpError> {
        if !self.write(socket)? {
            return Ok(false);
        }
        // TCP owns the accepted bytes. Keep their count for later failures
        // and release the serialized request while waiting for the reply.
        self.parts = [Vec::new(), Vec::new()];
        Ok(true)
    }
}

#[derive(Default)]
pub struct IdleSockets(Vec<IdleSocket>);

struct IdleSocket {
    expires: Option<u64>,
    origin: Origin,
    observer: Option<Arc<dyn ExchangeObserver>>,
    socket: Box<dyn Connection>,
}

impl IdleSocket {
    fn owned_by(&self, observer: &Arc<dyn ExchangeObserver>) -> bool {
        self.observer
            .as_ref()
            .is_some_and(|o| Arc::ptr_eq(o, observer))
    }
    fn matches(&self, origin: &Origin, observer: &Option<Arc<dyn ExchangeObserver>>) -> bool {
        self.origin == *origin
            && match (&self.observer, observer) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Origin {
    host: String,
    port: u16,
    secure: bool,
}

#[derive(Clone)]
struct Dialer {
    tcp: Arc<dyn Tcp>,
    tls: Option<Arc<dyn Tls>>,
    dns: Option<dns::Resolver>,
}
impl Dialer {
    fn connect(
        &self,
        origin: &Origin,
        address: Ipv4Addr,
        observer: Option<Arc<dyn ExchangeObserver>>,
    ) -> Result<Option<Box<dyn Connection>>, Error> {
        let peer = Endpoint {
            address: address.octets(),
            port: origin.port,
        };
        let tcp = match self.tcp.connect(peer) {
            Ok(socket) => socket,
            // A closing connection can still occupy a local TCP slot. No
            // request bytes have been sent, so wait without spending a retry.
            Err(TcpError::Exhausted | TcpError::Busy) => return Ok(None),
            Err(e) => {
                return Err(transfer_error(
                    observer.as_deref(),
                    e,
                    0,
                    TransferFailure::Connect,
                ));
            }
        };
        // A nonblocking connect can still be in SYN-SENT. Count the first
        // accepted TCP bytes, including a TLS ClientHello on a failed handshake.
        let tcp: Box<dyn Connection> = match observer.clone() {
            Some(o) => Box::new(ObservedTcp {
                tcp,
                observer: Some(o),
            }),
            None => tcp,
        };
        if !origin.secure {
            return Ok(Some(tcp));
        }
        let tls = self.tls.as_ref().ok_or(Error::InvalidRequest)?;
        let session = tls.connect(&origin.host, tcp).map_err(|e| {
            transfer_error(
                observer.as_deref(),
                secure::transport(e),
                0,
                TransferFailure::Connect,
            )
        })?;
        Ok(Some(Box::new(secure::Secure {
            peer,
            session,
            observer,
            started: None,
        })))
    }
}

struct ObservedTcp {
    tcp: Box<dyn Connection>,
    observer: Option<Arc<dyn ExchangeObserver>>,
}
impl ObservedTcp {
    fn transferred(&mut self, n: usize) -> usize {
        if n > 0
            && let Some(o) = self.observer.take()
        {
            o.connected();
        }
        n
    }
}
impl Connection for ObservedTcp {
    fn notify_ready(&mut self, interest: iface_tcp::Interest, wake: iface_tcp::ReadyWake) -> bool {
        self.tcp.notify_ready(interest, wake)
    }
    fn peer(&self) -> Endpoint {
        self.tcp.peer()
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        let n = self.tcp.read(dst)?;
        Ok(self.transferred(n))
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        let n = self.tcp.write(src)?;
        Ok(self.transferred(n))
    }
    fn close(&mut self) -> Result<(), TcpError> {
        self.tcp.close()
    }
}

pub struct TcpClient<L> {
    dialer: Dialer,
    idle: Arc<L>,
}

impl<L> TcpClient<L> {
    pub fn new(tcp: Arc<dyn Tcp>, idle: L) -> Self {
        Self {
            dialer: Dialer {
                tcp,
                tls: None,
                dns: None,
            },
            idle: Arc::new(idle),
        }
    }
    pub fn with_tls(mut self, tls: Arc<dyn Tls>) -> Self {
        self.dialer.tls = Some(tls);
        self
    }
    pub fn with_resolver(
        mut self,
        server: Endpoint,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Self {
        self.dialer.dns = Some(dns::Resolver {
            server,
            clock,
            entropy,
        });
        self
    }
}

fn endpoint(url: &str) -> Result<Origin, Error> {
    let (scheme, authority, _) = origin(url).map_err(|_| Error::InvalidRequest)?;
    let secure = scheme.eq_ignore_ascii_case("https");
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or(Error::InvalidRequest)?,
        ),
        None => (authority, if secure { 443 } else { 80 }),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err(Error::InvalidRequest);
    }
    Ok(Origin {
        host: host.to_ascii_lowercase(),
        port,
        secure,
    })
}

impl<L: Locked<IdleSockets> + Send + Sync + 'static> HttpClient for TcpClient<L> {
    fn expire_idle(&self, observer: &Arc<dyn ExchangeObserver>, now: u64) -> Option<u64> {
        let (expired, deadline) = self.idle.with(|pool| {
            let expired: Vec<_> = pool
                .0
                .extract_if(.., |e| {
                    e.owned_by(observer) && e.expires.is_some_and(|deadline| deadline <= now)
                })
                .collect();
            let next = pool
                .0
                .iter()
                .filter(|e| e.owned_by(observer))
                .filter_map(|e| e.expires)
                .min();
            (expired, next)
        });
        drop(expired);
        deadline
    }
    fn sends_on_poll(&self) -> bool {
        true
    }
    fn can_prepare_on_submit(&self) -> bool {
        // Guest TCP/TLS starts are nonblocking. The hosted TCP adapter uses
        // connect_timeout, so it must dial from a polling carrier.
        cfg!(target_os = "none")
    }
    fn start(
        &self,
        mut request: Request,
        options: ExchangeOptions,
    ) -> Result<Box<dyn ResponseStream>, Error> {
        let ExchangeOptions {
            observer,
            fresh_connection,
        } = options;
        let remote = endpoint(&request.target)?;
        if remote.secure && self.dialer.tls.is_none() {
            return Err(Error::InvalidRequest);
        }
        let (head, body) = owned_client_request(&mut request).map_err(|_| Error::InvalidRequest)?;
        if let Some(o) = &observer {
            o.timing("http.encoded", (head.len() + body.len()) as u64, 0);
        }
        let reusable = !fresh_connection
            && !request.headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("Connection")
                    && value
                        .split(|&b| b == b',')
                        .any(|v| v.trim_ascii().eq_ignore_ascii_case(b"close"))
            });
        let now = observer.as_ref().map_or(0, |o| o.now_ns());
        let pool_scope = observer
            .as_ref()
            .map(|o| o.pool_scope().unwrap_or_else(|| o.clone()));
        let pooled = self.idle.with(|pool| {
            if !reusable {
                return None;
            }
            let i = pool.0.iter().rposition(|entry| {
                entry.matches(&remote, &pool_scope) && entry.expires.is_none_or(|at| now < at)
            })?;
            Some(pool.0.remove(i).socket)
        });
        // Data or EOF while idle invalidates this HTTP connection.
        let pooled = pooled.and_then(|mut socket| {
            matches!(socket.read(&mut [0]), Err(TcpError::Busy)).then_some(socket)
        });
        let fresh = pooled.is_none();
        if let Some(o) = &observer {
            o.timing("http.connection", u64::from(fresh), 0);
        }
        let (socket, resolving, pending_dial) = match (pooled, remote.host.parse::<Ipv4Addr>()) {
            (Some(socket), _) => (Some(socket), None, None),
            (None, Ok(ip)) => {
                let socket = self.dialer.connect(&remote, ip, observer.clone())?;
                let pending = socket.is_none().then_some(ip);
                (socket, None, pending)
            }
            (None, Err(_)) => (
                None,
                Some(
                    self.dialer
                        .dns
                        .as_ref()
                        .ok_or(Error::InvalidRequest)?
                        .start(&remote.host, self.dialer.tcp.as_ref())
                        .map_err(|e| lookup_error(observer.as_deref(), e))?,
                ),
                None,
            ),
        };
        Ok(Box::new(Stream {
            pool_scope,
            observer,
            first_on_connection: Some(fresh),
            interest: None,
            awaiting_head: false,
            socket,
            resolving,
            pending_dial,
            dialer: self.dialer.clone(),
            remote,
            idle: self.idle.clone(),
            reusable,
            outgoing: WriteBuffer {
                parts: [head, body],
                position: 0,
            },
            read_buffer: Vec::new(),
            decoder: ClientResponse::new(&request.method),
            parts: VecDeque::new(),
        }))
    }
}

struct Stream<L> {
    pool_scope: Option<Arc<dyn ExchangeObserver>>,
    observer: Option<Arc<dyn ExchangeObserver>>,
    first_on_connection: Option<bool>,
    interest: Option<iface_tcp::Interest>,
    awaiting_head: bool,
    socket: Option<Box<dyn Connection>>,
    remote: Origin,
    resolving: Option<dns::Lookup>,
    pending_dial: Option<Ipv4Addr>,
    dialer: Dialer,
    idle: Arc<L>,
    reusable: bool,
    outgoing: WriteBuffer<2>,
    read_buffer: Vec<u8>,
    decoder: ClientResponse,
    parts: VecDeque<ResponsePart>,
}

impl<L: Locked<IdleSockets>> Stream<L> {
    fn next_part(&mut self) -> Result<Option<ResponsePart>, Error> {
        self.interest = None;
        if let Some(lookup) = &mut self.resolving {
            let Some(ip) = lookup
                .poll()
                .map_err(|e| lookup_error(self.observer.as_deref(), e))?
            else {
                return Ok(None);
            };
            self.resolving = None;
            self.pending_dial = Some(ip);
        }
        if let Some(ip) = self.pending_dial {
            self.socket = self
                .dialer
                .connect(&self.remote, ip, self.observer.clone())?;
            if self.socket.is_none() {
                return Ok(None);
            }
            self.pending_dial = None;
        }
        let socket = self.socket.as_mut().ok_or(Error::Closed)?;
        if self.parts.is_empty() {
            if self.outgoing.position == 0 && self.observer.as_ref().is_some_and(|o| !o.may_send())
            {
                return Ok(None);
            }
            if self.first_on_connection.is_some()
                && !self.outgoing.send_request(socket.as_mut()).map_err(|e| {
                    transfer_error(
                        self.observer.as_deref(),
                        e,
                        self.outgoing.position,
                        TransferFailure::Transport,
                    )
                })?
            {
                self.interest = Some(iface_tcp::Interest::Write);
                return Ok(None);
            }
            if let Some(first) = self.first_on_connection.take()
                && let Some(o) = &self.observer
            {
                o.request_transfer(self.outgoing.position as u64, None);
                o.request_sent(first);
                self.awaiting_head = true;
            }
            let read_begin = self
                .observer
                .as_ref()
                .filter(|o| o.trace_first_read())
                .map(|o| o.now_ns());
            let exhausted = || {
                transfer_error(
                    self.observer.as_deref(),
                    TcpError::Exhausted,
                    self.outgoing.position,
                    TransferFailure::Transport,
                )
            };
            if self.read_buffer.capacity() == 0 {
                // HTTP framing is incremental. A small read can still serve
                // this connection when a full page is unavailable.
                for size in [READ_SIZE, 512, 64, 1] {
                    if self.read_buffer.try_reserve_exact(size).is_ok() {
                        break;
                    }
                }
                if self.read_buffer.capacity() == 0 {
                    return Err(exhausted());
                }
            }
            self.read_buffer
                .resize(self.read_buffer.capacity().min(READ_SIZE), 0);
            match socket.read(self.read_buffer.as_mut_slice()) {
                Err(TcpError::Busy) => {
                    self.interest = Some(iface_tcp::Interest::Read);
                    return Ok(None);
                }
                Err(e) => {
                    return Err(transfer_error(
                        self.observer.as_deref(),
                        e,
                        self.outgoing.position,
                        TransferFailure::Transport,
                    ));
                }
                Ok(0) => {
                    self.reusable = false;
                    self.decoder.eof(&mut self.parts).map_err(|e| {
                        if e == crate::http::Error::OutOfMemory {
                            return exhausted();
                        }
                        transfer_error(
                            self.observer.as_deref(),
                            TcpError::Closed,
                            self.outgoing.position,
                            TransferFailure::Closed,
                        )
                    })?;
                }
                Ok(n) => {
                    if let Some(o) = &self.observer {
                        o.timing("http.received", n as u64, 0);
                        if let Some(begin) = read_begin {
                            o.timing("http.first_read_begin", begin, 0);
                        }
                    }
                    if n > self.read_buffer.len() {
                        return Err(Error::Transport);
                    }
                    self.read_buffer.truncate(n);
                    let used = self
                        .decoder
                        .feed_buffer(&mut self.read_buffer, &mut self.parts)
                        .map_err(|e| match e {
                            crate::http::Error::OutOfMemory => exhausted(),
                            _ => Error::Protocol,
                        })?;
                    if let Some(o) = &self.observer {
                        o.timing("http.buffered", n as u64, self.parts.len() as u64);
                    }
                    if used != n {
                        self.reusable = false;
                    }
                    if self.parts.is_empty() {
                        // A partial header or chunk delimiter needs another read.
                        // The socket may already have the remaining bytes.
                        self.interest = Some(iface_tcp::Interest::Read);
                    }
                }
            }
        }
        let part = self.parts.pop_front();
        if self.awaiting_head && matches!(part, Some(ResponsePart::Head(_))) {
            self.awaiting_head = false;
            if let Some(o) = &self.observer {
                o.response_started();
            }
        }
        if part == Some(ResponsePart::End) {
            let limits = self.observer.as_ref().and_then(|o| o.idle_limits());
            if self.reusable
                && self.decoder.reusable()
                && limits.is_none_or(|p| p.count != 0 && p.lifetime_ns != 0)
            {
                let socket = self.socket.take().unwrap();
                let expires = limits.map(|p| {
                    self.observer
                        .as_ref()
                        .unwrap()
                        .now_ns()
                        .saturating_add(p.lifetime_ns)
                });
                let entry = IdleSocket {
                    expires,
                    origin: self.remote.clone(),
                    observer: self.pool_scope.clone(),
                    socket,
                };
                let limit = limits.map_or(8, |p| p.count);
                let dropped = self.idle.with(|pool| {
                    // A provider cannot fill its share while the whole pool is smaller.
                    let evict = if pool.0.len() < limit {
                        None
                    } else {
                        let mut group = pool.0.iter().enumerate().filter(|(_, e)| {
                            if limits.is_some() {
                                e.matches(&entry.origin, &entry.observer)
                            } else {
                                e.expires.is_none()
                            }
                        });
                        let first = group.next().map(|(i, _)| i);
                        first.filter(|_| group.take(limit - 1).count() == limit - 1)
                    };
                    let dropped = evict.map(|i| pool.0.remove(i));
                    pool.0.push(entry);
                    dropped
                });
                drop(dropped);
                if let (Some(o), Some(at)) = (&self.observer, expires) {
                    o.idle_until(at);
                }
            } else {
                // Preserve the completed response while close_notify waits
                // for room in the TCP send queue.
                if socket.close() == Err(TcpError::Busy) {
                    self.interest = Some(iface_tcp::Interest::Write);
                    self.parts.push_front(ResponsePart::End);
                    return Ok(None);
                }
                self.socket.take();
            }
        }
        Ok(part)
    }
}

impl<L> Drop for Stream<L> {
    fn drop(&mut self) {
        // A deadline can abandon DNS, connection setup, or a partial write.
        // poll() clears all three handles after reporting a transport error.
        if self.first_on_connection.is_some()
            && (self.resolving.is_some() || self.pending_dial.is_some() || self.socket.is_some())
            && let Some(o) = &self.observer
        {
            o.request_transfer(self.outgoing.position as u64, None);
        }
        if self.awaiting_head
            && let Some(o) = &self.observer
        {
            o.response_started();
        }
    }
}
impl<L: Locked<IdleSockets> + Send + Sync> ResponseStream for Stream<L> {
    fn arm_ready(&mut self, wake: iface_tcp::ReadyWake) -> Option<u64> {
        if let Some(lookup) = &mut self.resolving {
            return lookup.arm_ready(wake);
        }
        let interest = self.interest?;
        let wake: iface_tcp::ReadyWake = if interest == iface_tcp::Interest::Read
            && let Some(observer) = self.observer.as_ref().filter(|o| o.trace_first_read())
        {
            let observer = observer.clone();
            Box::new(move || {
                observer.timing("http.readable", 0, 0);
                wake();
            })
        } else {
            wake
        };
        self.socket
            .as_mut()?
            .notify_ready(interest, wake)
            .then_some(u64::MAX)
    }
    fn has_buffered_parts(&self) -> bool {
        !self.parts.is_empty()
    }
    fn poll(&mut self) -> Result<Option<ResponsePart>, Error> {
        let result = self.next_part();
        if result.is_err() {
            self.socket.take();
            self.resolving.take();
            self.pending_dial.take();
        }
        result
    }
}

#[cfg(test)]
mod pool_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct SlowSocket(Vec<u8>, bool);
    impl Connection for SlowSocket {
        fn peer(&self) -> Endpoint {
            Endpoint {
                address: [127, 0, 0, 1],
                port: 80,
            }
        }
        fn read(&mut self, _: &mut [u8]) -> Result<usize, TcpError> {
            Err(TcpError::Busy)
        }
        fn write(&mut self, bytes: &[u8]) -> Result<usize, TcpError> {
            self.1 = !self.1;
            if self.1 {
                return Err(TcpError::Busy);
            }
            let n = bytes.len().min(2);
            self.0.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn close(&mut self) -> Result<(), TcpError> {
            Ok(())
        }
    }
    #[test]
    fn partial_writes_retry_at_the_accepted_byte() {
        let mut s = SlowSocket(vec![], false);
        let mut pending = WriteBuffer::new(b"hello!".to_vec());
        for _ in 0..5 {
            assert!(!pending.flush(&mut s).unwrap());
        }
        assert!(pending.flush(&mut s).unwrap());
        assert!(pending.flush(&mut s).unwrap());
        assert_eq!(s.0, b"hello!");
    }
    #[test]
    fn owned_body_keeps_its_allocation_and_resumes_across_the_header_boundary() {
        let mut request = Request {
            method: "POST".into(),
            target: "http://localhost/submit".into(),
            headers: vec![],
            body: b"0123456".to_vec(),
        };
        let expected = b"POST /submit HTTP/1.1\r\nHost: localhost\r\nContent-Length: 7\r\n\r\n0123456";
        let original = request.body.as_ptr();
        let (bytes, body) = owned_client_request(&mut request).unwrap();
        assert_eq!(body.as_ptr(), original);
        let mut pending = WriteBuffer {
            parts: [bytes, body],
            position: 0,
        };
        let mut socket = SlowSocket(vec![], false);
        while !pending.send_request(&mut socket).unwrap() {
            assert_eq!(pending.parts[1].as_ptr(), original);
        }
        assert_eq!(socket.0.as_slice(), expected);
        assert_eq!(pending.position, expected.len());
        assert!(pending.parts.iter().all(|part| part.capacity() == 0));
        for (length, error) in [
            (6, crate::http::Error::BadFraming),
            (8, crate::http::Error::UnexpectedEof),
        ] {
            request.body = b"0123456".to_vec();
            request.headers = vec![(
                "Content-Length".into(),
                alloc::format!("{length}").into_bytes(),
            )];
            assert_eq!(owned_client_request(&mut request).unwrap_err(), error);
        }
        request.headers = vec![("Transfer-Encoding".into(), b"chunked".to_vec())];
        let (chunked, tail) = owned_client_request(&mut request).unwrap();
        assert_eq!(
            chunked.as_slice(),
            b"POST /submit HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n0123456\r\n0\r\n\r\n"
        );
        assert!(tail.is_empty());
    }

    #[test]
    fn content_length_eof_is_distinct_from_a_close_delimited_body() {
        let mut parts = VecDeque::new();
        let mut short = ClientResponse::new("GET");
        short
            .feed(
                b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\npart",
                &mut parts,
            )
            .unwrap();
        assert!(short.eof(&mut parts).is_err());
        assert!(!parts.contains(&ResponsePart::End));
        let mut close = ClientResponse::new("GET");
        close
            .feed(b"HTTP/1.0 200 OK\r\n\r\npart", &mut parts)
            .unwrap();
        close.eof(&mut parts).unwrap();
        assert_eq!(parts.back(), Some(&ResponsePart::End));
        assert!(!close.reusable());
    }
    #[test]
    fn origins_bind_the_scheme_hostname_and_port() {
        assert_eq!(endpoint("http://10.0.2.2:18081/v1").unwrap().port, 18081);
        for url in ["http://10.0.2.2:0", "http://user@10.0.2.2", "https://:443"] {
            assert_eq!(endpoint(url), Err(Error::InvalidRequest));
        }
        assert_eq!(
            endpoint("HTTPS://Example.com/v1").unwrap(),
            Origin {
                host: "example.com".into(),
                port: 443,
                secure: true
            }
        );
    }
}
