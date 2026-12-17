use super::*;
use crate::host::HostLock;
use crate::websocket::{Frame, Opcode, Peer as Sender};
use alloc::{string::String, vec};
use iface_http::SocketMessage;
use std::sync::Mutex;

const LOCAL: Endpoint = Endpoint {
    address: [127, 0, 0, 1],
    port: 8080,
};
#[derive(Default)]
struct Wire {
    input: VecDeque<u8>,
    output: Vec<u8>,
    busy: bool,
    waiters: Option<Vec<(Interest, ReadyWake)>>,
}
struct Socket(Arc<Mutex<Wire>>);
impl Connection for Socket {
    fn peer(&self) -> Endpoint {
        LOCAL
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TcpError> {
        let mut wire = self.0.lock().unwrap();
        if wire.input.is_empty() {
            return Err(TcpError::Busy);
        }
        let n = buf.len().min(wire.input.len());
        for slot in &mut buf[..n] {
            *slot = wire.input.pop_front().unwrap();
        }
        Ok(n)
    }
    fn write(&mut self, buf: &[u8]) -> Result<usize, TcpError> {
        let mut wire = self.0.lock().unwrap();
        wire.busy = !wire.busy;
        if wire.busy {
            return Err(TcpError::Busy);
        }
        let n = buf.len().min(5);
        wire.output.extend_from_slice(&buf[..n]);
        Ok(n)
    }
    fn notify_ready(&mut self, interest: Interest, wake: ReadyWake) -> bool {
        let mut wire = self.0.lock().unwrap();
        if let Some(waiters) = &mut wire.waiters {
            waiters.push((interest, wake));
            return true;
        }
        false
    }
    fn close(&mut self) -> Result<(), TcpError> {
        Ok(())
    }
}
struct Waiting(VecDeque<Box<dyn Connection>>);
impl Listener for Waiting {
    fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError> {
        Ok(self.0.pop_front())
    }
}
struct Network(Mutex<Option<Waiting>>);
impl Tcp for Network {
    fn connect(&self, _: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        Err(TcpError::Refused)
    }
    fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
        Ok(Box::new(self.0.lock().unwrap().take().unwrap()))
    }
}
fn wire(bytes: &[u8]) -> Arc<Mutex<Wire>> {
    Arc::new(Mutex::new(Wire {
        input: bytes.iter().copied().collect(),
        ..Wire::default()
    }))
}
fn server(wires: &[Arc<Mutex<Wire>>]) -> TcpServer<HostLock<ServerState>> {
    let waiting = Waiting(
        wires
            .iter()
            .map(|w| Box::new(Socket(w.clone())) as Box<dyn Connection>)
            .collect(),
    );
    TcpServer::new(
        Arc::new(Network(Mutex::new(Some(waiting)))),
        LOCAL,
        6,
        HostLock::<ServerState>::default(),
    )
}
fn retry<T>(mut f: impl FnMut() -> Result<T, Error>) -> T {
    for _ in 0..1024 {
        match f() {
            Ok(x) => return x,
            Err(Error::Busy) => (),
            Err(e) => panic!("{e:?}"),
        }
    }
    panic!("retry made no progress")
}
#[test]
fn slow_peer_does_not_hold_up_pipelined_requests_and_partial_replies() {
    let slow = wire(b"GET /slow");
    let fast=wire(b"POST /one HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n0\r\n\r\nGET /two HTTP/1.1\r\nHost: a\r\n\r\n");
    let server = server(&[slow.clone(), fast.clone()]);
    let mut one = server.accept().unwrap().unwrap();
    assert_eq!(one.request.body, b"one");
    let head = ResponseHead {
        status: 200,
        headers: vec![],
    };
    retry(|| one.responder.respond(&head, b"first"));
    assert_eq!(one.responder.respond(&head, b"first"), Err(Error::Closed));
    let mut two = server.accept().unwrap().unwrap();
    assert_eq!(two.request.target, "/two");
    retry(|| two.responder.respond(&head, b"second"));
    assert_eq!(&fast.lock().unwrap().output,b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirstHTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecond");
    slow.lock().unwrap().input.extend(b" HTTP/1.0\r\n\r\n");
    assert_eq!(server.accept().unwrap().unwrap().request.target, "/slow");
}
#[test]
fn upgrade_keeps_coalesced_frames_handles_control_and_resumes_short_writes() {
    let w=wire(b"GET /ws HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
    for (fin, opcode, payload) in [
        (false, Opcode::Text, &b"he"[..]),
        (true, Opcode::Ping, b"x"),
        (true, Opcode::Continuation, b"llo"),
        (true, Opcode::Close, &[3, 232]),
    ] {
        w.lock().unwrap().input.extend(
            Frame {
                fin,
                opcode,
                payload: payload.into(),
            }
            .encode(Some([4, 3, 2, 1]))
            .unwrap(),
        );
    }
    let server = server(core::slice::from_ref(&w));
    let mut incoming = server.accept().unwrap().unwrap();
    let mut ws = retry(|| incoming.responder.upgrade(None));
    let msg = retry(|| ws.receive()?.ok_or(Error::Busy));
    assert_eq!(msg, SocketMessage::Text("hello".into()));
    retry(|| ws.send(&msg));
    assert_eq!(
        retry(|| ws.receive()?.ok_or(Error::Busy)),
        SocketMessage::Close {
            code: Some(1000),
            reason: String::new()
        }
    );
    let output = &w.lock().unwrap().output;
    let (head, mut n) = Response::decode(output).unwrap().unwrap();
    assert_eq!(head.status, 101);
    for (kind, payload) in [
        (Opcode::Pong, &b"x"[..]),
        (Opcode::Text, b"hello"),
        (Opcode::Close, &[3, 232]),
    ] {
        let (frame, used) = Frame::decode(&output[n..], Sender::Server, 256)
            .unwrap()
            .unwrap();
        assert_eq!((frame.opcode, frame.payload.as_slice()), (kind, payload));
        n += used;
    }
    assert_eq!(n, output.len());
}

#[test]
fn listener_wakes_once_even_if_registration_reenters_accept() {
    struct Events {
        immediate: bool,
        pending: Arc<Mutex<Option<ReadyWake>>>,
    }
    impl Listener for Events {
        fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError> {
            assert!(self.pending.lock().unwrap().is_none());
            Ok(None)
        }
        fn notify_ready(&mut self, wake: ReadyWake) -> bool {
            if core::mem::take(&mut self.immediate) {
                wake();
            } else {
                assert!(self.pending.lock().unwrap().replace(wake).is_none());
            }
            true
        }
    }
    let server = Arc::new(server(&[]));
    let pending = Arc::new(Mutex::new(None));
    server.state.with(|s| {
        s.listener = Some(Box::new(Events {
            immediate: true,
            pending: pending.clone(),
        }))
    });
    let called = Arc::new(AtomicUsize::new(0));
    let consumer = || -> ReadyWake {
        let server = Arc::clone(&server);
        let called = called.clone();
        Box::new(move || {
            assert!(server.accept().unwrap().is_none());
            called.fetch_add(1, Ordering::Relaxed);
        })
    };
    assert!(server.notify_ready(consumer()));
    assert_eq!(called.load(Ordering::Relaxed), 1);
    assert!(server.accept().unwrap().is_none());
    assert!(server.notify_ready(consumer()));
    assert!(server.notify_ready(consumer()));
    assert!(server.accept().unwrap().is_none());
    let wake = pending.lock().unwrap().take().unwrap();
    wake();
    assert_eq!(called.load(Ordering::Relaxed), 2);
}

#[test]
fn a_peer_waking_during_registration_is_ready_once_and_other_peers_stay_parked() {
    struct Immediate(Socket);
    impl Connection for Immediate {
        fn peer(&self) -> Endpoint {
            LOCAL
        }
        fn read(&mut self, bytes: &mut [u8]) -> Result<usize, TcpError> {
            self.0.read(bytes)
        }
        fn write(&mut self, bytes: &[u8]) -> Result<usize, TcpError> {
            self.0.write(bytes)
        }
        fn close(&mut self) -> Result<(), TcpError> {
            Ok(())
        }
        fn notify_ready(&mut self, _: Interest, wake: ReadyWake) -> bool {
            self.0
                .0
                .lock()
                .unwrap()
                .input
                .extend(b"GET /sync HTTP/1.0\r\n\r\n");
            wake();
            true
        }
    }
    let idle = wire(b"");
    idle.lock().unwrap().waiters = Some(vec![]);
    let mut sockets: VecDeque<Box<dyn Connection>> = VecDeque::new();
    sockets.push_back(Box::new(Socket(idle.clone())));
    sockets.push_back(Box::new(Immediate(Socket(wire(b"")))));
    let server = TcpServer::new(
        Arc::new(Network(Mutex::new(Some(Waiting(sockets))))),
        LOCAL,
        2,
        HostLock::default(),
    );
    assert!(server.accept().unwrap().is_none());
    assert_eq!(server.accept().unwrap().unwrap().request.target, "/sync");
    for _ in 0..3 {
        assert!(server.accept().unwrap().is_none());
    }
    let wake = {
        let mut wire = idle.lock().unwrap();
        wire.input.extend(b"GET /later HTTP/1.0\r\n\r\n");
        let waiters = wire.waiters.as_mut().unwrap();
        assert_eq!(waiters.len(), 1);
        waiters.pop().unwrap().1
    };
    wake();
    assert_eq!(server.accept().unwrap().unwrap().request.target, "/later");
    assert!(server.accept().unwrap().is_none());
}

#[test]
fn binding_and_accepting_allow_concurrent_registration() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;
    struct Paused(Sender<()>, Mutex<Receiver<()>>);
    struct PausedListener(Arc<Paused>);
    impl Paused {
        fn pause(&self) {
            self.0.send(()).unwrap();
            self.1
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(4))
                .unwrap();
        }
    }
    impl Listener for PausedListener {
        fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError> {
            self.0.pause();
            Ok(None)
        }
    }
    struct Binding(Arc<Paused>);
    impl Tcp for Binding {
        fn connect(&self, _: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
            unreachable!()
        }
        fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
            self.0.pause();
            Ok(Box::new(PausedListener(self.0.clone())))
        }
    }
    let (started, entered) = channel();
    let (resume, gate) = channel();
    let server = Arc::new(TcpServer::new(
        Arc::new(Binding(Arc::new(Paused(started, Mutex::new(gate))))),
        LOCAL,
        1,
        HostLock::default(),
    ));
    let other = server.clone();
    let receiver = std::thread::spawn(move || assert!(other.accept().unwrap().is_none()));
    let calls = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        entered.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(server.accept().unwrap().is_none());
        let calls = calls.clone();
        assert!(server.notify_ready(Box::new(move || {
            calls.fetch_add(1, Ordering::Relaxed);
        })));
        resume.send(()).unwrap();
    }
    receiver.join().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn websocket_keeps_one_registration_per_direction() {
    let wire = wire(b"");
    wire.lock().unwrap().waiters = Some(Vec::new());
    let mut socket = ws::Socket::new(Peer {
        socket: Box::new(Socket(wire.clone())),
        buffered: vec![],
        count: Arc::new(AtomicUsize::new(1)),
        released: Arc::new(|| {}),
    });
    let fired = Arc::new(AtomicUsize::new(0));
    let arm = |socket: &mut ws::Socket, n| {
        let fired = fired.clone();
        assert!(socket.notify_ready(Box::new(move || {
            fired.store(n, Ordering::Relaxed);
        })));
    };
    for n in 1..=10_000 {
        arm(&mut socket, n);
    }
    assert_eq!(socket.read_waiters(), Some(1));
    let (interest, read) = wire
        .lock()
        .unwrap()
        .waiters
        .as_mut()
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(interest, Interest::Read);
    read();
    assert_eq!(socket.read_waiters(), Some(0));
    assert_eq!(fired.load(Ordering::Relaxed), 10_000);
    arm(&mut socket, 10_001);
    assert_eq!(
        socket.send(&SocketMessage::Text("pending".into())),
        Err(Error::Busy)
    );
    for n in 1..=10_000 {
        arm(&mut socket, n);
    }
    let waiters = wire.lock().unwrap().waiters.take().unwrap();
    assert_eq!(
        waiters.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        [Interest::Read, Interest::Write]
    );
    drop(socket);
    for (_, wake) in waiters {
        wake();
    }
    assert_eq!(fired.load(Ordering::Relaxed), 10_000);
}

#[test]
fn websocket_capacity_is_independent_of_http_and_recovers_on_close() {
    let upgrade = b"GET /ws HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    let denied = wire(upgrade);
    let mut server = server(&[
        wire(upgrade),
        denied.clone(),
        wire(b"GET /info HTTP/1.1\r\nHost: a\r\n\r\n"),
        wire(upgrade),
    ]);
    server.admission = Arc::new(Admission::new(
        ServerLimits {
            http_connections: 1,
            websocket_connections: 1,
            ..ServerLimits::default()
        },
        None,
    ));

    let mut first = server.accept().unwrap().unwrap();
    let socket = retry(|| first.responder.upgrade(None));
    assert_eq!(server.count.load(Ordering::Acquire), 0);

    let mut second = server.accept().unwrap().unwrap();
    for _ in 0..200 {
        match second.responder.upgrade(None) {
            Err(Error::Busy) => continue,
            Err(Error::Closed) => break,
            _ => panic!("full WebSocket pool accepted an upgrade"),
        }
    }
    assert!(denied.lock().unwrap().output.starts_with(b"HTTP/1.1 503 "));
    let ordinary = server.accept().unwrap().unwrap();
    assert_eq!(ordinary.request.target, "/info");
    drop(ordinary);
    drop(socket);

    let mut third = server.accept().unwrap().unwrap();
    drop(retry(|| third.responder.upgrade(None)));
}

#[test]
fn an_idle_keep_alive_releases_a_full_http_slot_on_its_deadline() {
    use core::sync::atomic::AtomicU64;
    struct Manual(AtomicU64);
    impl Clock for Manual {
        fn now_ns(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }
    let first = wire(b"GET /first HTTP/1.1\r\nHost: a\r\n\r\n");
    first.lock().unwrap().waiters = Some(Vec::new());
    let later = wire(b"GET /later HTTP/1.1\r\nHost: a\r\n\r\n");
    let clock = Arc::new(Manual(100.into()));
    let mut server = server(&[first.clone(), later]);
    server.admission = Arc::new(Admission::new(
        ServerLimits {
            http_connections: 1,
            keep_alive_idle_ms: 5,
            ..ServerLimits::default()
        },
        Some(clock.clone()),
    ));
    let mut one = server.accept().unwrap().unwrap();
    retry(|| {
        one.responder.respond(
            &ResponseHead {
                status: 200,
                headers: vec![],
            },
            b"hello",
        )
    });
    assert!(server.accept().unwrap().is_none());
    let deadline = 5_000_100;
    assert_eq!(server.next_idle_deadline_ns(), Some(deadline));
    clock.0.store(deadline - 1, Ordering::Relaxed);
    assert!(server.accept().unwrap().is_none());
    assert_eq!(server.count.load(Ordering::Acquire), 1);
    // The timer can run before the TCP readiness callback for these bytes.
    first.lock().unwrap().input.extend(b"GET /raced");
    clock.0.store(deadline, Ordering::Relaxed);
    assert!(server.accept().unwrap().is_none());
    assert_eq!(server.next_idle_deadline_ns(), None);
    assert_eq!(server.count.load(Ordering::Acquire), 1);
    let notifications = {
        let mut wire = first.lock().unwrap();
        wire.input.extend(b" HTTP/1.1\r\nHost: a\r\n\r\n");
        core::mem::take(wire.waiters.as_mut().unwrap())
    };
    for (_, wake) in notifications {
        wake();
    }
    let mut raced = server.accept().unwrap().unwrap();
    assert_eq!(raced.request.target, "/raced");
    retry(|| {
        raced.responder.respond(
            &ResponseHead {
                status: 200,
                headers: vec![],
            },
            b"ok",
        )
    });
    assert!(server.accept().unwrap().is_none());
    let next = server.next_idle_deadline_ns().unwrap();
    assert_eq!(next, deadline + 5_000_000);
    clock.0.store(next, Ordering::Relaxed);
    assert!(server.accept().unwrap().is_none());
    assert_eq!(server.next_idle_deadline_ns(), None);
    assert_eq!(server.count.load(Ordering::Acquire), 0);
    assert_eq!(server.accept().unwrap().unwrap().request.target, "/later");
}

#[test]
fn websocket_short_writes_cross_tcp_ring_without_losing_frames() {
    let wire = wire(b"");
    wire.lock().unwrap().waiters = Some(Vec::new());
    let mut socket = ws::Socket::new(Peer {
        socket: Box::new(Socket(wire.clone())),
        buffered: vec![],
        count: Arc::new(AtomicUsize::new(1)),
        released: Arc::new(|| {}),
    });
    // 64 frames including their headers occupy exactly 64 KiB. The wire
    // alternates Busy with five-byte writes, including mid-frame stalls.
    let frames: Vec<_> = (0..128u8)
        .map(|i| SocketMessage::Binary(vec![i; 1020]))
        .collect();
    let fired = Arc::new(AtomicUsize::new(0));
    for (i, msg) in frames.iter().enumerate() {
        let mut stalls = 0;
        while let Err(err) = socket.send(msg) {
            assert_eq!(err, Error::Busy);
            stalls += 1;
            assert!(stalls < 512);
            let flag = fired.clone();
            assert!(socket.notify_ready(Box::new(move || {
                flag.fetch_add(1, Ordering::Relaxed);
            })));
            let (interest, wake) = wire.lock().unwrap().waiters.as_mut().unwrap().pop().unwrap();
            assert_eq!(interest, Interest::Write);
            wake();
            assert_eq!(fired.swap(0, Ordering::Relaxed), 1);
        }
        assert_eq!(wire.lock().unwrap().output.len(), (i + 1) * 1024);
    }
    let output = &wire.lock().unwrap().output;
    for (data, expected) in output.chunks_exact(1024).zip(frames) {
        let (frame, used) = Frame::decode(data, Sender::Server, 1024).unwrap().unwrap();
        assert_eq!((frame.opcode, frame.fin, used), (Opcode::Binary, true, 1024));
        assert_eq!(SocketMessage::Binary(frame.payload), expected);
    }
}
