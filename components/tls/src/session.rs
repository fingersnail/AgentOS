use super::{Telemetry, tls_error};
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use iface_tcp::{Connection, Interest, ReadyWake, TcpError};
use iface_tls::{Session, TlsError};
use rustls::{
    client::UnbufferedClientConnection,
    unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus},
};

const LIMIT: usize = 128 * 1024;
const WRITE_CHUNK: usize = 16 * 1024;

fn transport(e: TcpError) -> TlsError {
    match e {
        TcpError::Busy => TlsError::Busy,
        TcpError::Closed => TlsError::Truncated,
        other => TlsError::Transport(other),
    }
}

// Ciphertext already produced by rustls stays here across partial TCP writes.
// rustls' TransmitTlsData is acknowledged only after every byte has been sent.
#[derive(Default)]
struct Wire {
    bytes: Vec<u8>,
    sent: usize,
}
impl Wire {
    fn flush(&mut self, socket: &mut dyn Connection) -> Result<(), TlsError> {
        let tail = &self.bytes[self.sent..];
        if !tail.is_empty() {
            let n = socket.write(tail).map_err(transport)?;
            if n == 0 || n > tail.len() {
                return Err(TlsError::Truncated);
            }
            agent_base::timing::mark("tls.wire.write", n as u64, 0);
            self.sent += n;
            if self.sent < self.bytes.len() {
                return Err(TlsError::Busy);
            }
        }
        self.bytes.clear();
        self.sent = 0;
        Ok(())
    }
    fn encrypt(
        &mut self,
        mut generate: impl FnMut(&mut [u8]) -> Result<usize, EncryptError>,
    ) -> Result<(), TlsError> {
        let count = match generate(&mut []) {
            Err(EncryptError::InsufficientSize(size)) if size.required_size <= LIMIT => {
                self.bytes.resize(size.required_size, 0);
                generate(&mut self.bytes).map_err(|_| TlsError::HandshakeFailed)?
            }
            Ok(0) => 0,
            _ => return Err(TlsError::HandshakeFailed),
        };
        self.bytes.truncate(count);
        Ok(())
    }
}

enum Operation<'a> {
    Handshake,
    Read(&'a mut [u8]),
    Write(&'a [u8]),
    Flush,
    Close,
}

pub struct Stream {
    socket: Box<dyn Connection>,
    conn: UnbufferedClientConnection,
    incoming: Vec<u8>,
    unread: core::ops::Range<usize>,
    received: u64,
    decoded: u64,
    delivered: u64,
    outgoing: Wire,
    plain: VecDeque<u8>,
    ready: bool,
    peer_closed: bool,
    sent_close: bool,
    closed: bool,
    error: Option<TlsError>,
    interest: Interest,
    local_ready: bool,
    start: Option<u64>,
    metrics: Telemetry,
}
impl Stream {
    pub fn new(
        socket: Box<dyn Connection>,
        conn: UnbufferedClientConnection,
        metrics: Telemetry,
        start: Option<u64>,
    ) -> Self {
        Self {
            socket,
            conn,
            incoming: Vec::new(),
            unread: 0..0,
            received: 0,
            decoded: 0,
            delivered: 0,
            outgoing: Wire::default(),
            plain: VecDeque::new(),
            ready: false,
            peer_closed: false,
            sent_close: false,
            closed: false,
            error: None,
            interest: Interest::ReadOrWrite,
            local_ready: false,
            start,
            metrics,
        }
    }
    fn receive(&mut self) -> Result<(), TlsError> {
        self.interest = Interest::Read;
        let offset = self.unread.len();
        let space = (LIMIT - offset).min(WRITE_CHUNK);
        if space == 0 {
            return Err(TlsError::HandshakeFailed);
        }
        // rustls processes any complete records in place. Move the trailing
        // partial record only when appending new ciphertext from the socket.
        if self.unread.start != 0 {
            self.incoming.copy_within(self.unread.clone(), 0);
            self.unread = 0..offset;
        }
        if self.incoming.len() < offset + space {
            self.incoming.resize(offset + space, 0);
        }
        let n = self
            .socket
            .read(&mut self.incoming[offset..offset + space])
            .map_err(transport)?;
        if n == 0 {
            return Err(TlsError::Truncated);
        }
        if n > space {
            return Err(TlsError::HandshakeFailed);
        }
        self.unread.end += n;
        if agent_base::timing::AVAILABLE {
            self.received += n as u64;
            agent_base::timing::mark("tcp.read", self.received, n as u64);
        }
        Ok(())
    }
    fn drive(&mut self, mut op: Operation<'_>) -> Result<usize, TlsError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        // Yield even if a peer continuously supplies processable records.
        for _ in 0..128 {
            if self.ready {
                match &mut op {
                    Operation::Read(dst) if !self.plain.is_empty() => {
                        let n = dst.len().min(self.plain.len());
                        let (front, back) = self.plain.as_slices();
                        let first = n.min(front.len());
                        dst[..first].copy_from_slice(&front[..first]);
                        dst[first..n].copy_from_slice(&back[..n - first]);
                        self.plain.drain(..n);
                        self.metrics.read(&mut self.delivered, n);
                        return Ok(n);
                    }
                    Operation::Read(_) if self.peer_closed => return Ok(0),
                    Operation::Write(_) if self.peer_closed || self.sent_close => {
                        return Err(TlsError::PeerClosed);
                    }
                    Operation::Handshake => return Ok(0),
                    _ => {}
                }
            }
            self.interest = Interest::Write;
            self.outgoing.flush(self.socket.as_mut())?;
            if matches!(op, Operation::Close) && self.sent_close {
                if !self.closed {
                    self.socket.close().map_err(transport)?;
                    self.closed = true;
                }
                return Ok(0);
            }
            if matches!(op, Operation::Flush) && self.ready {
                return Ok(0);
            }

            let begin = agent_base::timing::now();
            let UnbufferedStatus { mut discard, state } = self
                .conn
                .process_tls_records(&mut self.incoming[self.unread.clone()]);
            let mut need_input = false;
            let mut accepted = None;
            let mut established = false;
            match state.map_err(tls_error)? {
                ConnectionState::EncodeTlsData(mut e) => {
                    let size = match e.encode(&mut []) {
                        Err(EncodeError::InsufficientSize(s)) if s.required_size <= LIMIT => {
                            s.required_size
                        }
                        Ok(0) => 0,
                        _ => return Err(TlsError::HandshakeFailed),
                    };
                    if size != 0 {
                        self.outgoing.bytes.resize(size, 0);
                        let n = e
                            .encode(&mut self.outgoing.bytes)
                            .map_err(|_| TlsError::HandshakeFailed)?;
                        self.outgoing.bytes.truncate(n);
                    }
                }
                ConnectionState::TransmitTlsData(tx) => tx.done(),
                ConnectionState::BlockedHandshake => need_input = true,
                ConnectionState::ReadTraffic(mut rx) => {
                    let rec = rx
                        .next_record()
                        .ok_or(TlsError::HandshakeFailed)?
                        .map_err(tls_error)?;
                    discard += rec.discard;
                    if agent_base::timing::AVAILABLE {
                        self.decoded += rec.payload.len() as u64;
                        let end = self.received - self.unread.len() as u64 + discard as u64;
                        agent_base::timing::at(begin, "tls.decode", end, self.decoded);
                        agent_base::timing::mark("tls.record", end, self.decoded);
                    }
                    if self.plain.len() + rec.payload.len() > LIMIT {
                        return Err(TlsError::HandshakeFailed);
                    }
                    if self.ready
                        && let Operation::Read(out) = &mut op
                        && !rec.payload.is_empty()
                    {
                        let n = out.len().min(rec.payload.len());
                        out[..n].copy_from_slice(&rec.payload[..n]);
                        self.plain.extend(&rec.payload[n..]);
                        self.metrics.read(&mut self.delivered, n);
                        accepted = Some(n);
                    } else {
                        self.plain.extend(rec.payload);
                    }
                }
                ConnectionState::WriteTraffic(mut tx) => {
                    if !self.ready {
                        self.ready = true;
                        established = true;
                    }
                    match &op {
                        Operation::Read(_) => {
                            need_input = self.plain.is_empty() && !self.peer_closed
                        }
                        Operation::Write(src) if !self.peer_closed && !self.sent_close => {
                            let n = src.len().min(WRITE_CHUNK);
                            self.outgoing.encrypt(|buf| tx.encrypt(&src[..n], buf))?;
                            self.metrics.record("tls.write.bytes", n as u64);
                            accepted = Some(n);
                        }
                        Operation::Close => {
                            self.outgoing.encrypt(|buf| tx.queue_close_notify(buf))?;
                            self.sent_close = true;
                        }
                        _ => {}
                    }
                }
                ConnectionState::PeerClosed => self.peer_closed = true,
                ConnectionState::Closed if self.sent_close => self.peer_closed = true,
                _ => return Err(TlsError::HandshakeFailed),
            }
            if established && self.metrics.active() {
                self.report_handshake();
            }
            self.unread.start += discard;
            if let Some(n) = accepted {
                return Ok(n);
            }
            if need_input {
                self.receive()?;
            }
        }
        self.local_ready = true;
        self.interest = Interest::ReadOrWrite;
        Err(TlsError::Busy)
    }

    fn report_handshake(&self) {
        let (count, duration) =
            if self.conn.handshake_kind() == Some(rustls::HandshakeKind::Resumed) {
                ("tls.handshake.resumed.count", "tls.handshake.resumed.ns")
            } else {
                ("tls.handshake.full.count", "tls.handshake.full.ns")
            };
        self.metrics.record(count, 1);
        if let Some(start) = self.start {
            let elapsed = self.metrics.clock.now_ns().saturating_sub(start);
            self.metrics.record("tls.handshake.ns", elapsed);
            self.metrics.record(duration, elapsed);
        }
    }

    fn perform(&mut self, op: Operation<'_>) -> Result<usize, TlsError> {
        self.local_ready = false;
        let result = self.drive(op);
        if let Err(e) = result
            && !matches!(e, TlsError::Busy | TlsError::PeerClosed)
        {
            self.error = Some(e);
        }
        result
    }
}

impl Session for Stream {
    fn busy_interest(&self) -> Interest {
        self.interest
    }
    fn notify_ready(&mut self, interest: Interest, wake: ReadyWake) -> bool {
        if self.local_ready
            || self.closed
            || self.peer_closed
            || self.error.is_some()
            || (interest != Interest::Write && !self.plain.is_empty())
        {
            wake();
            return true;
        }
        self.socket.notify_ready(interest, wake)
    }
    fn handshake(&mut self) -> Result<(), TlsError> {
        self.perform(Operation::Handshake).map(|_| ())
    }
    fn flush(&mut self) -> Result<(), TlsError> {
        self.perform(Operation::Flush).map(|_| ())
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TlsError> {
        if dst.is_empty() {
            return Ok(0);
        }
        if self.closed && !self.peer_closed && self.plain.is_empty() {
            return Err(TlsError::Transport(TcpError::Closed));
        }
        self.perform(Operation::Read(dst))
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TlsError> {
        if src.is_empty() {
            return Ok(0);
        }
        self.perform(Operation::Write(src))
    }
    fn close(&mut self) -> Result<(), TlsError> {
        self.perform(Operation::Close).map(|_| ())
    }
}
