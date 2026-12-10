//! A single A lookup over a dedicated TCP connection to the configured resolver.
use super::{WriteBuffer, transport};
use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec, vec::Vec};
use core::net::Ipv4Addr;
use iface_http::Error;
use iface_platform::{Clock, Entropy};
use iface_tcp::{Connection, Endpoint, Tcp, TcpError};
use smoltcp::wire::{
    DnsFlags, DnsOpcode, DnsPacket, DnsQueryType, DnsQuestion, DnsRcode, DnsRecord, DnsRecordData,
    DnsRepr,
};

#[derive(Clone)]
pub(super) struct Resolver {
    pub server: Endpoint,
    pub entropy: Arc<dyn Entropy>,
    pub clock: Arc<dyn Clock>,
}

impl Resolver {
    pub fn start(&self, host: &str, tcp: &dyn Tcp) -> Result<Lookup, Error> {
        if host.len() > 253 {
            return Err(Error::InvalidRequest);
        }
        let mut labels = Vec::new();
        for label in host.split('.') {
            if label.is_empty()
                || label.len() > 63
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(Error::InvalidRequest);
            }
            labels.push(label.len() as u8);
            labels.extend(label.bytes());
        }
        labels.push(0);
        let mut bytes = [0; 2];
        self.entropy
            .fill(&mut bytes)
            .map_err(|_| Error::Transport)?;
        let id = u16::from_be_bytes(bytes);
        let repr = DnsRepr {
            transaction_id: id,
            opcode: DnsOpcode::Query,
            flags: DnsFlags::RECURSION_DESIRED,
            question: DnsQuestion {
                name: &labels,
                type_: DnsQueryType::A,
            },
        };
        let size = repr.buffer_len();
        let mut query = vec![0; size + 2];
        query[..2].copy_from_slice(&(size as u16).to_be_bytes());
        repr.emit(&mut DnsPacket::new_unchecked(&mut query[2..]));
        Ok(Lookup {
            id,
            host: host.into(),
            query: WriteBuffer::new(query),
            response: Vec::new(),
            clock: self.clock.clone(),
            deadline: self.clock.now_ns().saturating_add(8_000_000_000),
            socket: tcp.connect(self.server).map_err(transport)?,
        })
    }
}

pub(super) struct Lookup {
    id: u16,
    host: String,
    query: WriteBuffer,
    response: Vec<u8>,
    socket: Box<dyn Connection>,
    clock: Arc<dyn Clock>,
    deadline: u64,
}
impl Lookup {
    pub fn arm_ready(&mut self, wake: iface_tcp::ReadyWake) -> Option<u64> {
        let interest = if self.query.position < self.query.parts[0].len() {
            iface_tcp::Interest::Write
        } else {
            iface_tcp::Interest::Read
        };
        self.socket
            .notify_ready(interest, wake)
            .then_some(self.deadline)
    }

    pub fn poll(&mut self) -> Result<Option<Ipv4Addr>, Error> {
        if self.clock.now_ns() >= self.deadline {
            return Err(Error::Timeout);
        }
        if !self.query.flush(self.socket.as_mut())? {
            return Ok(None);
        }
        let mut buf = [0; 1024];
        match self.socket.read(&mut buf) {
            Ok(0) => return Err(Error::Closed),
            Err(TcpError::Busy) => return Ok(None),
            Err(e) => return Err(transport(e)),
            Ok(n) => self
                .response
                .extend_from_slice(buf.get(..n).ok_or(Error::Protocol)?),
        }
        let Some(prefix) = self.response.get(..2) else {
            return Ok(None);
        };
        let size = u16::from_be_bytes([prefix[0], prefix[1]]) as usize;
        let Some(packet) = self.response.get(2..size + 2) else {
            return Ok(None);
        };
        answer(packet, self.id, &self.host).map(Some)
    }
}

fn answer(bytes: &[u8], id: u16, host: &str) -> Result<Ipv4Addr, Error> {
    let p = DnsPacket::new_checked(bytes).map_err(|_| Error::Protocol)?;
    if p.transaction_id() != id
        || p.opcode() != DnsOpcode::Query
        || p.rcode() != DnsRcode::NoError
        || !p.flags().contains(DnsFlags::RESPONSE)
        || p.flags().contains(DnsFlags::TRUNCATED)
        || p.question_count() != 1
    {
        return Err(Error::Protocol);
    }
    let name = |bytes: &[u8]| -> Result<String, Error> {
        let mut s = String::new();
        for label in p.parse_name(bytes) {
            let b = label.map_err(|_| Error::Protocol)?;
            if !s.is_empty() {
                s.push('.');
            }
            s.push_str(core::str::from_utf8(b).map_err(|_| Error::Protocol)?);
            if s.len() > 253 {
                return Err(Error::Protocol);
            }
        }
        Ok(s.to_ascii_lowercase())
    };
    let (mut rest, q) = DnsQuestion::parse(p.payload()).map_err(|_| Error::Protocol)?;
    if name(q.name)? != host || q.type_ != DnsQueryType::A {
        return Err(Error::Protocol);
    }
    let mut addresses = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for _ in 0..p.answer_record_count() {
        let (tail, record) = DnsRecord::parse(rest).map_err(|_| Error::Protocol)?;
        rest = tail;
        match record.data {
            DnsRecordData::A(ip) => {
                addresses.entry(name(record.name)?).or_insert(ip);
            }
            DnsRecordData::Cname(target) => {
                aliases.insert(name(record.name)?, name(target)?);
            }
            _ => {}
        }
    }
    let mut current = host;
    for _ in 0..=aliases.len() {
        if let Some(ip) = addresses.get(current) {
            return Ok(*ip);
        }
        current = aliases.get(current).ok_or(Error::Transport)?;
    }
    Err(Error::Protocol)
}
