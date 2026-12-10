use super::{Peer, WriteBuffer, flush};
use crate::websocket::{Frame, Message, Messages, Opcode, Peer as Sender};
use agent_base::sync::ThreadLock;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_http::{Error, ReadyWake, SocketMessage, WebSocket};
use iface_platform::Locked;
use iface_tcp::Interest;

const MAX_MESSAGE: usize = 256 * 1024;

pub(super) struct Socket {
    peer: Peer,
    messages: Messages,
    outgoing: Option<WriteBuffer>,
    send_storage: Vec<u8>,
    control: Option<WriteBuffer>,
    closing: bool,
    peer_close: Option<SocketMessage>,
    ended: bool,
    read_wake: Arc<ThreadLock<Option<ReadyWake>>>,
    write_wake: Arc<ThreadLock<Option<ReadyWake>>>,
}
impl Socket {
    pub(super) fn new(peer: Peer) -> Self {
        Self {
            peer,
            messages: Messages::new(MAX_MESSAGE),
            outgoing: None,
            send_storage: Vec::new(),
            control: None,
            closing: false,
            peer_close: None,
            ended: false,
            read_wake: Arc::new(ThreadLock::new(None)),
            write_wake: Arc::new(ThreadLock::new(None)),
        }
    }
    fn frame(opcode: Opcode, payload: &[u8]) -> Result<WriteBuffer, Error> {
        if payload.len() > MAX_MESSAGE {
            return Err(Error::InvalidRequest);
        }
        opcode
            .encode(true, payload, None)
            .map(WriteBuffer::new)
            .map_err(|_| Error::InvalidRequest)
    }
    fn data_frame(&mut self, opcode: Opcode, payload: &[u8]) -> Result<WriteBuffer, Error> {
        if payload.len() > MAX_MESSAGE {
            return Err(Error::InvalidRequest);
        }
        opcode
            .encode_into(true, payload, None, &mut self.send_storage)
            .map_err(|_| Error::InvalidRequest)?;
        Ok(WriteBuffer::new(core::mem::take(&mut self.send_storage)))
    }
    fn control(&mut self) -> Result<bool, Error> {
        if let Some(bytes) = &mut self.control {
            if self.outgoing.is_some() || !bytes.flush(self.peer.socket.as_mut())? {
                return Ok(false);
            }
            self.control = None;
        }
        Ok(true)
    }
}
impl WebSocket for Socket {
    fn read_waiters(&self) -> Option<usize> {
        Some(self.read_wake.with(|slot| usize::from(slot.is_some())))
    }

    fn notify_ready(&mut self, wake: ReadyWake) -> bool {
        if self.ended || self.peer_close.is_some() && self.control.is_none() {
            wake();
            return true;
        }
        let (interest, slot) = if self.control.is_some() || self.outgoing.is_some() {
            (Interest::Write, &self.write_wake)
        } else {
            (Interest::Read, &self.read_wake)
        };
        // Each half of the connection has one consumer. A later poll replaces
        // its callback while the first transport registration is still armed.
        if slot.with(|pending| pending.replace(wake)).is_some() {
            return true;
        }
        let weak = Arc::downgrade(slot);
        let armed = self.peer.socket.notify_ready(
            interest,
            Box::new(move || {
                if let Some(slot) = weak.upgrade()
                    && let Some(wake) = slot.with(Option::take)
                {
                    wake();
                }
            }),
        );
        if !armed {
            drop(slot.with(Option::take));
        }
        armed
    }

    fn receive(&mut self) -> Result<Option<SocketMessage>, Error> {
        if self.ended {
            return Err(Error::Closed);
        }
        if !self.control()? {
            return Ok(None);
        }
        if self.peer_close.is_some() {
            self.ended = true;
            return Ok(self.peer_close.take());
        }
        loop {
            let Some((frame, n)) = Frame::decode(&self.peer.buffered, Sender::Client, MAX_MESSAGE)
                .map_err(|_| Error::Protocol)?
            else {
                if self.peer.read()? {
                    continue;
                }
                return Ok(None);
            };
            self.peer.buffered.drain(..n);
            match self.messages.push(frame).map_err(|_| Error::Protocol)? {
                Some(Message::Text(text)) => return Ok(Some(SocketMessage::Text(text))),
                Some(Message::Binary(bytes)) => return Ok(Some(SocketMessage::Binary(bytes))),
                Some(Message::Ping(bytes)) => {
                    self.control = Some(Self::frame(Opcode::Pong, &bytes)?);
                    if !self.control()? {
                        return Ok(None);
                    }
                }
                Some(Message::Close(bytes)) => {
                    let (code, reason) = match bytes.as_slice() {
                        [hi, lo, rest @ ..] => (
                            Some(u16::from_be_bytes([*hi, *lo])),
                            String::from_utf8(rest.to_vec()).map_err(|_| Error::Protocol)?,
                        ),
                        _ => (None, String::new()),
                    };
                    if !self.closing {
                        self.control = Some(Self::frame(Opcode::Close, &bytes)?);
                    }
                    self.peer_close = Some(SocketMessage::Close { code, reason });
                    if self.control()? {
                        self.ended = true;
                        return Ok(self.peer_close.take());
                    } else {
                        return Ok(None);
                    }
                }
                Some(Message::Pong(_)) | None => {}
            }
        }
    }
    fn send(&mut self, message: &SocketMessage) -> Result<(), Error> {
        if self.ended || self.closing {
            return Err(Error::Closed);
        }
        if self.outgoing.is_none() {
            if !self.control()? {
                return Err(Error::Busy);
            }
            if self.peer_close.is_some() {
                return Err(Error::Closed);
            }
            self.outgoing = Some(match message {
                SocketMessage::Text(s) => self.data_frame(Opcode::Text, s.as_bytes())?,
                SocketMessage::Binary(bytes) => self.data_frame(Opcode::Binary, bytes)?,
                SocketMessage::Close { code, reason } => {
                    if code.is_none() && !reason.is_empty() {
                        return Err(Error::InvalidRequest);
                    }
                    let mut bytes = Vec::new();
                    if let Some(code) = code {
                        bytes.extend_from_slice(&code.to_be_bytes());
                        bytes.extend_from_slice(reason.as_bytes());
                    }
                    Self::frame(Opcode::Close, &bytes)?
                }
            });
        }
        flush(self.outgoing.as_mut().unwrap(), &mut self.peer)?;
        // Keep storage for successive small projections. A large display payload
        // should not hold its high-water allocation for the connection lifetime.
        let sent = self.outgoing.take().unwrap().into_bytes();
        if sent.capacity() <= 4096 {
            self.send_storage = sent;
        }
        self.closing = matches!(message, SocketMessage::Close { .. });
        Ok(())
    }
}
