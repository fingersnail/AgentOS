//! RFC 6455 server upgrade and base framing (no extensions negotiated).

use crate::http::{Framing, Request, Response, Version};
use alloc::{string::String, vec::Vec};
use base64::{Engine, engine::general_purpose::STANDARD};
use core::str;
use sha1::{Digest, Sha1};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    BadHandshake,
    BadFrame,
    BadUtf8,
    LimitExceeded,
}

pub fn accept(request: &Request) -> Result<Response, Error> {
    accept_with_protocol(request, None)
}

pub fn accept_with_protocol(
    request: &Request,
    subprotocol: Option<&str>,
) -> Result<Response, Error> {
    let headers = &request.headers;
    if request.version != Version::Http11
        || request.method != "GET"
        || headers
            .single("Host")
            .ok()
            .flatten()
            .is_none_or(|h| h.is_empty())
        || !headers.contains_token("Upgrade", b"websocket")
        || !headers.contains_token("Connection", b"upgrade")
        || headers.single("Sec-WebSocket-Version").ok().flatten() != Some(b"13")
        || !matches!(request.framing(), Ok(Framing::Empty | Framing::Length(0)))
    {
        return Err(Error::BadHandshake);
    }
    let key = headers
        .single("Sec-WebSocket-Key")
        .ok()
        .flatten()
        .ok_or(Error::BadHandshake)?;
    let mut nonce = [0u8; 16];
    if STANDARD.decode_slice(key, &mut nonce) != Ok(16) {
        return Err(Error::BadHandshake);
    }
    let digest = Sha1::new()
        .chain_update(key)
        .chain_update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
        .finalize();
    let mut response = Response::new(101, "Switching Protocols");
    for (name, value) in [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", &STANDARD.encode(digest)),
    ] {
        response
            .headers
            .append(name, value.as_bytes())
            .map_err(|_| Error::BadHandshake)?;
    }
    if let Some(protocol) = subprotocol {
        let offered = headers
            .values("Sec-WebSocket-Protocol")
            .flat_map(|v| v.split(|&b| b == b','))
            .any(|v| v.trim_ascii() == protocol.as_bytes());
        if !crate::http::token(protocol.as_bytes()) || !offered {
            return Err(Error::BadHandshake);
        }
        response
            .headers
            .append("Sec-WebSocket-Protocol", protocol.as_bytes())
            .map_err(|_| Error::BadHandshake)?;
    }
    Ok(response)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Peer {
    Client,
    Server,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opcode {
    Continuation = 0,
    Text = 1,
    Binary = 2,
    Close = 8,
    Ping = 9,
    Pong = 10,
}

impl Opcode {
    fn parse(code: u8) -> Result<Self, Error> {
        match code {
            0 => Ok(Self::Continuation),
            1 => Ok(Self::Text),
            2 => Ok(Self::Binary),
            8 => Ok(Self::Close),
            9 => Ok(Self::Ping),
            10 => Ok(Self::Pong),
            _ => Err(Error::BadFrame),
        }
    }
    fn check(self, fin: bool, len: u64) -> Result<(), Error> {
        if (self as u8) >= 8 && (!fin || len > 125) {
            Err(Error::BadFrame)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: Opcode,
    pub payload: Vec<u8>,
}

impl Frame {
    /// Retain input on None; on success remove exactly the returned byte count.
    pub fn decode(
        input: &[u8],
        peer: Peer,
        max_payload: usize,
    ) -> Result<Option<(Self, usize)>, Error> {
        if input.len() < 2 {
            return Ok(None);
        }
        let fin = input[0] & 0x80 != 0;
        let masked = input[1] & 0x80 != 0;
        if input[0] & 0x70 != 0 || masked != (peer == Peer::Client) {
            return Err(Error::BadFrame);
        }
        let opcode = Opcode::parse(input[0] & 0x0f)?;
        let code = input[1] & 0x7f;
        let (len, mut offset): (u64, usize) = match code {
            126 => {
                if input.len() < 4 {
                    return Ok(None);
                }
                let n = u16::from_be_bytes([input[2], input[3]]);
                if n < 126 {
                    return Err(Error::BadFrame);
                }
                (u64::from(n), 4)
            }
            127 => {
                let Some(field) = input.get(2..10) else {
                    return Ok(None);
                };
                let n = u64::from_be_bytes(field.try_into().map_err(|_| Error::BadFrame)?);
                if n <= u64::from(u16::MAX) || n >> 63 != 0 {
                    return Err(Error::BadFrame);
                }
                (n, 10)
            }
            n => (u64::from(n), 2),
        };
        opcode.check(fin, len)?;
        if len > max_payload as u64 {
            return Err(Error::LimitExceeded);
        }
        let mask = if masked {
            let Some(key) = input.get(offset..offset + 4) else {
                return Ok(None);
            };
            offset += 4;
            Some(key)
        } else {
            None
        };
        let end = offset
            .checked_add(len as usize)
            .ok_or(Error::LimitExceeded)?;
        let Some(data) = input.get(offset..end) else {
            return Ok(None);
        };
        let mut payload = data.to_vec();
        if let Some(key) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= key[i % 4];
            }
        }
        let frame = Self {
            fin,
            opcode,
            payload,
        };
        frame.opcode.validate_payload(frame.fin, &frame.payload)?;
        Ok(Some((frame, end)))
    }

    /// Server frames use None. A client must supply a fresh unpredictable mask per frame.
    pub fn encode(&self, mask: Option<[u8; 4]>) -> Result<Vec<u8>, Error> {
        self.opcode.encode(self.fin, &self.payload, mask)
    }
}

impl Opcode {
    fn validate_payload(self, fin: bool, payload: &[u8]) -> Result<(), Error> {
        if self == Opcode::Text && fin {
            str::from_utf8(payload).map_err(|_| Error::BadUtf8)?;
        }
        if self == Opcode::Close && !payload.is_empty() {
            let [hi, lo, reason @ ..] = payload else {
                return Err(Error::BadFrame);
            };
            let code = u16::from_be_bytes([*hi, *lo]);
            if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
                return Err(Error::BadFrame);
            }
            str::from_utf8(reason).map_err(|_| Error::BadUtf8)?;
        }
        Ok(())
    }

    pub(super) fn encode(
        self,
        fin: bool,
        payload: &[u8],
        mask: Option<[u8; 4]>,
    ) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.encode_into(fin, payload, mask, &mut out)?;
        Ok(out)
    }

    pub(super) fn encode_into(
        self,
        fin: bool,
        payload: &[u8],
        mask: Option<[u8; 4]>,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let len = payload.len() as u64;
        self.check(fin, len)?;
        self.validate_payload(fin, payload)?;
        out.clear();
        out.reserve(payload.len() + 14);
        out.push((if fin { 0x80 } else { 0 }) | self as u8);
        let flag = if mask.is_some() { 0x80 } else { 0 };
        match len {
            0..=125 => out.push(flag | len as u8),
            126..=65535 => {
                out.push(flag | 126);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            }
            _ => {
                out.push(flag | 127);
                out.extend_from_slice(&len.to_be_bytes());
            }
        }
        if let Some(key) = mask {
            out.extend_from_slice(&key);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        } else {
            out.extend_from_slice(payload);
        }
        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Vec<u8>),
}

pub struct Messages {
    max_message: usize,
    fragment: Option<(Opcode, Vec<u8>)>,
}

impl Messages {
    pub fn new(max_message: usize) -> Self {
        Self {
            max_message,
            fragment: None,
        }
    }

    /// Control frames are delivered immediately, even between data fragments.
    pub fn push(&mut self, frame: Frame) -> Result<Option<Message>, Error> {
        frame.opcode.check(frame.fin, frame.payload.len() as u64)?;
        frame.opcode.validate_payload(frame.fin, &frame.payload)?;
        let (opcode, data) = match frame.opcode {
            Opcode::Ping => return Ok(Some(Message::Ping(frame.payload))),
            Opcode::Pong => return Ok(Some(Message::Pong(frame.payload))),
            Opcode::Close => {
                self.fragment = None;
                return Ok(Some(Message::Close(frame.payload)));
            }
            Opcode::Continuation => {
                let (kind, mut data) = self.fragment.take().ok_or(Error::BadFrame)?;
                if frame.payload.len() > self.max_message - data.len() {
                    return Err(Error::LimitExceeded);
                }
                data.extend_from_slice(&frame.payload);
                (kind, data)
            }
            kind => {
                if self.fragment.is_some() {
                    return Err(Error::BadFrame);
                }
                if frame.payload.len() > self.max_message {
                    return Err(Error::LimitExceeded);
                }
                (kind, frame.payload)
            }
        };
        if !frame.fin {
            self.fragment = Some((opcode, data));
            return Ok(None);
        }
        if opcode == Opcode::Text {
            Ok(Some(Message::Text(
                String::from_utf8(data).map_err(|_| Error::BadUtf8)?,
            )))
        } else {
            Ok(Some(Message::Binary(data)))
        }
    }
}
