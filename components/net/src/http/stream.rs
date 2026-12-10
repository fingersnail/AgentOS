//! A response decoder for a live connection. Retains only partial headers and
//! chunk metadata between socket reads. Interim 1xx responses stay internal.
use super::{BodyDecoder, Error, MAX_HEAD, Response};
use alloc::{collections::VecDeque, string::String, vec::Vec};
use iface_http::ResponsePart;

#[derive(Default)]
pub(crate) struct HeadBuffer(Vec<u8>);

impl HeadBuffer {
    /// Consume through the blank line, stopping before the first body byte.
    pub(crate) fn feed(&mut self, input: &[u8]) -> Result<(usize, bool), Error> {
        for (i, &byte) in input.iter().enumerate() {
            if self.0.len() == MAX_HEAD {
                return Err(Error::LimitExceeded);
            }
            if self.0.len() == self.0.capacity() {
                self.0.try_reserve(1)?;
            }
            self.0.push(byte);
            if self.0.ends_with(b"\r\n\r\n") {
                return Ok((i + 1, true));
            }
        }
        Ok((input.len(), false))
    }

    pub(crate) fn take(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.0)
    }
}

enum State {
    Head(HeadBuffer),
    Body(BodyDecoder),
    Done,
}

enum Wire<'a> {
    Socket(&'a mut Vec<u8>),
    Borrowed(&'a [u8]),
}

impl Wire<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Socket(buffer) => buffer,
            Self::Borrowed(bytes) => bytes,
        }
    }
}

pub struct ClientResponse {
    method: String,
    state: State,
    reusable: bool,
}

impl ClientResponse {
    pub fn new(method: &str) -> Self {
        Self {
            method: method.into(),
            state: State::Head(HeadBuffer::default()),
            reusable: false,
        }
    }

    pub fn reusable(&self) -> bool {
        self.reusable && matches!(self.state, State::Done)
    }

    /// Append parts in contract order. Bytes after the end of this response
    /// remain in input; the return value identifies the precise boundary.
    pub fn feed(
        &mut self,
        input: &[u8],
        parts: &mut VecDeque<ResponsePart>,
    ) -> Result<usize, Error> {
        self.decode(Wire::Borrowed(input), parts)
    }

    /// Emit a body in the original socket allocation, stripping its framing
    /// in place. Reads containing just headers or metadata keep their buffer.
    pub(crate) fn feed_buffer(
        &mut self,
        input: &mut Vec<u8>,
        parts: &mut VecDeque<ResponsePart>,
    ) -> Result<usize, Error> {
        self.decode(Wire::Socket(input), parts)
    }

    fn decode(
        &mut self,
        mut wire: Wire<'_>,
        parts: &mut VecDeque<ResponsePart>,
    ) -> Result<usize, Error> {
        if wire.bytes().is_empty() || matches!(self.state, State::Done) {
            return Ok(0);
        }
        // One final head, one aggregated body, and one end per socket read.
        parts.try_reserve(3)?;
        let mut used = 0;
        let mut body = Vec::new();
        let mut body_len = 0;
        while used < wire.bytes().len() {
            match &mut self.state {
                State::Head(buffer) => {
                    let (n, complete) = buffer.feed(&wire.bytes()[used..])?;
                    used += n;
                    if !complete {
                        break;
                    }
                    let (response, _) =
                        Response::decode(&buffer.take())?.ok_or(Error::BadStartLine)?;
                    if response.status == 101 {
                        return Err(Error::BadFraming);
                    }
                    if response.status < 200 {
                        continue;
                    }
                    self.reusable = response.keep_alive(&self.method)?;
                    let decoder = BodyDecoder::new(response.framing(&self.method)?);
                    parts.push_back(ResponsePart::Head(response.into()));
                    if decoder.is_done() {
                        self.state = State::Done;
                    } else {
                        self.state = State::Body(decoder);
                    }
                }
                State::Body(decoder) => {
                    let (n, payload) = decoder.next_piece(&wire.bytes()[used..])?;
                    if payload {
                        match &mut wire {
                            Wire::Socket(bytes) if used != body_len => {
                                bytes.copy_within(used..used + n, body_len);
                            }
                            Wire::Socket(_) => {}
                            Wire::Borrowed(bytes) => {
                                body.try_reserve(n)?;
                                body.extend_from_slice(&bytes[used..used + n]);
                            }
                        }
                        body_len += n;
                    }
                    used += n;
                    if decoder.is_done() {
                        self.state = State::Done;
                    }
                }
                State::Done => break,
            }
        }
        if body_len != 0 {
            if let Wire::Socket(buffer) = wire {
                buffer.truncate(body_len);
                body = core::mem::take(buffer);
            }
            parts.push_back(ResponsePart::Body(body));
        }
        if matches!(self.state, State::Done) {
            parts.push_back(ResponsePart::End);
        }
        Ok(used)
    }

    pub fn eof(&mut self, parts: &mut VecDeque<ResponsePart>) -> Result<(), Error> {
        match &mut self.state {
            State::Head(_) => Err(Error::UnexpectedEof),
            State::Body(body) => {
                parts.try_reserve(1)?;
                body.eof()?;
                self.state = State::Done;
                parts.push_back(ResponsePart::End);
                Ok(())
            }
            State::Done => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_body_keeps_the_read_allocation_and_stops_at_the_response_boundary() {
        let mut response = ClientResponse::new("GET");
        let mut parts = VecDeque::new();
        let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n3\r\ntwo\r\n0\r\n\r\nNEXT".to_vec();
        let allocation = wire.as_ptr();
        let end = wire.len() - 4;
        assert_eq!(response.feed_buffer(&mut wire, &mut parts), Ok(end));
        assert_eq!(wire.capacity(), 0);
        assert!(matches!(parts.pop_front(), Some(ResponsePart::Head(h)) if h.status == 200));
        let Some(ResponsePart::Body(body)) = parts.pop_front() else {
            panic!("missing payload")
        };
        assert_eq!(body.as_ptr(), allocation);
        assert_eq!(body, b"onetwo");
        assert_eq!(parts.pop_front(), Some(ResponsePart::End));
        assert_eq!(response.feed(b"NEXT", &mut parts), Ok(0));
        response.eof(&mut parts).unwrap();
        assert!(parts.is_empty());
    }

    #[test]
    fn header_only_socket_read_reuses_its_buffer_for_a_full_body_page() {
        let mut response = ClientResponse::new("GET");
        let mut parts = VecDeque::new();
        let mut wire = Vec::with_capacity(4096);
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n");
        let allocation = wire.as_ptr();
        assert_eq!(response.feed_buffer(&mut wire, &mut parts), Ok(wire.len()));
        assert_eq!(wire.as_ptr(), allocation);
        wire.clear();
        wire.resize(4096, 11);
        assert_eq!(response.feed_buffer(&mut wire, &mut parts), Ok(4096));
        assert!(
            matches!(&parts[1], ResponsePart::Body(b) if b.as_ptr() == allocation && b.len() == 4096 && b.iter().all(|c| *c == 11))
        );
        assert_eq!(parts[2], ResponsePart::End);
    }

    #[test]
    fn interim_head_split_chunks_and_persistent_boundary() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n3\r\ntwo\r\n0\r\n\r\nnext";
        for step in [1, 17, wire.len()] {
            let mut decoder = ClientResponse::new("POST");
            let mut parts = VecDeque::new();
            let mut used = 0;
            for chunk in wire.chunks(step) {
                used += decoder.feed(chunk, &mut parts).unwrap();
                if decoder.reusable() {
                    break;
                }
            }
            assert_eq!(&wire[used..], b"next");
            assert!(matches!(parts.pop_front(), Some(ResponsePart::Head(h)) if h.status == 200));
            assert_eq!(parts.pop_back(), Some(ResponsePart::End));
            let mut body = Vec::new();
            for part in parts {
                let ResponsePart::Body(bytes) = part else {
                    panic!("expected body");
                };
                body.extend_from_slice(&bytes);
            }
            assert_eq!(body, b"onetwo");
        }
    }
}
