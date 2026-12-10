//! Incremental UTF-8 event-stream decoding. The limit applies to each line
//! and event payload; a long-lived stream consumes no space for old messages.
use alloc::{string::String, vec::Vec};
use core::mem;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub kind: String,
    pub data: String,
    pub last_event_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LimitExceeded;

pub struct Decoder {
    limit: usize,
    line: Vec<u8>,
    first_line: bool,
    skip_lf: bool,
    event_type: String,
    data: String,
    id: String,
    last_event_id: String,
    retry_ms: Option<u64>,
}

impl Decoder {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            line: Vec::new(),
            first_line: true,
            skip_lf: false,
            event_type: String::new(),
            data: String::new(),
            id: String::new(),
            last_event_id: String::new(),
            retry_ms: None,
        }
    }

    pub fn last_event_id(&self) -> &str {
        &self.last_event_id
    }
    pub fn retry_ms(&self) -> Option<u64> {
        self.retry_ms
    }

    pub fn feed(&mut self, input: &[u8]) -> Result<Vec<Event>, LimitExceeded> {
        let mut events = Vec::new();
        self.visit::<LimitExceeded>(input, |kind, data, id| {
            events.push(Event {
                kind: kind.into(),
                data: data.into(),
                last_event_id: id.into(),
            });
            Ok(())
        })?;
        Ok(events)
    }

    /// Borrow each completed payload until the callback returns. The next
    /// event can reuse the buffer even when its first line spans two reads.
    pub(crate) fn visit<E: From<LimitExceeded>>(
        &mut self,
        input: &[u8],
        mut visit: impl FnMut(&str, &str, &str) -> Result<(), E>,
    ) -> Result<(), E> {
        for bytes in input.split_inclusive(|b| matches!(b, b'\n' | b'\r')) {
            if mem::take(&mut self.skip_lf) && bytes == b"\n" {
                continue;
            }
            let end = bytes.last().copied().filter(|b| matches!(b, b'\n' | b'\r'));
            let content = &bytes[..bytes.len() - usize::from(end.is_some())];
            if content.len() > self.limit - self.line.len() {
                return Err(LimitExceeded.into());
            }
            if let Some(delimiter) = end {
                self.skip_lf = delimiter == b'\r';
                if self.line.is_empty() {
                    self.end_line(content, &mut visit)?;
                } else {
                    let mut line = mem::take(&mut self.line);
                    line.extend_from_slice(content);
                    let result = self.end_line(&line, &mut visit);
                    line.clear();
                    self.line = line;
                    result?;
                }
            } else {
                self.line.extend_from_slice(content);
            }
        }
        Ok(())
    }

    fn end_line<E: From<LimitExceeded>>(
        &mut self,
        raw: &[u8],
        visit: &mut impl FnMut(&str, &str, &str) -> Result<(), E>,
    ) -> Result<(), E> {
        let raw = if mem::take(&mut self.first_line) {
            raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)
        } else {
            raw
        };
        let line = String::from_utf8_lossy(raw);
        if line.is_empty() {
            self.last_event_id.clone_from(&self.id);
            // Each data field includes its trailing LF, including a field
            // with an empty value. Dispatch drops only the final separator.
            let result = if self.data.pop().is_some() {
                let kind = if self.event_type.is_empty() {
                    "message"
                } else {
                    &self.event_type
                };
                visit(kind, &self.data, &self.last_event_id)
            } else {
                Ok(())
            };
            self.data.clear();
            self.event_type.clear();
            result?;
        } else {
            let (name, raw_value) = line.split_once(':').unwrap_or((&line, ""));
            let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
            match name {
                "data" => {
                    if self.data.len().saturating_add(value.len()) > self.limit {
                        return Err(LimitExceeded.into());
                    }
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                "event" => self.event_type = value.into(),
                "id" if !value.contains('\0') => self.id = value.into(),
                "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                    if let Ok(ms) = value.parse() {
                        self.retry_ms = Some(ms);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// EOF discards an unterminated event. To reconnect, construct a new
    /// decoder and use the last dispatched ID for the HTTP Last-Event-ID field.
    pub fn eof(&mut self) {
        self.line.clear();
        self.data.clear();
        self.event_type.clear();
    }
}
