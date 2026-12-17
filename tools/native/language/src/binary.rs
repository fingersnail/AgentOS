//! Explicit standard-size binary formats only. No guest pointer layouts.
use super::*;
use V::*;
pub fn find(data: &[u8], args: &[V]) -> R<V> {
    let [Bytes(needle), ..] = args else {
        return Err("TypeError: expected bytes".into());
    };
    let len = data.len() as i64;
    let index = |i: i64| if i < 0 { (i + len).max(0) } else { i };
    let start = index(args.get(1).map(V::int).transpose()?.unwrap_or(0)) as usize;
    let end = index(args.get(2).map(V::int).transpose()?.unwrap_or(len)).min(len) as usize;
    if start > end {
        return Ok(I(-1));
    }
    if needle.is_empty() {
        return Ok(I(start as i64));
    }
    // Bound the work for long patterns too.
    limited(needle.len(), ITEMS)?;
    let mut prefix = vec![0usize; needle.len()];
    let mut count = 0;
    for j in 1..needle.len() {
        while count > 0 && needle[count] != needle[j] {
            count = prefix[count - 1]
        }
        if needle[count] == needle[j] {
            count += 1
        }
        prefix[j] = count;
    }
    count = 0;
    for (i, x) in data[start..end].iter().enumerate() {
        while count > 0 && needle[count] != *x {
            count = prefix[count - 1]
        }
        if needle[count] == *x {
            count += 1
        }
        if count == needle.len() {
            return Ok(I((start + i + 1 - count) as i64));
        }
    }
    Ok(I(-1))
}
const ERR: &str = "struct.error: invalid format or size";
impl Vm<'_> {
    pub fn binary_struct(&mut self, n: &str, args: &[V]) -> R<V> {
        match (n, args) {
            ("binascii.hexlify" | "binascii.b2a_hex", [Bytes(b)]) => {
                return Ok(Bytes(hashing::hex(b)?.into_bytes().into()));
            }
            ("binascii.unhexlify" | "binascii.a2b_hex", [v]) => {
                let s = if let Bytes(b) = v {
                    core::str::from_utf8(b).map_err(|_| "binascii.Error")?
                } else {
                    v.string()?
                };
                if !s.bytes().all(|v| v.is_ascii_hexdigit()) {
                    return Err("binascii.Error".into());
                }
                return hashing::unhex(s).map_err(|_| "binascii.Error".into());
            }
            _ => {}
        }
        let Some((S(fmt), rest)) = args.split_first() else {
            return Err(ERR.into());
        };
        let (big, layout) = match fmt.as_bytes().first() {
            Some(b'>') | Some(b'!') => (true, &fmt[1..]),
            Some(b'<') | Some(b'=') => (false, &fmt[1..]),
            _ => return Err("NotImplementedError: explicit struct byte order required".into()),
        };
        let mut fields = Vec::new();
        let mut size = 0usize;
        let mut repeat = None;
        for c in layout.bytes() {
            if c.is_ascii_digit() {
                let count = repeat.unwrap_or(0usize) * 10 + (c - b'0') as usize;
                limited(count, ITEMS)?;
                repeat = Some(count);
                continue;
            }
            if c.is_ascii_whitespace() && repeat.is_none() {
                continue;
            }
            let width = match c {
                b'B' | b'b' | b'x' => 1,
                b'H' | b'h' => 2,
                b'I' | b'i' | b'l' | b'L' | b'f' => 4,
                b'q' | b'Q' | b'd' => 8,
                _ => return Err("NotImplementedError: struct field".into()),
            };
            let count = repeat.take().unwrap_or(1);
            limited(fields.len() + count, ITEMS)?;
            size += width * count;
            fields.resize(fields.len() + count, (c, width));
        }
        if repeat.is_some() {
            return Err(ERR.into());
        }
        let input = match (n, rest) {
            ("struct.calcsize", []) => return Ok(I(size as i64)),
            ("struct.unpack", [Bytes(b)]) if b.len() == size => Some(b),
            ("struct.pack", _) => None,
            _ => return Err(ERR.into()),
        };
        let mut pos = 0;
        let mut it = rest.iter();
        let mut values = Vec::new();
        let mut bytes = Vec::new();
        for (c, width) in fields {
            self.tick()?;
            let bits = 8 * width;
            if let Some(data) = input {
                let mut raw = [0u8; 8];
                raw[..width].copy_from_slice(&data[pos..pos + width]);
                if big {
                    raw[..width].reverse()
                }
                pos += width;
                let v = u64::from_le_bytes(raw);
                values.push(match c {
                    b'x' => continue,
                    b'd' => F(f64::from_bits(v)),
                    b'f' => F(f32::from_bits(v as u32) as f64),
                    _ if c.is_ascii_lowercase() => I(((v << (64 - bits)) as i64) >> (64 - bits)),
                    _ => I(v.try_into().map_err(|_| "OverflowError: unsigned 64-bit")?),
                })
            } else {
                let value = if c == b'x' {
                    0u64
                } else {
                    let v = it.next().ok_or(ERR)?;
                    match c {
                        b'd' => v.num()?.to_bits(),
                        b'f' => (v.num()? as f32).to_bits() as u64,
                        _ => {
                            let i = v.int()? as i128;
                            let half = 1_i128 << (bits - 1);
                            let range = if c.is_ascii_lowercase() {
                                -half..half
                            } else {
                                0..half * 2
                            };
                            if !range.contains(&i) {
                                return Err(ERR.into());
                            }
                            i as u64
                        }
                    }
                };
                let mut raw = value.to_le_bytes();
                if big {
                    raw[..width].reverse()
                }
                bytes.extend_from_slice(&raw[..width])
            }
        }
        if input.is_some() {
            self.alloc(Object::Seq('(', values))
        } else if it.next().is_some() {
            Err(ERR.into())
        } else {
            Ok(Bytes(bytes.into()))
        }
    }
}
