use agent_assembly::Registry;
use agent_base::{carriers, machine};
use alloc::{format, sync::Arc, vec::Vec};
use iface_measure::Measurements;
use iface_platform::{BootConfig, Clock};
use iface_tcp::{Endpoint, Tcp};
use iface_tls::{Session, Tls, TlsError};

const HOST: &str = "agent-os.test";
const PUBLIC: &str = "example.com";
pub mod proxy;

fn retry<T>(
    clock: &dyn Clock,
    mut operation: impl FnMut() -> Result<T, TlsError>,
) -> Result<T, TlsError> {
    let start = clock.now_ns();
    loop {
        match operation() {
            Err(TlsError::Busy) => {
                assert!(
                    clock.now_ns() - start < 12_000_000_000,
                    "TLS operation timed out"
                );
                carriers::yield_now();
            }
            result => return result,
        }
    }
}

fn local_port(config: &dyn BootConfig, key: &str) -> Endpoint {
    let port = config
        .get(key)
        .and_then(|value| value.parse::<u16>().ok())
        .expect("fixture port");
    Endpoint {
        address: [10, 0, 2, 2],
        port,
    }
}

fn open(
    r: &Registry,
    name: &str,
    endpoint: Endpoint,
) -> Result<alloc::boxed::Box<dyn Session>, TlsError> {
    let tcp = r
        .require::<Arc<dyn Tcp>>()
        .connect(endpoint)
        .map_err(TlsError::Transport)?;
    let mut session = r.require::<Arc<dyn Tls>>().connect(name, tcp)?;
    retry(r.require::<Arc<dyn Clock>>().as_ref(), || {
        session.handshake()
    })?;
    Ok(session)
}

fn send(clock: &dyn Clock, session: &mut dyn Session, mut remaining: &[u8]) {
    while !remaining.is_empty() {
        let n = retry(clock, || session.write(remaining)).expect("TLS write");
        assert!(n > 0);
        remaining = &remaining[n..];
    }
    retry(clock, || session.flush()).expect("TLS flush");
}

fn request(
    clock: &dyn Clock,
    session: &mut dyn Session,
    name: &str,
    public: bool,
) -> (usize, usize) {
    let request_line = if public { "HEAD /" } else { "GET /probe" };
    let request = format!("{request_line} HTTP/1.1\r\nHost: {name}\r\nConnection: close\r\n\r\n");
    send(clock, session, request.as_bytes());

    let mut response = Vec::new();
    let mut buf = [0; 512];
    loop {
        let n = retry(clock, || session.read(&mut buf)).expect("TLS response");
        if n == 0 {
            break;
        }
        response.extend_from_slice(&buf[..n]);
        assert!(response.len() <= 16 * 1024, "HTTP header/body limit");
        if public && response.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    assert!(
        response.starts_with(b"HTTP/1.1 200 ") || response.starts_with(b"HTTP/1.0 200 "),
        "HTTP status"
    );
    let header = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP headers");
    if !public {
        assert!(
            &response[header + 4..] == b"agent-os https ok\n",
            "HTTP response body"
        );
    }
    retry(clock, || session.close()).expect("TLS close");
    (request.len(), response.len())
}

pub fn run(r: &Registry) {
    let config = r.require::<Arc<dyn BootConfig>>().as_ref();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let measure = r.require::<Arc<dyn Measurements>>();
    measure.enable(true);
    let key = config.get("MODEL_API_KEY");
    machine::print(format_args!(
        "tls-client: config present={} bytes={}\n",
        key.is_some(),
        key.map_or(0, str::len)
    ));

    let counts = if let Some(ip) = config.get("TLS_PUBLIC_IPV4") {
        assert!(
            config.get("TLS_CA_DER_BASE64").is_none() && config.get("TLS_CA_PEM").is_none(),
            "public probe requires built-in roots"
        );
        let address = ip
            .parse::<core::net::Ipv4Addr>()
            .expect("public IPv4")
            .octets();
        let mut s = open(r, PUBLIC, Endpoint { address, port: 443 }).expect("public TLS handshake");
        let counts = request(clock, s.as_mut(), PUBLIC, true);
        machine::print(format_args!(
            "tls-client: public host=example.com roots=webpki status=200\n"
        ));
        counts
    } else {
        use agent_base::sha256::{Digest, Sha256};
        let probe_key = key.expect("missing fixture credential");
        let digest = format!("{:x}", Sha256::digest(probe_key.as_bytes()));
        assert!(
            config.get("TLS_TEST_KEY_SHA256") == Some(&digest),
            "fixture credential mismatch"
        );
        let valid = local_port(config, "TLS_TEST_PORT");
        let wrong = local_port(config, "TLS_WRONG_PORT");
        let expired = local_port(config, "TLS_EXPIRED_PORT");
        let mut s = open(r, HOST, valid).expect("fixture TLS handshake");
        let counts = request(clock, s.as_mut(), HOST, false);
        machine::print(format_args!("tls-client: local status=200 body=ok\n"));
        drop(s);
        assert!(
            matches!(open(r, HOST, wrong), Err(TlsError::HostnameMismatch)),
            "expected hostname rejection"
        );
        machine::print(format_args!(
            "tls-client: reject hostname=HostnameMismatch\n"
        ));
        assert!(
            matches!(open(r, HOST, expired), Err(TlsError::InvalidCertificate)),
            "expected expired certificate rejection"
        );
        machine::print(format_args!(
            "tls-client: reject expired=InvalidCertificate\n"
        ));
        counts
    };
    report("tls-client", measure.as_ref(), counts);
}

fn report(scenario: &str, measure: &dyn Measurements, counts: (usize, usize)) {
    measure.enable(false);
    let batch = measure.drain(0, 2048);
    assert_eq!(batch.lost, 0);
    let mut handshakes = batch
        .records
        .iter()
        .filter(|rec| rec.kind == "tls.handshake.ns");
    let ns = handshakes.next().expect("handshake measurement").value;
    assert!(ns > 0 && handshakes.next().is_none());
    let total = |kind| {
        batch
            .records
            .iter()
            .filter(|rec| rec.kind == kind)
            .map(|rec| rec.value)
            .sum::<u64>()
    };
    let (written, read) = (total("tls.write.bytes"), total("tls.read.bytes"));
    assert_eq!((written, read), (counts.0 as u64, counts.1 as u64));
    machine::print(format_args!(
        "{scenario}: handshake_ns={ns} write_bytes={written} read_bytes={read}\n{scenario}: ok\n"
    ));
}
