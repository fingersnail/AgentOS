//! HTTP/1.x wire framing for both ends of a byte stream. Head decoding returns
//! the exact prefix consumed. Feed the remainder to BodyDecoder and retain any
//! bytes past its end for the next message or an upgraded protocol.

use alloc::{format, string::String, vec::Vec};
use core::str;

mod body;
mod stream;
pub use body::{BodyDecoder, BodyEncoder};
pub use stream::ClientResponse;
pub(crate) use stream::HeadBuffer;

const MAX_HEAD: usize = 32 * 1024;
const MAX_FIELDS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    BadStartLine,
    BadHeader,
    BadFraming,
    UnsupportedTransferCoding,
    LimitExceeded,
    UnexpectedEof,
    OutOfMemory,
}

impl From<alloc::collections::TryReserveError> for Error {
    fn from(_: alloc::collections::TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Version {
    Http10,
    Http11,
}

impl Version {
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        match bytes {
            b"HTTP/1.1" => Ok(Self::Http11),
            b"HTTP/1.0" => Ok(Self::Http10),
            _ => Err(Error::BadStartLine),
        }
    }

    fn wire(self) -> &'static str {
        match self {
            Self::Http10 => "HTTP/1.0",
            Self::Http11 => "HTTP/1.1",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

pub(crate) fn token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(b))
}

fn field_value(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b == b'\t' || (b >= b' ' && b != 0x7f))
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = value {
        value = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = value {
        value = rest;
    }
    value
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Headers(Vec<(String, Vec<u8>)>);

impl Headers {
    pub fn append(&mut self, name: &str, value: &[u8]) -> Result<(), Error> {
        if !token(name.as_bytes()) || !field_value(value) {
            return Err(Error::BadHeader);
        }
        if self.0.len() >= MAX_FIELDS || name.len().saturating_add(value.len()) > MAX_HEAD {
            return Err(Error::LimitExceeded);
        }
        let value = trim_ows(value);
        let mut field_name = String::new();
        field_name.try_reserve_exact(name.len())?;
        field_name.push_str(name);
        let mut field_value = Vec::new();
        field_value.try_reserve_exact(value.len())?;
        field_value.extend_from_slice(value);
        self.0.try_reserve(1)?;
        self.0.push((field_name, field_value));
        Ok(())
    }

    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.0
            .iter()
            .filter_map(move |(key, val)| key.eq_ignore_ascii_case(name).then_some(val.as_slice()))
    }

    pub fn single<'a>(&'a self, name: &'a str) -> Result<Option<&'a [u8]>, Error> {
        let mut values = self.values(name);
        let first = values.next();
        if values.next().is_some() {
            Err(Error::BadHeader)
        } else {
            Ok(first)
        }
    }

    pub fn contains_token(&self, name: &str, token: &[u8]) -> bool {
        self.values(name)
            .flat_map(|val| val.split(|&b| b == b','))
            .any(|part| trim_ows(part).eq_ignore_ascii_case(token))
    }

    fn declared_framing(&self, version: Version) -> Result<Option<Framing>, Error> {
        // A single interpretation is essential when reusing a connection.
        let len = self
            .single("Content-Length")
            .map_err(|_| Error::BadFraming)?;
        let coding = self
            .single("Transfer-Encoding")
            .map_err(|_| Error::BadFraming)?;
        match (len, coding) {
            (Some(_), Some(_)) => Err(Error::BadFraming),
            (None, Some(val))
                if version == Version::Http11 && val.eq_ignore_ascii_case(b"chunked") =>
            {
                Ok(Some(Framing::Chunked))
            }
            (None, Some(_)) => Err(Error::UnsupportedTransferCoding),
            (Some(val), None) if !val.is_empty() && val.iter().all(u8::is_ascii_digit) => {
                let n = str::from_utf8(val)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or(Error::BadFraming)?;
                Ok(Some(Framing::Length(n)))
            }
            (Some(_), None) => Err(Error::BadFraming),
            (None, None) => Ok(None),
        }
    }

    fn persistent(&self, version: Version) -> bool {
        !self.contains_token("Connection", b"close")
            && (version == Version::Http11 || self.contains_token("Connection", b"keep-alive"))
    }

    fn encode(&self, mut start: Vec<u8>) -> Result<Vec<u8>, Error> {
        for (key, val) in &self.0 {
            if start.len() + key.len() + val.len() + 6 > MAX_HEAD {
                return Err(Error::LimitExceeded);
            }
            start.extend_from_slice(key.as_bytes());
            start.extend_from_slice(b": ");
            start.extend_from_slice(val);
            start.extend_from_slice(b"\r\n");
        }
        start.extend_from_slice(b"\r\n");
        Ok(start)
    }
}

fn split_field(line: &[u8]) -> Result<(&str, &[u8]), Error> {
    let colon = line
        .iter()
        .position(|&b| b == b':')
        .ok_or(Error::BadHeader)?;
    let (name, value) = (&line[..colon], &line[colon + 1..]);
    if !token(name) || !field_value(value) {
        return Err(Error::BadHeader);
    }
    Ok((str::from_utf8(name).map_err(|_| Error::BadHeader)?, value))
}

fn parse_head<T>(
    input: &[u8],
    parse: impl FnOnce(&[u8], Headers) -> Result<T, Error>,
) -> Result<Option<(T, usize)>, Error> {
    let prefix = &input[..input.len().min(MAX_HEAD)];
    let Some(end) = prefix.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if input.len() >= MAX_HEAD {
            Err(Error::LimitExceeded)
        } else {
            Ok(None)
        };
    };
    // Require CRLF throughout. Each line in this slice includes its CR.
    let mut lines = prefix[..end + 1].split(|&b| b == b'\n');
    let start = lines
        .next()
        .and_then(|l| l.strip_suffix(b"\r"))
        .ok_or(Error::BadStartLine)?;
    let mut headers = Headers::default();
    for line in lines {
        let (name, value) = split_field(line.strip_suffix(b"\r").ok_or(Error::BadHeader)?)?;
        headers.append(name, value)?;
    }
    Ok(Some((parse(start, headers)?, end + 4)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub version: Version,
    pub method: String,
    pub target: String,
    pub headers: Headers,
}

impl Request {
    pub fn new(method: &str, target: &str, host: &str) -> Result<Self, Error> {
        let mut headers = Headers::default();
        headers.append("Host", host.as_bytes())?;
        let request = Self {
            version: Version::Http11,
            method: method.into(),
            target: target.into(),
            headers,
        };
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> Result<(), Error> {
        if !token(self.method.as_bytes())
            || self.target.is_empty()
            || !self.target.as_bytes().iter().all(u8::is_ascii_graphic)
        {
            return Err(Error::BadStartLine);
        }
        if self.target.len().saturating_add(self.method.len()) > MAX_HEAD - 15 {
            return Err(Error::LimitExceeded);
        }
        let host = self.headers.single("Host")?;
        if host.is_some_and(|s| s.is_empty() || !s.iter().all(u8::is_ascii_graphic))
            || (self.version == Version::Http11 && host.is_none())
        {
            return Err(Error::BadHeader);
        }
        self.framing()?;
        Ok(())
    }

    pub fn framing(&self) -> Result<Framing, Error> {
        Ok(self
            .headers
            .declared_framing(self.version)?
            .unwrap_or(Framing::Empty))
    }

    pub fn keep_alive(&self) -> bool {
        self.headers.persistent(self.version)
    }

    /// Hand a server request to iface-http after its body has been decoded.
    /// Transfers every header in wire order, including repeated fields.
    pub fn into_iface_request(self, body: Vec<u8>) -> iface_http::Request {
        iface_http::Request {
            method: self.method,
            target: self.target,
            headers: self.headers.0,
            body,
        }
    }

    pub fn decode(input: &[u8]) -> Result<Option<(Self, usize)>, Error> {
        parse_head(input, |start, headers| {
            let line = str::from_utf8(start).map_err(|_| Error::BadStartLine)?;
            let (method, rest) = line.split_once(' ').ok_or(Error::BadStartLine)?;
            let (target, version) = rest.split_once(' ').ok_or(Error::BadStartLine)?;
            let req = Self {
                version: Version::parse(version.as_bytes())?,
                method: method.into(),
                target: target.into(),
                headers,
            };
            req.validate()?;
            Ok(req)
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        self.headers.encode(
            format!(
                "{} {} {}\r\n",
                self.method,
                self.target,
                self.version.wire()
            )
            .into_bytes(),
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub version: Version,
    pub status: u16,
    pub reason: Vec<u8>,
    pub headers: Headers,
}

impl Response {
    pub fn new(status: u16, reason: &str) -> Self {
        Self {
            version: Version::Http11,
            status,
            reason: reason.as_bytes().to_vec(),
            headers: Headers::default(),
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if !(100..=599).contains(&self.status) || !field_value(&self.reason) {
            return Err(Error::BadStartLine);
        }
        if self.reason.len() > MAX_HEAD - 17 {
            return Err(Error::LimitExceeded);
        }
        let declared = self.headers.declared_framing(self.version)?;
        if (self.status < 200 || self.status == 204) && declared.is_some() {
            return Err(Error::BadFraming);
        }
        Ok(())
    }

    pub fn framing(&self, request_method: &str) -> Result<Framing, Error> {
        if request_method == "HEAD"
            || self.status < 200
            || matches!(self.status, 204 | 304)
            || (request_method == "CONNECT" && (200..300).contains(&self.status))
        {
            return Ok(Framing::Empty);
        }
        Ok(self
            .headers
            .declared_framing(self.version)?
            .unwrap_or(Framing::UntilClose))
    }

    /// Whether this response permits another HTTP message on this connection.
    /// The peer's request must also permit reuse, and its body must be drained.
    pub fn keep_alive(&self, request_method: &str) -> Result<bool, Error> {
        Ok(self.headers.persistent(self.version)
            && self.framing(request_method)? != Framing::UntilClose
            && self.status != 101
            && !(request_method == "CONNECT" && (200..300).contains(&self.status)))
    }

    pub fn decode(input: &[u8]) -> Result<Option<(Self, usize)>, Error> {
        parse_head(input, |start, headers| {
            let mut parts = start.splitn(3, |&b| b == b' ');
            let version = Version::parse(parts.next().ok_or(Error::BadStartLine)?)?;
            let code = parts.next().ok_or(Error::BadStartLine)?;
            if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
                return Err(Error::BadStartLine);
            }
            let status = u16::from(code[0] - b'0') * 100
                + u16::from(code[1] - b'0') * 10
                + u16::from(code[2] - b'0');
            let text = parts.next().ok_or(Error::BadStartLine)?;
            let mut reason = Vec::new();
            reason.try_reserve_exact(text.len())?;
            reason.extend_from_slice(text);
            let response = Self {
                version,
                status,
                reason,
                headers,
            };
            response.validate()?;
            Ok(response)
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut start = format!("{} {} ", self.version.wire(), self.status).into_bytes();
        start.extend_from_slice(&self.reason);
        start.extend_from_slice(b"\r\n");
        self.headers.encode(start)
    }
}

impl From<Response> for iface_http::ResponseHead {
    fn from(head: Response) -> Self {
        Self {
            status: head.status,
            headers: head.headers.0,
        }
    }
}

/// Encode an iface-http client request for a direct connection to its origin.
/// The HTTP layer supplies Host and body framing if the caller omits them.
pub(crate) fn origin(url: &str) -> Result<(&str, &str, &str), Error> {
    let (scheme, rest) = url.split_once("://").ok_or(Error::BadStartLine)?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.contains('#')
    {
        return Err(Error::BadStartLine);
    }
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    if authority.is_empty() || authority.contains('@') {
        return Err(Error::BadStartLine);
    }
    Ok((scheme, authority, path))
}

fn client_head(input: &iface_http::Request) -> Result<(Vec<u8>, Framing), Error> {
    let (_, authority, path) = origin(&input.target)?;
    let target = if path.starts_with('/') {
        path.into()
    } else {
        format!("/{path}")
    };
    let mut request = Request::new(&input.method, &target, authority)?;
    let mut supplied_host = false;
    for (name, value) in &input.headers {
        if name.eq_ignore_ascii_case("host") {
            if supplied_host || !value.eq_ignore_ascii_case(authority.as_bytes()) {
                return Err(Error::BadHeader);
            }
            supplied_host = true;
        } else {
            request.headers.append(name, value)?;
        }
    }
    if request.framing()? == Framing::Empty && (!input.body.is_empty() || input.method == "POST") {
        request
            .headers
            .append("Content-Length", format!("{}", input.body.len()).as_bytes())?;
    }
    Ok((request.encode()?, request.framing()?))
}

/// A length-delimited body can be written from its original allocation.
pub(crate) fn owned_client_request(
    input: &mut iface_http::Request,
) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let (mut head, framing) = client_head(input)?;
    match framing {
        Framing::Length(n) if n == input.body.len() as u64 => {
            Ok((head, core::mem::take(&mut input.body)))
        }
        Framing::Length(n) if n > input.body.len() as u64 => Err(Error::UnexpectedEof),
        Framing::Length(_) => Err(Error::BadFraming),
        _ => {
            let mut encoder = BodyEncoder::new(framing);
            encoder.write(&input.body, &mut head)?;
            encoder.finish(&mut head)?;
            Ok((head, Vec::new()))
        }
    }
}
