//! HTTP connection ownership passes from the accept queue to one responder.
//! A persistent socket returns to the queue only after its response is sent.
mod limits;
#[cfg(test)]
mod tests;
mod ws;
use crate::{
    client::{READ_SIZE, WriteBuffer, transport},
    http::{BodyDecoder, BodyEncoder, Framing, HeadBuffer, Request, Response, Version},
    websocket,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::ToString,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use iface_http::{Error, HttpServer, Incoming, ReadyWake, Responder, ResponseHead, WebSocket};
use iface_platform::{Clock, Locked};
use iface_tcp::{Connection, Endpoint, Interest, Listener, Tcp, TcpError};
use limits::Admission;
pub use limits::ServerLimits;

const MAX_BODY: usize = 128 * 1024;

struct Peer {
    socket: Box<dyn Connection>,
    buffered: Vec<u8>,
    count: Arc<AtomicUsize>,
    released: Arc<dyn Fn() + Send + Sync>,
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.socket.close();
        self.count.fetch_sub(1, Ordering::AcqRel);
        (self.released)();
    }
}
impl Peer {
    fn read(&mut self) -> Result<bool, Error> {
        let mut buf = [0; READ_SIZE];
        match self.socket.read(&mut buf) {
            Ok(0) => Err(Error::Closed),
            Ok(n) => {
                self.buffered
                    .extend_from_slice(buf.get(..n).ok_or(Error::Transport)?);
                Ok(true)
            }
            Err(TcpError::Busy) => Ok(false),
            Err(e) => Err(transport(e)),
        }
    }
}

struct Reading {
    idle_until: Option<u64>,
    fired: Arc<AtomicBool>,
    polling: bool,
    peer: Peer,
    head: HeadBuffer,
    body: Option<(Request, BodyDecoder, Vec<u8>)>,
}
impl Reading {
    fn new(peer: Peer) -> Self {
        Self {
            peer,
            idle_until: None,
            fired: Arc::new(AtomicBool::new(false)),
            polling: false,
            head: HeadBuffer::default(),
            body: None,
        }
    }
    fn poll(&mut self) -> Result<Option<(Request, Vec<u8>)>, Error> {
        if self.peer.buffered.is_empty() && !self.peer.read()? {
            return Ok(None);
        }
        self.idle_until = None;
        let buf = &mut self.peer.buffered;
        if self.body.is_none() {
            let (n, complete) = self.head.feed(buf).map_err(|_| Error::Protocol)?;
            buf.drain(..n);
            if !complete {
                return Ok(None);
            }
            let (req, _) = Request::decode(&self.head.take())
                .map_err(|_| Error::Protocol)?
                .ok_or(Error::Protocol)?;
            let framing = req.framing().map_err(|_| Error::Protocol)?;
            if matches!(framing, Framing::Length(n) if n > MAX_BODY as u64) {
                return Err(Error::Protocol);
            }
            self.body = Some((req, BodyDecoder::new(framing), Vec::new()));
        }
        let (_, decoder, body) = self.body.as_mut().unwrap();
        let mut oversize = false;
        let n = decoder
            .feed(buf, |bytes| {
                if bytes.len() > MAX_BODY - body.len() {
                    oversize = true;
                } else {
                    body.extend_from_slice(bytes);
                }
            })
            .map_err(|_| Error::Protocol)?;
        if oversize {
            return Err(Error::Protocol);
        }
        buf.drain(..n);
        Ok(if decoder.is_done() {
            self.body.take().map(|(req, _, bytes)| (req, bytes))
        } else {
            None
        })
    }
}

#[derive(Default)]
pub struct ServerState {
    listener: Option<Box<dyn Listener>>,
    listener_busy: bool,
    retry_accept: bool,
    listener_armed: bool,
    ready: VecDeque<Reading>,
    parked: BTreeMap<usize, Reading>,
    idle: BTreeSet<(u64, usize)>,
    polling: usize,
    changed: bool,
    wake: Option<ReadyWake>,
}

pub struct TcpServer<L> {
    tcp: Arc<dyn Tcp>,
    local: Endpoint,
    admission: Arc<Admission>,
    count: Arc<AtomicUsize>,
    state: Arc<L>,
    released: Arc<dyn Fn() + Send + Sync>,
}
impl<L: Locked<ServerState> + Send + Sync + 'static> TcpServer<L> {
    /// Bind on first accept so unrelated boot scenarios can use the same port.
    pub fn new(tcp: Arc<dyn Tcp>, local: Endpoint, limit: usize, state: L) -> Self {
        Self::with_limits(
            tcp,
            local,
            ServerLimits {
                listen_backlog: limit,
                http_connections: limit,
                ..ServerLimits::default()
            },
            None,
            state,
        )
    }

    pub fn with_limits(
        tcp: Arc<dyn Tcp>,
        local: Endpoint,
        limits: ServerLimits,
        clock: Option<Arc<dyn Clock>>,
        state: L,
    ) -> Self {
        let state = Arc::new(state);
        let weak = Arc::downgrade(&state);
        let released = Arc::new(move || {
            if let Some(state) = weak.upgrade() {
                changed(&*state);
            }
        });
        Self {
            tcp,
            local,
            admission: Arc::new(Admission::new(limits, clock)),
            count: Arc::new(AtomicUsize::new(0)),
            state,
            released,
        }
    }

    // Snapshot the read budget under the lock already protecting the accept queue.
    fn accept_connections(&self) -> Result<usize, Error> {
        let (slot, ready) = self.state.with(|s| {
            s.changed = false;
            if !s.idle.is_empty() {
                let now = self
                    .admission
                    .clock
                    .as_ref()
                    .expect("clock for idle HTTP")
                    .now_ns();
                while let Some(&(at, key)) = s.idle.first() {
                    if at > now {
                        break;
                    }
                    s.idle.pop_first();
                    if let Some(reader) = s.parked.remove(&key) {
                        // A last read lets arrived bytes win a race with idle expiry.
                        s.ready.push_back(reader);
                    }
                }
            }
            let slot = if s.listener_busy {
                s.retry_accept = true;
                None
            } else if !s.listener_armed
                && self.count.load(Ordering::Acquire) < self.admission.limits.http_connections
            {
                s.listener_busy = true;
                Some(s.listener.take())
            } else {
                None
            };
            (slot, s.ready.len())
        });
        let Some(mut listener) = slot else {
            return Ok(ready);
        };
        let mut accepted = VecDeque::new();
        let result = (|| {
            if listener.is_none() {
                listener = Some(
                    self.tcp
                        .listen(self.local, self.admission.limits.listen_backlog)
                        .map_err(transport)?,
                );
            }
            let listener = listener.as_mut().unwrap();
            while self.count.load(Ordering::Acquire) < self.admission.limits.http_connections {
                let Some(socket) = listener.accept().map_err(transport)? else {
                    break;
                };
                self.count.fetch_add(1, Ordering::AcqRel);
                accepted.push_back(Reading::new(Peer {
                    socket,
                    buffered: Vec::new(),
                    count: self.count.clone(),
                    released: self.released.clone(),
                }));
            }
            Ok(())
        })();
        let (wake, ready) = self.state.with(|s| {
            s.listener = listener;
            s.listener_busy = false;
            let retry = core::mem::take(&mut s.retry_accept);
            let received = !accepted.is_empty();
            if s.ready.is_empty() {
                core::mem::swap(&mut s.ready, &mut accepted);
            } else {
                s.ready.append(&mut accepted);
            }
            let wake = if retry || received && s.wake.is_some() {
                s.changed = true;
                s.wake.take()
            } else {
                None
            };
            (wake, s.ready.len())
        });
        if let Some(wake) = wake {
            wake();
        }
        result.map(|()| ready)
    }

    fn park(&self, mut reader: Reading) {
        // The token stays alive across registration. Both publication and the
        // one-shot callback hold the queue lock when deciding who enqueues it.
        let fired = reader.fired.clone();
        let key = Arc::as_ptr(&fired) as usize;
        fired.store(false, Ordering::Relaxed);
        let weak = Arc::downgrade(&self.state);
        let armed = reader.peer.socket.notify_ready(
            Interest::Read,
            Box::new(move || {
                let Some(state) = weak.upgrade() else { return };
                let wake = state.with(|s| {
                    fired.store(true, Ordering::Relaxed);
                    let parked = s.parked.remove(&key)?;
                    if let Some(at) = parked.idle_until {
                        s.idle.remove(&(at, key));
                    }
                    s.ready.push_back(parked);
                    s.changed = true;
                    s.wake.take()
                });
                if let Some(wake) = wake {
                    wake();
                }
            }),
        );
        let wake = self.state.with(|s| {
            if reader.fired.load(Ordering::Relaxed) {
                s.ready.push_back(reader);
                s.changed = true;
                s.wake.take()
            } else if armed {
                if let Some(at) = reader.idle_until {
                    s.idle.insert((at, key));
                }
                s.parked.insert(key, reader);
                None
            } else {
                reader.polling = true;
                s.polling += 1;
                s.ready.push_back(reader);
                s.wake.take()
            }
        });
        if let Some(wake) = wake {
            wake();
        }
    }
}
fn changed<L: Locked<ServerState>>(state: &L) {
    signal(state, false)
}
fn signal<L: Locked<ServerState>>(state: &L, listener: bool) {
    if let Some(wake) = state.with(|s| {
        if listener {
            s.listener_armed = false;
        }
        s.changed = true;
        s.wake.take()
    }) {
        wake();
    }
}

impl<L: Locked<ServerState> + Send + Sync + 'static> HttpServer for TcpServer<L> {
    fn notify_ready(&self, wake: ReadyWake) -> bool {
        let mut immediate = None;
        let mut listener = None;
        let covered = self.state.with(|s| {
            if s.changed || s.ready.len() > s.polling {
                immediate = Some(wake);
                return true;
            }
            s.wake = Some(wake);
            let peers_armed = s.polling == 0;
            if self.count.load(Ordering::Acquire) >= self.admission.limits.http_connections
                || s.listener_armed
            {
                return peers_armed;
            }
            if s.listener_busy {
                s.retry_accept = true;
                return peers_armed;
            }
            listener = s.listener.take();
            if listener.is_some() {
                s.listener_busy = true;
                s.listener_armed = true;
            }
            peers_armed && listener.is_some()
        });
        if let Some(wake) = immediate {
            wake();
        }
        let Some(mut listener) = listener else {
            return covered;
        };
        // An immediately ready listener can synchronously call back into accept.
        // Give it exclusive ownership outside the lock, then replay a racing accept.
        let weak = Arc::downgrade(&self.state);
        let armed = listener.notify_ready(Box::new(move || {
            if let Some(state) = weak.upgrade() {
                signal(&*state, true);
            }
        }));
        let retry = self.state.with(|s| {
            s.listener = Some(listener);
            s.listener_busy = false;
            s.listener_armed &= armed;
            core::mem::take(&mut s.retry_accept)
        });
        if retry {
            changed(&*self.state);
        }
        covered && armed
    }

    fn next_idle_deadline_ns(&self) -> Option<u64> {
        self.state.with(|s| s.idle.first().map(|&(at, _)| at))
    }

    fn accept(&self) -> Result<Option<Incoming>, Error> {
        // Poll each candidate at most once on this pass. Event-backed idle
        // sockets stay in parked until their own callback publishes them.
        let candidates = self.accept_connections()?;
        for _ in 0..candidates {
            let reader = self.state.with(|s| {
                let mut reader = s.ready.pop_front()?;
                if core::mem::take(&mut reader.polling) {
                    s.polling -= 1;
                }
                Some(reader)
            });
            let Some(mut reader) = reader else { break };
            match reader.poll() {
                Ok(Some((head, body))) => {
                    let request = head.clone().into_iface_request(body);
                    return Ok(Some(Incoming {
                        request,
                        responder: Box::new(Reply {
                            admission: self.admission.clone(),
                            head,
                            peer: Some(reader.peer),
                            output: None,
                            state: self.state.clone(),
                        }),
                    }));
                }
                Ok(None)
                    if reader.idle_until.is_some_and(|at| {
                        self.admission
                            .clock
                            .as_ref()
                            .is_some_and(|clock| clock.now_ns() >= at)
                    }) =>
                {
                    continue;
                }
                Ok(None) => self.park(reader),
                Err(_) => continue,
            }
        }
        Ok(None)
    }
}

enum Sending {
    Response {
        bytes: WriteBuffer,
        persistent: bool,
    },
    Upgrade(WriteBuffer),
    RefuseUpgrade(WriteBuffer),
}
struct Reply<L> {
    admission: Arc<Admission>,
    head: Request,
    peer: Option<Peer>,
    output: Option<Sending>,
    state: Arc<L>,
}

fn response_bytes(
    req: &Request,
    head: &ResponseHead,
    body: &[u8],
) -> Result<(Vec<u8>, bool), Error> {
    if head.status < 200 {
        return Err(Error::InvalidRequest);
    }
    let reason = match head.status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        426 => "Upgrade Required",
        500 => "Internal Server Error",
        _ => "",
    };
    let mut response = Response::new(head.status, reason);
    response.version = req.version;
    for (key, value) in &head.headers {
        response
            .headers
            .append(key, value)
            .map_err(|_| Error::InvalidRequest)?;
    }
    let missing_length = response
        .headers
        .single("Content-Length")
        .map_err(|_| Error::InvalidRequest)?
        .is_none();
    if missing_length
        && response
            .headers
            .single("Transfer-Encoding")
            .map_err(|_| Error::InvalidRequest)?
            .is_none()
        && !matches!(head.status, 204 | 304)
    {
        response
            .headers
            .append("Content-Length", body.len().to_string().as_bytes())
            .map_err(|_| Error::InvalidRequest)?;
    }
    if !req.keep_alive() && !response.headers.contains_token("Connection", b"close") {
        response
            .headers
            .append("Connection", b"close")
            .map_err(|_| Error::InvalidRequest)?;
    } else if req.keep_alive()
        && req.version == Version::Http10
        && !response.headers.contains_token("Connection", b"close")
    {
        response
            .headers
            .append("Connection", b"keep-alive")
            .map_err(|_| Error::InvalidRequest)?;
    }
    let keep = req.keep_alive()
        && response
            .keep_alive(&req.method)
            .map_err(|_| Error::InvalidRequest)?;
    let mut bytes = response.encode().map_err(|_| Error::InvalidRequest)?;
    let mut encoder = BodyEncoder::new(
        response
            .framing(&req.method)
            .map_err(|_| Error::InvalidRequest)?,
    );
    encoder
        .write(body, &mut bytes)
        .and_then(|()| encoder.finish(&mut bytes))
        .map_err(|_| Error::InvalidRequest)?;
    Ok((bytes, keep))
}
fn flush(bytes: &mut WriteBuffer, peer: &mut Peer) -> Result<(), Error> {
    if bytes.flush(peer.socket.as_mut())? {
        Ok(())
    } else {
        Err(Error::Busy)
    }
}
impl<L: Locked<ServerState> + Send + Sync> Responder for Reply<L> {
    fn notify_ready(&mut self, wake: ReadyWake) -> bool {
        if let Some(peer) = self.peer.as_mut() {
            peer.socket.notify_ready(Interest::Write, wake)
        } else {
            wake();
            true
        }
    }

    fn respond(&mut self, head: &ResponseHead, body: &[u8]) -> Result<(), Error> {
        let peer = self.peer.as_mut().ok_or(Error::Closed)?;
        if self.output.is_none() {
            let (wire, persistent) = response_bytes(&self.head, head, body)?;
            self.output = Some(Sending::Response {
                bytes: WriteBuffer::new(wire),
                persistent,
            });
        }
        let Some(Sending::Response { bytes, persistent }) = &mut self.output else {
            return Err(Error::InvalidRequest);
        };
        flush(bytes, peer)?;
        let peer = self.peer.take().unwrap();
        if *persistent {
            let mut reader = Reading::new(peer);
            if reader.peer.buffered.is_empty() {
                reader.idle_until = self.admission.idle_deadline();
            }
            self.state.with(|s| s.ready.push_back(reader));
            changed(&*self.state);
        }
        Ok(())
    }
    fn upgrade(&mut self, protocol: Option<&str>) -> Result<Box<dyn WebSocket>, Error> {
        let peer = self.peer.as_mut().ok_or(Error::Closed)?;
        if self.output.is_none() {
            let head = websocket::accept_with_protocol(&self.head, protocol)
                .map_err(|_| Error::InvalidRequest)?;
            let wire = head.encode().map_err(|_| Error::Protocol)?;
            self.output = Some(if self.admission.upgrade(peer) {
                Sending::Upgrade(WriteBuffer::new(wire))
            } else {
                let response = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                Sending::RefuseUpgrade(WriteBuffer::new(response.to_vec()))
            });
        }
        match self.output.as_mut() {
            Some(Sending::Upgrade(bytes)) => {
                flush(bytes, peer)?;
                Ok(Box::new(ws::Socket::new(self.peer.take().unwrap())))
            }
            Some(Sending::RefuseUpgrade(bytes)) => {
                flush(bytes, peer)?;
                drop(self.peer.take());
                Err(Error::Closed)
            }
            _ => Err(Error::InvalidRequest),
        }
    }
}
