//! An isolated host echo service drives both transports over the guest NIC.
use iface_tcp::TcpStatus;
use agent_assembly::Registry;
use agent_base::machine;
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use iface_platform::{BootConfig, Clock, MemoryAccounting};
use iface_tcp::{Connection, Endpoint, Tcp, TcpError};
use iface_tls::{Session, Tls, TlsError};

const CHUNK: usize = 1024;
enum Transport {
    Tcp(Box<dyn Connection>),
    Tls(Box<dyn Session>),
}

fn tcp_io(result: Result<usize, TcpError>) -> usize {
    match result {
        Ok(n) => n,
        Err(TcpError::Busy) => 0,
        Err(e) => panic!("TCP echo: {e:?}"),
    }
}
fn tls_io(result: Result<usize, TlsError>) -> usize {
    match result {
        Ok(n) => n,
        Err(TlsError::Busy) => 0,
        Err(e) => panic!("TLS echo: {e:?}"),
    }
}

struct Flow {
    conn: Transport,
    sent: u64,
    received: u64,
    payload: [u8; CHUNK],
    ready: bool,
}
impl Flow {
    fn handshake(&mut self) {
        if let Transport::Tls(session) = &mut self.conn {
            match session.handshake() {
                Ok(()) => self.ready = true,
                Err(TlsError::Busy) => (),
                Err(e) => panic!("TLS handshake: {e:?}"),
            }
        }
    }
    fn exchange(&mut self) {
        if self.sent - self.received < 16 * CHUNK as u64 {
            let src = &self.payload[self.sent as usize % CHUNK..];
            self.sent += match &mut self.conn {
                Transport::Tcp(t) => tcp_io(t.write(src)),
                Transport::Tls(t) => tls_io(t.write(src)),
            } as u64;
        }
        let mut bytes = [0u8; CHUNK];
        let count = match &mut self.conn {
            Transport::Tcp(t) => tcp_io(t.read(&mut bytes)),
            Transport::Tls(t) => {
                if let Err(e) = t.flush() {
                    assert_eq!(e, TlsError::Busy);
                }
                tls_io(t.read(&mut bytes))
            }
        };
        let pos = self.received as usize % CHUNK;
        let first = count.min(CHUNK - pos);
        assert_eq!(&bytes[..first], &self.payload[pos..pos + first]);
        assert_eq!(&bytes[first..count], &self.payload[..count - first]);
        self.received += count as u64;
    }
}

pub fn run(r: &Registry) {
    let cfg = r.require::<Arc<dyn BootConfig>>();
    let n: usize = cfg.get("PROFILE_CONNECTIONS").unwrap().parse().unwrap();
    assert!(matches!(n, 1 | 128 | 1024 | 4096));
    let port = cfg.get("PROFILE_ECHO_PORT").unwrap().parse().unwrap();
    let tls = cfg.get("PROFILE_TRANSPORT") == Some("tls");
    let verify_echo = cfg.get("PROFILE_VERIFY_ECHO") == Some("1");
    let transport = if tls { "tls" } else { "tcp" };
    let addr = Endpoint {
        address: [10, 0, 2, 2],
        port,
    };
    let tcp = r.require::<Arc<dyn Tcp>>();
    let client = r.require::<Arc<dyn Tls>>();
    let stack = r.require::<Arc<dyn TcpStatus>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let memory = r.require::<Arc<dyn MemoryAccounting>>();
    // Reserve the driver's bookkeeping outside the measured interval.
    let mut connections = Vec::with_capacity(n);
    let mut flows: Vec<Flow> = Vec::with_capacity(n);
    let mut initial = vec![0u64; n];
    let before = memory.snapshot().heap_allocated_bytes;
    let start = clock.now_ns();
    for index in 0..n {
        match tcp.connect(addr) {
            Ok(conn) => connections.push(conn),
            Err(TcpError::Exhausted) => {
                machine::print(format_args!("connections-limit: n={n} opened={index}\n"));
                return;
            }
            Err(e) => panic!("open connection {index}: {e:?}"),
        }
    }
    while stack.established() != n {
        assert!(
            clock.now_ns() - start < 300_000_000_000,
            "TCP establishment timeout"
        );
    }
    let tcp_ns = clock.now_ns() - start;
    let connected = memory.snapshot().heap_allocated_bytes;
    machine::print(format_args!(
        "connections-established: n={n} transport={transport} tcp_ns={tcp_ns}\n"
    ));
    let start = clock.now_ns();
    for (index, conn) in connections.drain(..).enumerate() {
        let conn = if tls {
            Transport::Tls(client.connect("agent-os.test", conn).unwrap())
        } else {
            Transport::Tcp(conn)
        };
        flows.push(Flow {
            conn,
            ready: !tls,
            sent: 0,
            received: 0,
            payload: core::array::from_fn(|offset| {
                (if offset % 2 == 0 { index } else { index >> 8 }).wrapping_add(offset / 2) as u8
            }),
        });
    }
    if tls {
        while flows.iter().any(|f| !f.ready) {
            for f in flows.iter_mut().filter(|f| !f.ready) {
                f.handshake();
            }
            assert!(
                clock.now_ns() - start < 450_000_000_000,
                "TLS handshake timeout"
            );
        }
    }
    let tls_ns = if tls { clock.now_ns() - start } else { 0 };
    let handshake = memory.snapshot().heap_allocated_bytes;
    machine::print(format_args!(
        "connections-ready: n={n} transport={transport} tls_ns={tls_ns}\n"
    ));
    let start = clock.now_ns();
    while flows.iter().any(|f| f.received == 0) {
        for f in &mut flows {
            f.exchange();
        }
        assert!(
            clock.now_ns() - start < 300_000_000_000,
            "echo warmup timeout"
        );
    }
    for (base, f) in initial.iter_mut().zip(&flows) {
        *base = f.received;
    }
    let start = clock.now_ns();
    let mut sweeps = 0;
    // The profiler measures a fixed window. The functional scenario also waits
    // for one verified block per flow, bounded by its end-to-end deadline.
    while sweeps < 4
        || clock.now_ns() - start < 2_000_000_000
        || (verify_echo
            && flows
                .iter()
                .zip(&initial)
                .any(|(flow, &base)| flow.received - base < CHUNK as u64))
    {
        let (first, last) = flows.split_at_mut(sweeps % n);
        for f in last.iter_mut().chain(first) {
            f.exchange();
        }
        sweeps += 1;
    }
    let ns = clock.now_ns() - start;
    let mut total = 0u64;
    let mut squares = 0u128;
    let (mut min, mut max) = (u64::MAX, 0);
    for (f, &base) in flows.iter().zip(&initial) {
        let bytes = f.received - base;
        total += bytes;
        squares += u128::from(bytes).pow(2);
        min = min.min(bytes);
        max = max.max(bytes);
    }
    assert!(
        min > 0,
        "every live connection must deliver verified echo bytes"
    );
    let fairness_ppm = u128::from(total).pow(2) * 1_000_000 / (n as u128 * squares);
    let tcp_bytes = connected - before;
    let tls_bytes = if tls {
        handshake.saturating_sub(connected)
    } else {
        0
    };
    machine::print(format_args!(
        "connections-result: transport={transport} n={n} tcp_bytes={tcp_bytes} tls_bytes={tls_bytes} tcp_ns={tcp_ns} tls_ns={tls_ns} echo_bytes={total} io_ns={ns} min={min} max={max} fairness_ppm={fairness_ppm} sweeps={sweeps}\n"
    ));
}
