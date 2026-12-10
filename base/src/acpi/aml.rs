//! Static root Name(_S5_, Package(...)). Skip whole AML packages so bytes
//! inside method code, buffers and strings cannot be mistaken for definitions.
fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n)?;
    *input = tail;
    Some(head)
}
fn byte(input: &mut &[u8]) -> Option<u8> {
    Some(take(input, 1)?[0])
}
fn package<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let first = byte(input)?;
    let n = usize::from(first >> 6);
    let mut size = usize::from(first & if n == 0 { 63 } else { 15 });
    for i in 0..n {
        size |= usize::from(byte(input)?) << (4 + 8 * i);
    }
    take(input, size.checked_sub(n + 1)?)
}
fn name<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let before = *input;
    while matches!(input.first(), Some(0x5c | 0x5e)) {
        byte(input)?;
    }
    let n = match *input.first()? {
        0 => {
            byte(input)?;
            0
        }
        0x2e => {
            byte(input)?;
            2
        }
        0x2f => {
            byte(input)?;
            usize::from(byte(input)?)
        }
        _ => 1,
    };
    take(input, 4 * n)?;
    Some(&before[..before.len() - input.len()])
}
fn integer(input: &mut &[u8]) -> Option<u64> {
    let n = match byte(input)? {
        0 => return Some(0),
        1 => return Some(1),
        0xff => return Some(u64::MAX),
        0x0a => 1,
        0x0b => 2,
        0x0c => 4,
        0x0e => 8,
        _ => return None,
    };
    let mut word = [0; 8];
    word[..n].copy_from_slice(take(input, n)?);
    Some(u64::from_le_bytes(word))
}
fn data(input: &mut &[u8]) -> Option<()> {
    match *input.first()? {
        0x11..=0x13 => {
            byte(input)?;
            package(input)?;
        }
        0x0d => {
            let n = input.iter().position(|&c| c == 0)?;
            take(input, n + 1)?;
        }
        0 | 1 | 0xff | 0x0a..=0x0c | 0x0e => {
            integer(input)?;
        }
        0x41..=0x5a | 0x5c | 0x5e | 0x5f => {
            name(input)?;
        }
        _ => return None,
    }
    Some(())
}
pub(super) fn sleep(input: &[u8]) -> Option<[u16; 2]> {
    root_sleep(input, 0)
}

fn root_sleep(mut input: &[u8], depth: u8) -> Option<[u16; 2]> {
    if depth >= 16 {
        return None;
    }
    while !input.is_empty() {
        match byte(&mut input)? {
            0x08 => {
                let object = name(&mut input)?;
                if matches!(object, b"_S5_" | b"\\_S5_") && input.first() == Some(&0x12) {
                    byte(&mut input)?;
                    let mut values = package(&mut input)?;
                    if byte(&mut values)? < 2 {
                        return None;
                    }
                    let a = integer(&mut values)?;
                    let b = integer(&mut values)?;
                    return (a < 8 && b < 8).then_some([a as u16, b as u16]);
                }
                data(&mut input)?;
            }
            0x10 => {
                let mut scope = package(&mut input)?;
                if name(&mut scope)? == b"\\\0"
                    && let Some(v) = root_sleep(scope, depth + 1)
                {
                    return Some(v);
                }
            }
            0x14 | 0xa0..=0xa2 => {
                package(&mut input)?;
            }
            0x06 => {
                name(&mut input)?;
                name(&mut input)?;
            }
            0x15 => {
                name(&mut input)?;
                take(&mut input, 2)?;
            }
            0x5b => match byte(&mut input)? {
                1 => {
                    name(&mut input)?;
                    byte(&mut input)?;
                }
                2 => {
                    name(&mut input)?;
                }
                0x80 => {
                    name(&mut input)?;
                    byte(&mut input)?;
                    data(&mut input)?;
                    data(&mut input)?;
                }
                0x81..=0x87 => {
                    package(&mut input)?;
                }
                _ => return None,
            },
            0xa3 => {}
            _ => return None,
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_bounds_and_method_bodies() {
        let name = b"\x08\\_S5_\x12\x06\x02\x0a\x05\x0a\x04";
        assert_eq!(sleep(name), Some([5, 4]));
        let mut body = alloc::vec![0x14, (name.len() + 1) as u8];
        body.extend(name);
        assert_eq!(sleep(&body), None);
        assert_eq!(sleep(&name[..name.len() - 1]), None);
    }
}
