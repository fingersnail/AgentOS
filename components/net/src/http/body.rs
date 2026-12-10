use super::{Error, Framing, Headers, MAX_HEAD, field_value, split_field, trim_ows};
use alloc::{format, vec::Vec};
use core::str;

#[derive(Clone, Copy, Debug)]
enum State {
    Length(u64),
    UntilClose,
    SizeLine,
    Chunk(u64),
    ChunkEnd(usize),
    Trailers,
    Done,
}

pub struct BodyDecoder {
    state: State,
    line: Vec<u8>,
    trailers: Headers,
    trailer_bytes: usize,
}

impl BodyDecoder {
    pub fn new(framing: Framing) -> Self {
        let state = match framing {
            Framing::Empty | Framing::Length(0) => State::Done,
            Framing::Length(n) => State::Length(n),
            Framing::Chunked => State::SizeLine,
            Framing::UntilClose => State::UntilClose,
        };
        Self {
            state,
            line: Vec::new(),
            trailers: Headers::default(),
            trailer_bytes: 0,
        }
    }

    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Trailer fields are kept separate from the original request/response.
    pub fn trailers(&self) -> &Headers {
        &self.trailers
    }

    /// Delivers body bytes immediately, including partial chunks. Returns the
    /// number of input bytes consumed. A framing error ends the connection.
    pub fn feed(&mut self, input: &[u8], mut deliver: impl FnMut(&[u8])) -> Result<usize, Error> {
        let mut offset = 0;
        while offset < input.len() && !self.is_done() {
            let (count, payload) = self.next_piece(&input[offset..])?;
            if payload {
                deliver(&input[offset..offset + count]);
            }
            offset += count;
        }
        Ok(offset)
    }

    /// Consume one contiguous run of payload or framing from nonempty input.
    pub(super) fn next_piece(&mut self, input: &[u8]) -> Result<(usize, bool), Error> {
        debug_assert!(!input.is_empty());
        match self.state {
            State::Length(left) | State::Chunk(left) => {
                let n = left.min(input.len() as u64) as usize;
                self.state = match (self.state, left - n as u64) {
                    (State::Chunk(_), 0) => State::ChunkEnd(0),
                    (State::Chunk(_), n) => State::Chunk(n),
                    (_, 0) => State::Done,
                    (_, n) => State::Length(n),
                };
                Ok((n, true))
            }
            State::UntilClose => Ok((input.len(), true)),
            State::SizeLine | State::Trailers => {
                let lf = input.iter().position(|&b| b == b'\n');
                let count = lf.map_or(input.len(), |i| i + 1);
                if count > MAX_HEAD - self.line.len() {
                    return Err(Error::LimitExceeded);
                }
                self.line.try_reserve(count)?;
                self.line.extend_from_slice(&input[..count]);
                if lf.is_some() {
                    self.finish_line()?;
                }
                Ok((count, false))
            }
            State::ChunkEnd(i) => {
                if input[0] != b"\r\n"[i] {
                    return Err(Error::BadFraming);
                }
                self.state = if i == 0 {
                    State::ChunkEnd(1)
                } else {
                    State::SizeLine
                };
                Ok((1, false))
            }
            State::Done => Ok((0, false)),
        }
    }

    fn finish_line(&mut self) -> Result<(), Error> {
        let line = self.line.strip_suffix(b"\r\n").ok_or(Error::BadFraming)?;
        if matches!(self.state, State::SizeLine) {
            // Extensions are hop-local metadata. Only the size determines the
            // data boundary; bound and check the remaining field octets.
            let mut parts = line.splitn(2, |&b| b == b';');
            let digits = parts.next().unwrap_or_default().trim_ascii_end();
            if digits.is_empty()
                || !digits.iter().all(u8::is_ascii_hexdigit)
                || !field_value(line)
                || parts.next().is_some_and(|p| trim_ows(p).is_empty())
            {
                return Err(Error::BadFraming);
            }
            let size =
                u64::from_str_radix(str::from_utf8(digits).map_err(|_| Error::BadFraming)?, 16)
                    .map_err(|_| Error::BadFraming)?;
            self.state = if size == 0 {
                State::Trailers
            } else {
                State::Chunk(size)
            };
        } else if line.is_empty() {
            self.state = State::Done;
        } else {
            self.trailer_bytes += self.line.len();
            if self.trailer_bytes > MAX_HEAD {
                return Err(Error::LimitExceeded);
            }
            let (name, value) = split_field(line)?;
            if [
                "Content-Length",
                "Transfer-Encoding",
                "Host",
                "Connection",
                "Trailer",
                "Upgrade",
            ]
            .iter()
            .any(|field| name.eq_ignore_ascii_case(field))
            {
                return Err(Error::BadFraming);
            }
            self.trailers.append(name, value)?;
        }
        self.line.clear();
        Ok(())
    }

    /// Only a close-delimited body can complete by losing the underlying stream.
    pub fn eof(&mut self) -> Result<(), Error> {
        if matches!(self.state, State::UntilClose | State::Done) {
            self.state = State::Done;
            Ok(())
        } else {
            Err(Error::UnexpectedEof)
        }
    }
}

pub struct BodyEncoder {
    remaining: Framing,
}

impl BodyEncoder {
    pub fn new(framing: Framing) -> Self {
        Self { remaining: framing }
    }

    pub fn write(&mut self, data: &[u8], dst: &mut Vec<u8>) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        match self.remaining {
            Framing::Empty => return Err(Error::BadFraming),
            Framing::Length(left) => {
                self.remaining = Framing::Length(
                    left.checked_sub(data.len() as u64)
                        .ok_or(Error::BadFraming)?,
                );
                dst.extend_from_slice(data);
            }
            Framing::UntilClose => dst.extend_from_slice(data),
            Framing::Chunked => {
                dst.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
                dst.extend_from_slice(data);
                dst.extend_from_slice(b"\r\n");
            }
        }
        Ok(())
    }

    pub fn finish(self, dst: &mut Vec<u8>) -> Result<(), Error> {
        match self.remaining {
            Framing::Length(1..) => Err(Error::UnexpectedEof),
            Framing::Chunked => {
                dst.extend_from_slice(b"0\r\n\r\n");
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
