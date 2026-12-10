use super::*;
use alloc::collections::VecDeque;
use core::sync::atomic::AtomicU64;
use iface_net::NetworkError;
use iface_platform::PlatformError;

struct Port {
    clock: Arc<Source>,
    mac: [u8; 6],
    input: Arc<ThreadLock<VecDeque<Vec<u8>>>>,
    output: Arc<ThreadLock<VecDeque<Vec<u8>>>>,
}
impl NetworkDevice for Port {
    fn generation(&self) -> u64 {
        self.clock.now_ns()
    }
    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }
    fn mtu(&self) -> usize {
        1500
    }
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError> {
        self.output.with(|q| q.push_back(frame.to_vec()));
        Ok(())
    }
    fn receive(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        Ok(self.input.with(|q| q.pop_front()).map(|frame| {
            dst[..frame.len()].copy_from_slice(&frame);
            frame.len()
        }))
    }
}
#[derive(Default)]
struct Source(AtomicU64);
impl Clock for Source {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
impl Entropy for Source {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        bytes.fill(7);
        Ok(())
    }
}

struct Peers {
    source: Arc<Source>,
    a: Arc<Service>,
    b: Arc<Service>,
    listener: Box<dyn Listener>,
    sender: Box<dyn Connection>,
    receiver: Box<dyn Connection>,
    wire: [Arc<ThreadLock<VecDeque<Vec<u8>>>>; 2],
}

fn advance(source: &Source, a: &Service, b: &Service, ns: u64) {
    source.0.fetch_add(ns, Ordering::Relaxed);
    a.poll("test");
    b.poll("test");
}

fn connected(limit: usize) -> Peers {
    let left = Arc::new(ThreadLock::new(VecDeque::new()));
    let right = Arc::new(ThreadLock::new(VecDeque::new()));
    let source = Arc::new(Source::default());
    let build = |id, input, output| {
        Service::new(
            Arc::new(Port {
                clock: source.clone(),
                mac: [2, 0, 0, 0, 0, id],
                input,
                output,
            }),
            source.clone(),
            source.as_ref(),
            limit,
        )
    };
    let a = build(1, left.clone(), right.clone());
    let b = build(2, right.clone(), left.clone());
    let address: Ipv4Address = [10, 0, 2, 2].into();
    b.protocol.with(|s| {
        s.link.interface().update_ip_addrs(|v| {
            v[0] = Ipv4Cidr::new(address, 24).into();
        })
    });
    let mut listener = TcpService(b.clone())
        .listen(
            Endpoint {
                address: [0; 4],
                port: 8700,
            },
            1,
        )
        .unwrap();
    let sender = TcpService(a.clone())
        .connect(Endpoint {
            address: address.octets(),
            port: 8700,
        })
        .unwrap();
    for _ in 0..8 {
        advance(&source, &a, &b, 1_000_000);
    }
    let receiver = listener.accept().unwrap().unwrap();
    Peers {
        source,
        a,
        b,
        listener,
        sender,
        receiver,
        wire: [right, left],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkFault {
    Data,
    Ack,
    Reorder,
    TwoData,
}

fn tcp_frame(bytes: &[u8]) -> Option<(i32, usize, bool)> {
    use smoltcp::wire::{EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, TcpPacket};
    let eth = EthernetFrame::new_checked(bytes).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip.next_header() != IpProtocol::Tcp {
        return None;
    }
    let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
    Some((
        tcp.seq_number().0,
        tcp.payload().len(),
        tcp.ack() && !tcp.fin() && !tcp.syn() && !tcp.rst(),
    ))
}

#[test]
fn tcp_recovers_from_data_loss_ack_loss_reordering_and_two_adjacent_losses() {
    use alloc::collections::BTreeSet;
    for fault in [
        LinkFault::Data,
        LinkFault::Ack,
        LinkFault::Reorder,
        LinkFault::TwoData,
    ] {
        let mut peers = connected(1);
        // The 1 ms handshake selects smoltcp's 1 s minimum RTO. One wire
        // round trip takes one 5 ms poll quantum in this two-peer fixture.
        const STEP_NS: u64 = 5_000_000;
        const RTO_NS: u64 = 1_000_000_000;
        // With one segment, losing its ACK requires the retransmission timer.
        let size = if fault == LinkFault::Ack { 500 } else { 24000 };
        let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        assert_eq!(peers.sender.write(&data), Ok(size));
        let mut seen = BTreeSet::new();
        let mut delayed = None;
        let mut faults = 0;
        let mut retries = 0;
        let mut first_fault = None;
        let mut delivered = 0;
        let mut acks = 0;
        let mut recovery = None;
        let mut missing = BTreeSet::new();
        for _ in 0..300 {
            peers.source.0.fetch_add(STEP_NS, Ordering::Relaxed);
            let now = peers.source.now_ns();
            peers.a.poll("test");
            peers.wire[0].with(|q| {
                for frame in core::mem::take(q) {
                    if let Some((seq, len, _)) = tcp_frame(&frame) {
                        if len > 0 {
                            let first = seen.insert(seq);
                            retries += usize::from(!first);
                            let n = seen.len();
                            if first
                                && ((fault == LinkFault::Data && n == 2)
                                    || (fault == LinkFault::TwoData && (2..=3).contains(&n)))
                            {
                                first_fault.get_or_insert(now);
                                missing.insert(seq);
                                faults += 1;
                                continue;
                            }
                            if first && fault == LinkFault::Reorder && n == 2 {
                                first_fault.get_or_insert(now);
                                missing.insert(seq);
                                delayed = Some((seq, frame));
                                faults += 1;
                                continue;
                            }
                            delivered += 1;
                            if !first {
                                if delayed.as_ref().is_some_and(|(s, _)| *s == seq) {
                                    // Release the reordered original after fast retransmit or RTO.
                                    q.push_back(frame);
                                    q.push_back(delayed.take().unwrap().1);
                                    delivered += 1;
                                    if missing.remove(&seq) && missing.is_empty() {
                                        recovery = Some(now);
                                    }
                                    continue;
                                }
                                if missing.remove(&seq) && missing.is_empty() {
                                    recovery = Some(now);
                                }
                            }
                        }
                    }
                    q.push_back(frame);
                }
            });
            peers.b.poll("test");
            peers.wire[1].with(|q| {
                acks += q
                    .iter()
                    .filter(|f| matches!(tcp_frame(f), Some((_, 0, true))))
                    .count();
                if fault == LinkFault::Ack
                    && faults == 0
                    && let Some(i) = q
                        .iter()
                        .position(|f| matches!(tcp_frame(f), Some((_, 0, true))))
                {
                    q.remove(i);
                    first_fault = Some(now);
                    faults += 1;
                }
            });
            if peers.a.protocol.with(|s| {
                s.sockets
                    .channels()
                    .all(|(_, c)| c.with(|c| c.socket.send_queue() == 0))
            }) {
                if fault == LinkFault::Ack {
                    recovery = Some(now);
                }
                break;
            }
        }
        assert_eq!(
            faults,
            if fault == LinkFault::TwoData { 2 } else { 1 },
            "{fault:?}"
        );
        assert!(retries > 0, "{fault:?} never retried");
        let delay = recovery.unwrap() - first_fault.unwrap();
        assert!(
            delay <= RTO_NS + STEP_NS,
            "{fault:?} recovery took {delay} ns"
        );
        assert!(
            acks <= delivered + 1,
            "{fault:?} generated {acks} ACKs for {delivered} deliveries"
        );
        assert!(
            peers.a.protocol.with(|s| s
                .sockets
                .channels()
                .all(|(_, c)| c.with(|c| c.socket.send_queue() == 0))),
            "{fault:?} never acknowledged"
        );
        let mut received = vec![0; size];
        assert_eq!(peers.receiver.read(&mut received), Ok(size), "{fault:?}");
        assert_eq!(received, data, "{fault:?}");
        assert_eq!(peers.receiver.read(&mut [0]), Err(TcpError::Busy));
    }
}

#[test]
fn native_window_delivers_all_accepted_bytes_before_fin() {
    let Peers {
        source,
        a,
        b,
        mut listener,
        mut sender,
        mut receiver,
        ..
    } = connected(1);
    let tick = || advance(&source, &a, &b, 1_000_000);
    assert!(listener.accept().unwrap().is_none());
    assert_eq!(b.protocol.with(|s| s.capacity.live), 1);
    let queued = |stack: &Service| {
        stack.protocol.with(|s| {
            s.sockets
                .channels()
                .next()
                .unwrap()
                .1
                .with(|c| (c.socket.recv_queue(), c.socket.send_queue()))
        })
    };
    let bytes: Vec<_> = (0..60000).map(|i| (i % 251) as u8).collect();
    assert_eq!(sender.write(&bytes), Ok(bytes.len()));
    assert_eq!(queued(&a).1, bytes.len());
    sender.close().unwrap();
    assert_eq!(sender.write(b"late"), Err(TcpError::Closed));
    drop(sender);
    for _ in 0..200 {
        tick();
    }
    assert_eq!(queued(&b).0, bytes.len());
    let mut output = Vec::new();
    let mut eof = false;
    for _ in 0..200 {
        tick();
        let mut buf = [0; 823];
        match receiver.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(TcpError::Busy) => (),
            Err(e) => panic!("TCP receive: {e:?}"),
        }
    }
    assert!(eof);
    assert_eq!(output, bytes);
    assert_eq!(queued(&b), (0, 0));
    drop(listener);
    assert!(b.protocol.with(|s| s.capacity.occupied(8700)));
    drop(receiver);
    assert_eq!(b.protocol.with(|s| s.capacity.live), 0);
}

#[test]
fn acknowledged_probes_preserve_idle_stream_and_lost_peer_times_out() {
    let mut peers = connected(1);
    let Peers {
        source,
        a,
        b,
        sender,
        ..
    } = &mut peers;
    let mut byte = [0];
    for _ in 0..125 {
        advance(source, a, b, 1_000_000_000);
        assert_eq!(sender.read(&mut byte), Err(TcpError::Busy));
    }
    // Stop servicing the peer after clearing any in-flight probe ACK.
    advance(source, a, b, 1_000_000);
    a.poll("test");
    assert_eq!(sender.write(b"in flight"), Ok(9));
    a.poll("test"); // Transmit the queued bytes before advancing the protocol clock.
    for _ in 1..30 {
        source.0.fetch_add(1_000_000_000, Ordering::Relaxed);
        a.poll("test");
        assert_eq!(sender.read(&mut byte), Err(TcpError::Busy));
    }
    assert_eq!(sender.write(b"queued"), Ok(6));
    source.0.fetch_add(1_000_000_000, Ordering::Relaxed);
    a.poll("test");
    assert_eq!(sender.read(&mut byte), Err(TcpError::TimedOut));
    assert_eq!(sender.write(b"late"), Err(TcpError::TimedOut));
}

#[test]
fn reset_after_long_idle_is_reported_as_reset() {
    let mut peers = connected(1);
    for _ in 0..40 {
        advance(&peers.source, &peers.a, &peers.b, 1_000_000_000);
    }
    let (resets, wake) = counter();
    assert!(peers.sender.notify_ready(Interest::Read, wake));
    peers.b.protocol.with(|s| {
        let (id, ch) = s.sockets.channels().next().unwrap();
        ch.with(|c| c.socket.abort());
        // The injected local abort must post work just like a stream write or close.
        s.sockets.schedule(id);
    });
    peers.b.poll("test");
    peers.a.poll("test");
    assert_eq!(resets.load(Ordering::Relaxed), 1);
    assert_eq!(peers.sender.read(&mut [0]), Err(TcpError::Reset));
}

fn counter() -> (Arc<AtomicUsize>, ReadyWake) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    (
        count,
        Box::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        }),
    )
}

#[test]
fn registration_observes_the_level_and_wakes_only_the_matching_stream_once() {
    let mut peers = connected(4);
    let mut other_tx = TcpService(peers.a.clone())
        .connect(peers.sender.peer())
        .unwrap();
    let tick = || advance(&peers.source, &peers.a, &peers.b, 1_000_000);
    for _ in 0..8 {
        tick();
    }
    let mut other_rx = peers.listener.accept().unwrap().unwrap();
    let (first, wake) = counter();
    assert!(peers.receiver.notify_ready(Interest::Read, wake));
    let (second, wake) = counter();
    assert!(other_rx.notify_ready(Interest::Read, wake));
    assert_eq!(peers.sender.write(b"data"), Ok(4));
    for _ in 0..4 {
        tick();
    }
    assert_eq!(first.load(Ordering::Acquire), 1);
    assert_eq!(second.load(Ordering::Acquire), 0);
    let (immediate, wake) = counter();
    assert!(peers.receiver.notify_ready(Interest::Read, wake));
    assert_eq!(immediate.load(Ordering::Acquire), 1);
    other_tx.close().unwrap();
    for _ in 0..4 {
        tick();
    }
    assert_eq!(second.load(Ordering::Acquire), 1);
    assert_eq!(other_rx.read(&mut [0]), Ok(0));
    assert_eq!(first.load(Ordering::Acquire), 1);
}

#[test]
fn full_send_window_wakes_writer_after_peer_acknowledges() {
    let mut peers = connected(1);
    assert_eq!(peers.sender.write(&vec![7; TX_RING + 1]), Ok(TX_RING));
    assert_eq!(peers.sender.write(&[8]), Err(TcpError::Busy));
    let (count, wake) = counter();
    assert!(peers.sender.notify_ready(Interest::Write, wake));
    assert_eq!(count.load(Ordering::Relaxed), 0);
    for _ in 0..8 {
        advance(&peers.source, &peers.a, &peers.b, 1_000_000);
    }
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(peers.sender.write(&[8]), Ok(1));
}

#[test]
fn parked_listener_wakes_on_connect_and_close_once() {
    extern crate std;
    use std::{sync::mpsc, thread, time::Duration};
    let mut peers = connected(5);
    let address = peers.sender.peer();
    let (armed, registered) = mpsc::sync_channel(0);
    let (signal, wake) = mpsc::channel();
    let listener = &mut peers.listener;
    let a = &peers.a;
    let b = &peers.b;
    let source = &peers.source;
    thread::scope(|scope| {
        let server = scope.spawn(move || {
            assert!(listener.accept().unwrap().is_none());
            assert!(listener.notify_ready(Box::new(move || signal.send(()).unwrap())));
            armed.send(()).unwrap();
            wake.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(listener.accept().unwrap().is_some());
            assert!(wake.try_recv().is_err());
        });
        registered.recv().unwrap();
        let _client = TcpService(a.clone()).connect(address).unwrap();
        for _ in 0..8 {
            advance(source, a, b, 1_000_000);
        }
        server.join().unwrap();
    });
    let (closed, wake) = counter();
    assert!(peers.listener.notify_ready(wake));
    assert_eq!(closed.load(Ordering::Acquire), 0);
    drop(peers.listener);
    assert_eq!(closed.load(Ordering::Acquire), 1);
}

#[test]
fn listener_registration_observes_an_established_backlog_and_failure() {
    let mut peers = connected(6);
    let _second = TcpService(peers.a.clone())
        .connect(peers.sender.peer())
        .unwrap();
    for _ in 0..8 {
        advance(&peers.source, &peers.a, &peers.b, 1_000_000);
    }
    let (accepted, wake) = counter();
    assert!(peers.listener.notify_ready(wake));
    assert_eq!(accepted.load(Ordering::Acquire), 1);
    let _accepted = peers.listener.accept().unwrap().unwrap();
    let (waiting, wake) = counter();
    assert!(peers.listener.notify_ready(wake));
    peers.b.protocol.with(|s| s.failed = true);
    peers.b.poll("test");
    peers.b.poll("test");
    assert_eq!(waiting.load(Ordering::Acquire), 1);
    let (immediate, wake) = counter();
    assert!(peers.listener.notify_ready(wake));
    assert_eq!(immediate.load(Ordering::Acquire), 1);
}
