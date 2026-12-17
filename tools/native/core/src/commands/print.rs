//! Render shell arguments directly into bytes. An escaped NUL belongs in
//! the pipe or file even though shell source and argv are UTF-8 strings.
use super::*;

fn push(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if out.len().saturating_add(bytes.len()) > MAX_BYTES {
        return Err("output limit".into());
    }
    out.extend_from_slice(bytes);
    Ok(())
}
fn number(s: &mut &[u8], base: u32, width: usize) -> Option<u32> {
    let mut n = 0;
    let mut used = 0;
    for &c in s.iter().take(width) {
        let Some(d) = char::from(c).to_digit(base) else {
            break;
        };
        n = n * base + d;
        used += 1;
    }
    *s = &s[used..];
    (used > 0).then_some(n)
}
// In a format an octal byte has up to three digits. In %b and echo -e
// the leading zero introduces up to three *additional* digits.
fn escape(out: &mut Vec<u8>, s: &mut &[u8], arg: bool) -> Result<bool> {
    let Some((&c, rest)) = s.split_first() else {
        push(out, b"\\")?;
        return Ok(false);
    };
    if !arg && matches!(c, b'0'..=b'7') {
        let byte = number(s, 8, 3).unwrap() as u8;
        push(out, &[byte])?;
        return Ok(false);
    }
    *s = rest;
    let byte = match c {
        b'a' => 7,
        b'b' => 8,
        b'e' | b'E' => 27,
        b'f' => 12,
        b'n' => 10,
        b'r' => 13,
        b't' => 9,
        b'v' => 11,
        b'\\' => 92,
        b'c' if arg => return Ok(true),
        b'0' if arg => number(s, 8, 3).unwrap_or(0) as u8,
        b'x' => number(s, 16, 2).ok_or("missing hex digit")? as u8,
        b'u' | b'U' => {
            let n = number(s, 16, if c == b'u' { 4 } else { 8 }).ok_or("missing Unicode digit")?;
            let ch = char::from_u32(n).ok_or("invalid Unicode escape")?;
            push(out, ch.encode_utf8(&mut [0; 4]).as_bytes())?;
            return Ok(false);
        }
        b'\'' | b'"' if !arg => c,
        _ => {
            push(out, b"\\")?;
            c
        }
    };
    push(out, &[byte])?;
    Ok(false)
}

pub(super) fn escaped(out: &mut Vec<u8>, text: &str) -> Result<bool> {
    let mut rest = text.as_bytes();
    while let Some(i) = rest.iter().position(|&c| c == b'\\') {
        push(out, &rest[..i])?;
        rest = &rest[i + 1..];
        if escape(out, &mut rest, true)? {
            return Ok(true);
        }
    }
    push(out, rest)?;
    Ok(false)
}

fn integer(text: &str) -> Result<i64> {
    if let Some(s) = text.strip_prefix(['\'', '"']) {
        return Ok(s.chars().next().map_or(0, |c| i64::from(c as u32)));
    }
    if text.is_empty() {
        return Ok(0);
    }
    let s = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (digits, base) = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (hex, 16)
    } else if s.starts_with('0') {
        (s, 8)
    } else {
        (s, 10)
    };
    let magnitude = u64::from_str_radix(digits, base).map_err(|_| "invalid integer")?;
    let signed = if text.starts_with('-') {
        -i128::from(magnitude)
    } else {
        i128::from(magnitude)
    };
    signed.try_into().map_err(|_| "integer overflow".into())
}

pub(super) fn format_args(args: &[String]) -> Result<Vec<u8>> {
    let args = if args.first().is_some_and(|s| s == "--") {
        &args[1..]
    } else {
        args
    };
    let (fmt, values) = args.split_first().ok_or("missing format")?;
    let mut values = values.iter();
    let mut out = Vec::new();
    loop {
        let before = values.len();
        let mut rest = fmt.as_bytes();
        while let Some((&b, next)) = rest.split_first() {
            rest = next;
            match b {
                b'\\' => {
                    escape(&mut out, &mut rest, false)?;
                }
                b'%' => {
                    let (&spec, next) = rest.split_first().ok_or("unfinished conversion")?;
                    rest = next;
                    if spec == b'%' {
                        push(&mut out, b"%")?;
                        continue;
                    }
                    let arg = values.next().map_or("", String::as_str);
                    match spec {
                        b's' => push(&mut out, arg.as_bytes())?,
                        b'b' => {
                            if escaped(&mut out, arg)? {
                                return Ok(out);
                            }
                        }
                        b'c' => push(&mut out, &[arg.as_bytes().first().copied().unwrap_or(0)])?,
                        b'd' | b'i' | b'o' | b'x' | b'X' | b'u' => {
                            let n = integer(arg)?;
                            let value = match spec {
                                b'o' => format!("{n:o}"),
                                b'x' => format!("{n:x}"),
                                b'X' => format!("{n:X}"),
                                b'u' => (n as u64).to_string(),
                                _ => n.to_string(),
                            };
                            push(&mut out, value.as_bytes())?;
                        }
                        _ => return Err("unsupported format".into()),
                    }
                }
                _ => push(&mut out, &[b])?,
            }
        }
        if values.len() == before || values.len() == 0 {
            return Ok(out);
        }
    }
}
