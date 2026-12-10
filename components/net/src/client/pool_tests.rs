use super::*;
use crate::host::HostLock;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_http::IdleLimits;
use iface_tcp::Listener;

#[derive(Default)]
struct Sockets {
    exhausted: AtomicBool,
    transfer_error: Option<TcpError>,
    read_limit: Option<usize>,
    opened: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}
struct Socket {
    peer: Endpoint,
    fail_after_prefix: Option<TcpError>,
    read_limit: Option<usize>,
    accepted_prefix: bool,
    response: &'static [u8],
    dropped: Arc<AtomicUsize>,
}
impl Drop for Socket {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}
impl Tcp for Sockets {
    fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
        unreachable!()
    }
    fn connect(&self, peer: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        if self.exhausted.load(Ordering::Relaxed) {
            return Err(TcpError::Exhausted);
        }
        if self.transfer_error == Some(TcpError::Refused) {
            return Err(TcpError::Refused);
        }
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(Socket {
            peer,
            fail_after_prefix: self.transfer_error,
            read_limit: self.read_limit,
            accepted_prefix: false,
            response: &[],
            dropped: self.dropped.clone(),
        }))
    }
}
impl Connection for Socket {
    fn peer(&self) -> Endpoint {
        self.peer
    }
    fn close(&mut self) -> Result<(), TcpError> {
        Ok(())
    }
    fn write(&mut self, bytes: &[u8]) -> Result<usize, TcpError> {
        if let Some(error) = self.fail_after_prefix {
            if self.accepted_prefix {
                return Err(error);
            }
            self.accepted_prefix = true;
            return Ok(bytes.len().min(11));
        }
        self.response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        Ok(bytes.len())
    }
    fn read(&mut self, out: &mut [u8]) -> Result<usize, TcpError> {
        if self.response.is_empty() {
            return Err(TcpError::Busy);
        }
        let n = self
            .response
            .len()
            .min(out.len())
            .min(self.read_limit.unwrap_or(usize::MAX));
        out[..n].copy_from_slice(&self.response[..n]);
        self.response = &self.response[n..];
        Ok(n)
    }
    fn notify_ready(&mut self, interest: iface_tcp::Interest, wake: iface_tcp::ReadyWake) -> bool {
        if interest == iface_tcp::Interest::Read && !self.response.is_empty() {
            wake();
            return true;
        }
        false
    }
}
#[derive(Default)]
struct Owner {
    now: AtomicU64,
    transfers: HostLock<Vec<(u64, Option<TransferFailure>)>>,
}
impl ExchangeObserver for Owner {
    fn connected(&self) {}
    fn request_sent(&self, _: bool) {}
    fn tls_established(&self) {}
    fn request_transfer(&self, written: u64, failure: Option<TransferFailure>) {
        self.transfers
            .with(|entries| entries.push((written, failure)));
    }
    fn now_ns(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }
    fn idle_limits(&self) -> Option<IdleLimits> {
        Some(IdleLimits {
            count: 2,
            lifetime_ns: 50,
        })
    }
}
fn observed(owner: Arc<dyn ExchangeObserver>) -> ExchangeOptions {
    ExchangeOptions { observer: Some(owner), ..Default::default() }
}

fn finish(s: &mut dyn ResponseStream) {
    for _ in 0..5 {
        if s.poll().unwrap() == Some(ResponsePart::End) {
            return;
        }
    }
    panic!("missing end of HTTP response");
}

#[test]
fn failures_report_accepted_http_bytes_and_preserve_transport_errors() {
    let request = Request {
        method: "GET".into(),
        target: "http://127.0.0.1/".into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    for (socket_error, cause, bytes) in [
        (TcpError::Refused, TransferFailure::Connect, 0),
        (TcpError::Reset, TransferFailure::Reset, 11),
        (TcpError::TimedOut, TransferFailure::Timeout, 11),
    ] {
        let client = TcpClient::new(
            Arc::new(Sockets {
                transfer_error: Some(socket_error),
                ..Default::default()
            }),
            HostLock::default(),
        );
        let owner = Arc::new(Owner::default());
        let error = match client.start(request.clone(), observed(owner.clone())) {
            Err(error) => error,
            Ok(mut stream) => {
                assert_eq!(stream.poll().unwrap(), None);
                stream.poll().unwrap_err()
            }
        };
        assert_eq!(error, transport(socket_error));
        owner
            .transfers
            .with(|entries| assert_eq!(&entries[..], &[(bytes, Some(cause))]));
    }
}
#[test]
fn each_owner_keeps_its_own_idle_limit_and_expires_only_its_sockets() {
    let sockets = Arc::new(Sockets::default());
    let client = TcpClient::new(sockets.clone(), HostLock::default());
    let a: Arc<dyn ExchangeObserver> = Arc::new(Owner::default());
    let b: Arc<dyn ExchangeObserver> = Arc::new(Owner::default());
    let request = Request {
        method: "GET".into(),
        target: "http://127.0.0.1/load".into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    sockets.exhausted.store(true, Ordering::Relaxed);
    let mut first = client.start(request.clone(), observed(a.clone())).unwrap();
    assert_eq!(first.poll().unwrap(), None);
    sockets.exhausted.store(false, Ordering::Relaxed);
    let mut second = client.start(request.clone(), observed(a.clone())).unwrap();
    let mut third = client.start(request.clone(), observed(a.clone())).unwrap();
    finish(&mut *first);
    finish(&mut *second);
    finish(&mut *third);
    finish(&mut *client.start(request.clone(), observed(b.clone())).unwrap());
    assert_eq!(sockets.opened.load(Ordering::Relaxed), 4);
    assert_eq!(sockets.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(client.expire_idle(&a, 49), Some(50));
    assert_eq!(client.expire_idle(&a, 50), None);
    assert_eq!(sockets.dropped.load(Ordering::Relaxed), 3);
    finish(&mut *client.start(request.clone(), observed(b.clone())).unwrap());
    assert_eq!(sockets.opened.load(Ordering::Relaxed), 4);
    assert_eq!(client.expire_idle(&b, 50), None);
    assert_eq!(sockets.dropped.load(Ordering::Relaxed), 4);
}

#[test]
fn a_fresh_exchange_leaves_the_ordinary_idle_socket_available() {
    let sockets = Arc::new(Sockets::default());
    let client = TcpClient::new(sockets.clone(), HostLock::default());
    let request = Request {
        method: "GET".into(),
        target: "http://127.0.0.1/".into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    finish(&mut *client.start(request.clone(), Default::default()).unwrap());
    let fresh = ExchangeOptions { fresh_connection: true, ..Default::default() };
    finish(&mut *client.start(request.clone(), fresh).unwrap());
    assert_eq!(sockets.opened.load(Ordering::Relaxed), 2);
    assert_eq!(sockets.dropped.load(Ordering::Relaxed), 1);
    finish(&mut *client.start(request.clone(), Default::default()).unwrap());
    assert_eq!(sockets.opened.load(Ordering::Relaxed), 2);
}

#[test]
fn a_fragmented_response_head_arms_the_next_read_on_a_reused_connection() {
    let sockets = Arc::new(Sockets {
        read_limit: Some(16),
        ..Default::default()
    });
    let client = TcpClient::new(sockets.clone(), HostLock::default());
    let request = Request {
        method: "GET".into(),
        target: "http://127.0.0.1/".into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    for _ in 0..2 {
        let mut stream = client.start(request.clone(), Default::default()).unwrap();
        assert_eq!(stream.poll().unwrap(), None);
        let ready = Arc::new(AtomicBool::new(false));
        let seen = ready.clone();
        assert_eq!(
            stream.arm_ready(Box::new(move || seen.store(true, Ordering::Release))),
            Some(u64::MAX)
        );
        assert!(ready.load(Ordering::Acquire));
        finish(stream.as_mut());
    }
    assert_eq!(sockets.opened.load(Ordering::Relaxed), 1);
}
