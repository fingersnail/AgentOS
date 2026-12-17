//! A shell file descriptor has one read position. Scripts and sourced files
//! share it, while a pipe or an input redirection creates a new descriptor.
use super::*;

#[derive(Default)]
pub(crate) struct Input<'a> {
    bytes: Cow<'a, [u8]>,
    pos: usize,
    pub(super) terminal: bool,
}
impl<'a> Input<'a> {
    pub(crate) fn new(bytes: Cow<'a, [u8]>) -> Self {
        Self {
            bytes,
            ..Self::default()
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.bytes.len() - self.pos
    }
    pub(crate) fn remaining(&self) -> &[u8] {
        &self.bytes[self.pos..]
    }
    pub(crate) fn take(&mut self) -> Cow<'a, [u8]> {
        let pos = core::mem::take(&mut self.pos);
        match core::mem::take(&mut self.bytes) {
            Cow::Borrowed(data) => Cow::Borrowed(&data[pos..]),
            Cow::Owned(mut data) => {
                data.drain(..pos);
                Cow::Owned(data)
            }
        }
    }
    // Nested cat captures its output rather than publishing terminal lines
    // to the caller. Regular inputs still move the unread bytes directly.
    pub(crate) fn cat(&mut self, fs: &dyn Workspace) -> Result<Vec<u8>> {
        if !self.terminal {
            return Ok(self.take().into_owned());
        }
        let mut bytes = Vec::new();
        while let Some(line) = self.line(fs)? {
            if fs.cancelled() || fs.interrupted() {
                return Err("cancelled".into());
            }
            if bytes.len() + line.len() > MAX_BYTES {
                return Err("input limit".into());
            }
            bytes.extend_from_slice(&line);
        }
        Ok(bytes)
    }
    fn line(&mut self, fs: &dyn Workspace) -> Result<Option<Cow<'_, [u8]>>> {
        if self.terminal {
            return fs
                .terminal()
                .ok_or("terminal unavailable")?
                .read_line()
                .map(|s| s.map(Cow::Owned));
        }
        let tail = &self.bytes[self.pos..];
        if tail.is_empty() {
            return Ok(None);
        }
        let n = tail
            .iter()
            .position(|&c| c == b'\n')
            .map_or(tail.len(), |i| i + 1);
        self.pos += n;
        Ok(Some(Cow::Borrowed(&tail[..n])))
    }
}

// Record quoting as one flag per byte. Splitting only recognizes ASCII
// separators, so it cannot divide a UTF-8 codepoint.
fn split<'a>(line: &'a str, quoted: &[bool], ifs: &[u8], count: usize) -> Vec<&'a str> {
    let data = line.as_bytes();
    let mut separators = [false; 256];
    for &b in ifs {
        separators[b as usize] = true;
    }
    let sep = |i: usize| i < data.len() && !quoted[i] && separators[data[i] as usize];
    let white = |i: usize| sep(i) && matches!(data[i], b' ' | b'\t' | b'\n');
    let mut values = Vec::with_capacity(count);
    let mut pos = 0;
    while values.len() < count {
        while white(pos) {
            pos += 1;
        }
        let start = pos;
        while pos < data.len() && !sep(pos) {
            pos += 1;
        }
        let first_end = pos;
        while white(pos) {
            pos += 1;
        }
        if sep(pos) {
            pos += 1;
        }
        while white(pos) {
            pos += 1;
        }
        // The final name receives the unsplit remainder only when there
        // really is another field. A single trailing delimiter is discarded.
        if values.len() + 1 == count && pos < data.len() {
            pos = data.len();
            while pos > start && white(pos - 1) {
                pos -= 1;
            }
            values.push(&line[start..pos]);
        } else {
            values.push(&line[start..first_end]);
        }
    }
    values
}

impl Context<'_> {
    pub(crate) fn read_vars(&mut self, args: &[String], input: &mut Input<'_>) -> Result<Output> {
        let raw = args.first().is_some_and(|s| s == "-r");
        let names = &args[usize::from(raw)..];
        if names.iter().any(|s| !ident(s)) {
            return Err("read: expected [-r] [name ...]".into());
        }
        let mut data = Vec::new();
        let mut quoted = Vec::new();
        let mut terminated = false;
        while let Some(line) = input.line(self.fs)? {
            if self.fs.cancelled() || self.fs.interrupted() {
                return Ok(Output::error(130, "cancelled"));
            }
            if data.len() + line.len() > MAX_BYTES {
                return Err("read: input limit".into());
            }
            let mut escape = false;
            for &b in line.iter() {
                if b == 0 {
                    continue;
                }
                if b == b'\n' {
                    terminated = !escape;
                    break;
                }
                if !raw && !escape && b == b'\\' {
                    escape = true;
                    continue;
                }
                quoted.push(escape);
                data.push(b);
                escape = false;
            }
            if terminated || !line.ends_with(b"\n") {
                break;
            }
        }
        let line = String::from_utf8(data).map_err(|_| "read: invalid text")?;
        if names.is_empty() {
            self.session.assign("REPLY", line)?;
        } else {
            let ifs = self.session.value("IFS").map_or(" \t\n", String::as_str);
            if !ifs.is_ascii() {
                return Err("read: non-ASCII IFS unavailable".into());
            }
            for (name, value) in
                names
                    .iter()
                    .zip(split(&line, &quoted, ifs.as_bytes(), names.len()))
            {
                self.session.assign(name, value.to_string())?;
            }
        }
        Ok(Output {
            status: i32::from(!terminated),
            ..Output::default()
        })
    }
}
