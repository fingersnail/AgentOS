extern crate std;

use super::*;
use alloc::{format, vec::Vec};
use iface_measure::Batch;
use iface_platform::PlatformError;
use iface_tcp::{Endpoint, TcpError};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Time(bool, Instant);
impl Clock for Time {
    fn now_ns(&self) -> u64 {
        self.1.elapsed().as_nanos() as u64
    }
}
impl UtcClock for Time {
    fn unix_seconds(&self) -> Result<u64, PlatformError> {
        if !self.0 {
            return Err(PlatformError::Unavailable);
        }
        Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs())
    }
}
#[derive(Default)]
struct Metrics(Mutex<Vec<Record>>);
impl Measurements for Metrics {
    fn enable(&self, _: bool) {}
    fn record(&self, rec: Record) {
        self.0.lock().unwrap().push(rec);
    }
    fn drain(&self, _: u32, _: usize) -> Batch {
        Batch {
            records: core::mem::take(&mut *self.0.lock().unwrap()),
            lost: 0,
        }
    }
}
fn client(trusted: bool, ca: Option<&str>) -> (Client, Arc<Metrics>) {
    let clock = Arc::new(Time(trusted, Instant::now()));
    let metrics = Arc::new(Metrics::default());
    let tls = Client::new(
        clock.clone(),
        ca,
        Telemetry {
            clock,
            measurements: metrics.clone(),
            cpu: || 0,
        },
    )
    .unwrap();
    (tls, metrics)
}

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}
fn fixture() -> (Fixture, u16, u16, std::string::String) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/tls_fixture.py");
    let mut process = Command::new("python3")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let line = BufReader::new(process.stdout.take().unwrap())
        .lines()
        .next()
        .expect("fixture ready")
        .unwrap();
    let mut values = line.split_whitespace();
    (
        Fixture(process),
        values.next().unwrap().parse().unwrap(),
        values.next().unwrap().parse().unwrap(),
        values.next().unwrap().into(),
    )
}

// Deliberately split every TLS flight and return Busy even while TCP is writable.
struct Socket {
    wire: TcpStream,
    write_busy: bool,
    close_busy: bool,
}
impl Socket {
    fn open(port: u16) -> Box<dyn Connection> {
        let wire = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        wire.set_nonblocking(true).unwrap();
        wire.set_nodelay(true).unwrap();
        Box::new(Self {
            wire,
            write_busy: false,
            close_busy: true,
        })
    }
}
fn io(e: std::io::Error) -> TcpError {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        TcpError::Busy
    } else {
        TcpError::Io
    }
}
impl Connection for Socket {
    fn peer(&self) -> Endpoint {
        Endpoint {
            address: [127, 0, 0, 1],
            port: self.wire.peer_addr().unwrap().port(),
        }
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        let n = dst.len().min(41);
        self.wire.read(&mut dst[..n]).map_err(io)
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        self.write_busy = !self.write_busy;
        if self.write_busy {
            return Err(TcpError::Busy);
        }
        self.wire.write(&src[..src.len().min(73)]).map_err(io)
    }
    fn close(&mut self) -> Result<(), TcpError> {
        if core::mem::take(&mut self.close_busy) {
            return Err(TcpError::Busy);
        }
        self.wire.shutdown(Shutdown::Both).map_err(io)
    }
}
fn retry<T>(mut op: impl FnMut() -> Result<T, TlsError>) -> Result<T, TlsError> {
    let start = Instant::now();
    loop {
        match op() {
            Err(TlsError::Busy) => {
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "TLS operation timed out"
                );
                std::thread::yield_now();
            }
            r => return r,
        }
    }
}
fn send(session: &mut dyn Session, mut src: &[u8]) {
    while !src.is_empty() {
        let n = retry(|| session.write(src)).unwrap();
        assert!(n > 0);
        src = &src[n..];
    }
    retry(|| session.flush()).unwrap();
}
fn collect(session: &mut dyn Session) -> Result<Vec<u8>, TlsError> {
    let mut bytes = Vec::new();
    let mut buf = [0; 29];
    loop {
        let n = retry(|| session.read(&mut buf))?;
        if n == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn fragmented_https_closure_and_certificate_failures() {
    let (_server, valid, expired, root) = fixture();
    let (tls, metrics) = client(true, Some(&root));
    let mut session = tls.connect("agent-os.test", Socket::open(valid)).unwrap();
    retry(|| session.handshake()).unwrap();
    let payload: Vec<u8> = (0..(16 * 1024 + 4096)).map(|i| (i % 251) as u8).collect();
    let mut request = format!(
        "POST /echo HTTP/1.1\r\nHost: agent-os.test\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    request.extend_from_slice(&payload);
    let n = retry(|| session.write(&request)).unwrap();
    assert!(n > 0 && n < request.len());
    send(session.as_mut(), &request[n..]);
    let received = collect(session.as_mut()).unwrap();
    let header = received.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    assert_eq!(&received[header + 4..], payload);
    assert_eq!(session.read(&mut [0]), Ok(0));
    assert_eq!(session.write(b"late"), Err(TlsError::PeerClosed));
    retry(|| session.close()).unwrap();
    assert_eq!(session.close(), Ok(()));
    let records = metrics.drain(0, usize::MAX).records;
    assert_eq!(
        records
            .iter()
            .filter(|r| r.kind == "tls.handshake.ns" && r.value > 0)
            .count(),
        1
    );
    let total = |kind| {
        records
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| r.value)
            .sum::<u64>()
    };
    assert_eq!(total("tls.write.bytes"), request.len() as u64);
    assert_eq!(total("tls.read.bytes"), received.len() as u64);
    for (name, port, error) in [
        ("other.test", valid, TlsError::HostnameMismatch),
        ("agent-os.test", expired, TlsError::InvalidCertificate),
    ] {
        let mut s = tls.connect(name, Socket::open(port)).unwrap();
        assert_eq!(retry(|| s.handshake()), Err(error));
        assert_eq!(s.flush(), Err(error));
    }
    let mut unknown = client(true, None)
        .0
        .connect("agent-os.test", Socket::open(valid))
        .unwrap();
    assert_eq!(
        retry(|| unknown.handshake()),
        Err(TlsError::InvalidCertificate)
    );
    let mut truncated = tls.connect("agent-os.test", Socket::open(valid)).unwrap();
    send(
        truncated.as_mut(),
        b"GET /truncated HTTP/1.1\r\nHost: agent-os.test\r\n\r\n",
    );
    assert_eq!(collect(truncated.as_mut()), Err(TlsError::Truncated));
    let mut local = tls.connect("agent-os.test", Socket::open(valid)).unwrap();
    retry(|| local.handshake()).unwrap();
    retry(|| local.close()).unwrap();
    assert_eq!(
        local.read(&mut [0]),
        Err(TlsError::Transport(TcpError::Closed))
    );
    assert_eq!(local.close(), Ok(()));
}

struct BadPeer(Option<TcpError>);
impl Connection for BadPeer {
    fn peer(&self) -> Endpoint {
        Endpoint {
            address: [127, 0, 0, 1],
            port: 443,
        }
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        if let Some(e) = self.0 {
            return Err(e);
        }
        let plain = b"HTTP/1.0 400 Bad Request\r\n\r\n";
        dst[..plain.len()].copy_from_slice(plain);
        Ok(plain.len())
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        Ok(src.len())
    }
    fn close(&mut self) -> Result<(), TcpError> {
        Ok(())
    }
}
#[test]
fn connection_and_provider_errors_remain_distinguishable() {
    struct NoRandom;
    impl core::fmt::Debug for NoRandom {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("NoRandom")
        }
    }
    impl rustls::crypto::SecureRandom for NoRandom {
        fn fill(&self, _: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
            Err(rustls::crypto::GetRandomFailed)
        }
    }
    let fake = || Box::new(BadPeer(None));
    let mut tls = client(true, None).0;
    assert!(matches!(
        tls.connect("bad name", fake()),
        Err(TlsError::InvalidName)
    ));
    assert!(matches!(
        client(false, None).0.connect("agent-os.test", fake()),
        Err(TlsError::UntrustedTime)
    ));
    let mut plain = tls.connect("agent-os.test", fake()).unwrap();
    assert_eq!(retry(|| plain.handshake()), Err(TlsError::HandshakeFailed));
    let mut reset = tls
        .connect("agent-os.test", Box::new(BadPeer(Some(TcpError::Reset))))
        .unwrap();
    assert_eq!(
        retry(|| reset.handshake()),
        Err(TlsError::Transport(TcpError::Reset))
    );
    let mut provider = rustls_rustcrypto::provider();
    provider.secure_random = &NoRandom;
    tls.config = Arc::new(
        ClientConfig::builder_with_details(Arc::new(provider), tls.config.time_provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth(),
    );
    assert!(matches!(
        tls.connect("agent-os.test", fake()),
        Err(TlsError::EntropyUnavailable)
    ));
}

#[test]
fn handshake_exposes_the_blocked_transport_direction() {
    use iface_tcp::{Interest, ReadyWake};
    struct Wire {
        writable: bool,
        registrations: Arc<Mutex<Vec<Interest>>>,
    }
    impl Connection for Wire {
        fn peer(&self) -> Endpoint {
            Endpoint {
                address: [127, 0, 0, 1],
                port: 443,
            }
        }
        fn read(&mut self, _: &mut [u8]) -> Result<usize, TcpError> {
            Err(TcpError::Busy)
        }
        fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
            if core::mem::replace(&mut self.writable, true) {
                Ok(src.len())
            } else {
                Err(TcpError::Busy)
            }
        }
        fn close(&mut self) -> Result<(), TcpError> {
            Ok(())
        }
        fn notify_ready(&mut self, interest: Interest, _: ReadyWake) -> bool {
            self.registrations.lock().unwrap().push(interest);
            true
        }
    }
    let registrations = Arc::new(Mutex::new(Vec::new()));
    let wire = Wire {
        writable: false,
        registrations: registrations.clone(),
    };
    let mut session = client(true, None)
        .0
        .connect("agent-os.test", Box::new(wire))
        .unwrap();
    for direction in [Interest::Write, Interest::Read] {
        assert_eq!(session.handshake(), Err(TlsError::Busy));
        assert_eq!(session.busy_interest(), direction);
        assert!(session.notify_ready(direction, Box::new(|| {})));
    }
    assert_eq!(
        *registrations.lock().unwrap(),
        [Interest::Write, Interest::Read]
    );
}
