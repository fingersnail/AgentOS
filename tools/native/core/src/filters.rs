//! Initial bounded byte/line commands for the standalone shell. Each name has
//! a single owner. Retire its local implementation when the data package owns it.
use super::*;
fn byte(it: &mut core::slice::Iter<'_, u8>) -> Result<Option<u8>> {
    match it.next() {
        Some(b'\\') => Ok(Some(match it.next().ok_or("unfinished escape")? {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'0' => 0,
            b => *b,
        })),
        v => Ok(v.copied()),
    }
}
fn set(expr: &str) -> Result<Vec<u8>> {
    let mut it = expr.as_bytes().iter();
    let mut out = vec![];
    while let Some(first) = byte(&mut it)? {
        if it.len() > 1 && it.as_slice()[0] == b'-' {
            it.next();
            let last = byte(&mut it)?.ok_or("missing range end")?;
            if last < first {
                return Err("reversed range".into());
            }
            out.extend(first..=last);
        } else {
            out.push(first)
        }
        if out.len() > 4096 {
            return Err("character set limit".into());
        }
    }
    Ok(out)
}
fn translate(a: &[String], stdin: &[u8]) -> Result<Vec<u8>> {
    let [src, dest] = a else {
        return Err("expected two character sets".into());
    };
    let (src, dest) = (set(src)?, set(dest)?);
    let last = *dest.last().ok_or("empty translation set")?;
    let mut map: [u8; 256] = core::array::from_fn(|i| i as u8);
    for (i, b) in src.into_iter().enumerate() {
        map[b as usize] = dest.get(i).copied().unwrap_or(last);
    }
    Ok(stdin.iter().map(|b| map[*b as usize]).collect())
}
struct Substitute {
    first: Option<usize>,
    from: Vec<u8>,
    to: Vec<u8>,
    start: bool,
    end: bool,
    global: bool,
}
impl Substitute {
    fn parse(expr: &str) -> Result<Self> {
        let (which, expr) = expr.split_once('s').ok_or("expected substitution")?;
        let first = if which.is_empty() {
            None
        } else {
            Some(which.parse().map_err(|_| "invalid address")?)
        };
        let mut it = expr.as_bytes().iter();
        let sep = *it.next().ok_or("missing delimiter")?;
        if sep == b'\\' || sep == b'\n' || !sep.is_ascii() {
            return Err("unsupported delimiter".into());
        }
        let mut part = |pattern: bool| -> Result<Vec<u8>> {
            let mut bytes = vec![];
            while let Some(&c) = it.as_slice().first() {
                if c == sep {
                    it.next();
                    return Ok(bytes);
                }
                if pattern && b"[.*".contains(&c) || !pattern && c == b'&' {
                    return Err("unsupported substitution expression".into());
                }
                bytes.push(byte(&mut it)?.ok_or("incomplete substitution")?);
            }
            Err("unterminated substitution".into())
        };
        let mut from = part(true)?;
        let to = part(false)?;
        let global = match it.as_slice() {
            b"" => false,
            b"g" => true,
            _ => return Err("unsupported substitution flags".into()),
        };
        let start = from.starts_with(b"^");
        let end = from.ends_with(b"$");
        if start {
            from.remove(0);
        }
        if end {
            from.pop();
        }
        if from.is_empty() || from.len() > 2048 {
            return Err("unsupported pattern length".into());
        }
        Ok(Self {
            first,
            from,
            to,
            start,
            end,
            global,
        })
    }
    fn apply(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut budget = 16 * MAX_BYTES;
        for (i, row) in data.split_inclusive(|&b| b == b'\n').enumerate() {
            let mut line = row.strip_suffix(b"\n").unwrap_or(row);
            if self.first.is_none_or(|n| n == i + 1) {
                let mut pos = 0;
                while line.len() - pos >= self.from.len() {
                    budget = budget
                        .checked_sub(self.from.len())
                        .ok_or("substitution limit")?;
                    if (!self.end || line.len() == pos + self.from.len())
                        && line[pos..].starts_with(&self.from)
                    {
                        if out.len() + pos + self.to.len() > MAX_BYTES {
                            return Err("output limit".into());
                        }
                        out.extend(&line[..pos]);
                        out.extend(&self.to);
                        line = &line[pos + self.from.len()..];
                        pos = 0;
                        if !self.global {
                            break;
                        }
                    } else {
                        pos += 1;
                    }
                    if self.start {
                        break;
                    }
                }
            }
            out.extend(line);
            if row.ends_with(b"\n") {
                out.push(b'\n')
            }
            if out.len() > MAX_BYTES {
                return Err("output limit".into());
            }
        }
        Ok(out)
    }
}
impl Context<'_> {
    pub(super) fn filter(&mut self, cmd: &str, a: &[String], stdin: &[u8]) -> Result<Output> {
        let mut out = vec![];
        match cmd {
            "tr" => out = translate(a, stdin)?,
            "sed" => {
                let inplace = a.first().is_some_and(|s| s == "-i");
                let [expr, paths @ ..] = &a[usize::from(inplace)..] else {
                    return Err("missing expression".into());
                };
                let s = Substitute::parse(expr)?;
                if inplace && paths.is_empty() {
                    return Err("missing edit path".into());
                }
                if paths.is_empty() {
                    out = s.apply(stdin)?;
                }
                for f in paths {
                    let path = self.path(f)?;
                    let bytes = s.apply(&self.read(&path)?)?;
                    if inplace {
                        self.writable(&path)?;
                        self.write(&path, &bytes, false)?;
                    } else {
                        out.extend(bytes);
                        if out.len() > MAX_BYTES {
                            return Err("output limit".into());
                        }
                    }
                }
            }
            "head" => {
                let (count, bytes, paths) = match a {
                    [opt, count, rest @ ..] if opt == "-n" || opt == "-c" => {
                        (count.as_str(), opt == "-c", rest)
                    }
                    [opt, rest @ ..] if opt.starts_with('-') && opt != "-" => {
                        (&opt[1..], false, rest)
                    }
                    _ => ("10", false, a),
                };
                let count = count.parse::<usize>().map_err(|_| "invalid count")?;
                let input = match paths {
                    [] => stdin.to_vec(),
                    [s] if s == "-" => stdin.to_vec(),
                    [s] => self.read(&self.path(s)?)?,
                    _ => return Err("expected one input".into()),
                };
                if bytes {
                    out.extend(&input[..count.min(input.len())]);
                } else {
                    for row in input.split_inclusive(|b| *b == b'\n').take(count) {
                        out.extend(row)
                    }
                }
            }
            _ => return Err("unsupported filter".into()),
        }
        Ok(Output::bytes(out))
    }
}
