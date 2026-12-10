//! Multiboot uses the linked addresses. EFI places all PT_LOADs in one
//! allocation below 1 GiB with the same relative layout. The static linker
//! retains absolute relocations and emits its synthesized GOT separately.
use crate::{Memory, Result, files::File};
use r_efi::efi::Status;

const BAD: Status = Status::LOAD_ERROR;
fn half(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn word(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn quad(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[derive(Clone, Copy, Default)]
struct Segment {
    start: u64,
    end: u64,
    offset: u64,
    file_bytes: usize,
    executable: bool,
}

struct Image<'a> {
    linked: u64,
    data: &'a mut [u8],
}
impl Image<'_> {
    fn position(&self, address: u64) -> Result<usize> {
        let offset = address.checked_sub(self.linked).ok_or(BAD)? as usize;
        if offset > self.data.len() {
            return Err(BAD);
        }
        Ok(offset)
    }
    fn relocated(&self, address: u64) -> Result<u64> {
        Ok(self.data.as_ptr() as u64 + self.position(address)? as u64)
    }
    fn fixup(&mut self, address: u64, wide: bool) -> Result<()> {
        let at = self.position(address)?;
        let size = if wide { 8 } else { 4 };
        let field = self.data.get(at..at + size).ok_or(BAD)?;
        let old = if wide {
            quad(field, 0)
        } else {
            u64::from(word(field, 0))
        };
        // Domain transition assembly also records pointers into the
        // permanent supervisor alias of this very image.
        const SUPERVISOR: u64 = 0xffff_8000_0000_0000;
        let alias = if wide && old >= SUPERVISOR { SUPERVISOR } else { 0 };
        let value = (alias + self.relocated(old - alias)?).to_le_bytes();
        self.data[at..at + size].copy_from_slice(&value[..size]);
        Ok(())
    }
}

fn relocations(file: &File, header: &[u8], image: &mut Image<'_>) -> Result<()> {
    let start = quad(header, 40);
    let count = usize::from(half(header, 60));
    if half(header, 58) != 64 || !(1..=256).contains(&count) {
        return Err(BAD);
    }
    let mut sections = [[0u8; 64]; 256];
    let sections = &mut sections[..count];
    for (i, row) in sections.iter_mut().enumerate() {
        file.read_at(start.checked_add(64 * i as u64).ok_or(BAD)?, row)?;
    }
    let strings = sections.get(usize::from(half(header, 62))).ok_or(BAD)?;
    let mut absolute_count = 0;
    for sec in sections.iter() {
        let offset = quad(sec, 24);
        let len = quad(sec, 32);
        if word(sec, 4) == 4 {
            let dest = sections.get(word(sec, 44) as usize).ok_or(BAD)?;
            if quad(dest, 8) & 2 == 0 {
                continue;
            }
            if quad(sec, 56) != 24 || len % 24 != 0 {
                return Err(BAD);
            }
            let mut buffer = [0u8; 24 * 256];
            let mut at = 0;
            while at < len {
                let n = (len - at).min(buffer.len() as u64) as usize;
                file.read_at(offset.checked_add(at).ok_or(BAD)?, &mut buffer[..n])?;
                for r in buffer[..n].chunks_exact(24) {
                    let kind = word(r, 8);
                    match kind {
                        1 | 10 | 11 => {
                            let addr = quad(r, 0);
                            let base = quad(dest, 16);
                            let width = if kind == 1 { 8 } else { 4 };
                            if addr < base
                                || addr.checked_add(width).ok_or(BAD)?
                                    > base.checked_add(quad(dest, 32)).ok_or(BAD)?
                            {
                                return Err(BAD);
                            }
                            image.fixup(addr, kind == 1)?;
                            absolute_count += 1;
                        }
                        // PC-relative references within this image, including
                        // displacements to GOT slots, retain their value.
                        0 | 2 | 4 | 9 => {}
                        _ => return Err(Status::UNSUPPORTED),
                    }
                }
                at += n as u64;
            }
        } else if quad(sec, 8) & 2 != 0 && word(sec, 4) == 1 {
            let name = u64::from(word(sec, 0));
            if name + 5 > quad(strings, 32) {
                continue;
            }
            let mut prefix = [0; 5];
            file.read_at(quad(strings, 24).checked_add(name).ok_or(BAD)?, &mut prefix)?;
            if &prefix == b".got\0" {
                if len % 8 != 0 {
                    return Err(BAD);
                }
                for i in (0..len).step_by(8) {
                    image.fixup(quad(sec, 16).checked_add(i).ok_or(BAD)?, true)?;
                }
            }
        }
    }
    if absolute_count == 0 {
        return Err(BAD);
    }
    Ok(())
}

pub fn load(file: &File, memory: &mut Memory<'_>) -> Result<u64> {
    let mut h = [0; 64];
    file.read_at(0, &mut h)?;
    if &h[..7] != b"\x7fELF\x02\x01\x01" || word(&h, 16) != (62 << 16 | 2) || half(&h, 54) != 56 {
        return Err(BAD);
    }
    let count = usize::from(half(&h, 56));
    if !(1..=64).contains(&count) {
        return Err(BAD);
    }
    let size = file.size()? as u64;
    let mut segments = [Segment::default(); 64];
    let mut used = 0;
    let mut entry = None;
    for i in 0..count {
        let mut ph = [0; 56];
        file.read_at(quad(&h, 32).checked_add(i as u64 * 56).ok_or(BAD)?, &mut ph)?;
        let offset = quad(&ph, 8);
        let bytes = quad(&ph, 32);
        if offset.checked_add(bytes).ok_or(BAD)? > size {
            return Err(BAD);
        }
        match word(&ph, 0) {
            1 if quad(&ph, 40) != 0 => {
                let start = quad(&ph, 24);
                let end = start.checked_add(quad(&ph, 40)).ok_or(BAD)?;
                if start % 4096 != 0
                    || start != quad(&ph, 16)
                    || bytes > end - start
                    || end > 1 << 30
                    || segments[..used]
                        .iter()
                        .any(|s| s.start < end && s.end > start)
                {
                    return Err(BAD);
                }
                segments[used] = Segment {
                    start,
                    end,
                    offset,
                    file_bytes: bytes as usize,
                    executable: word(&ph, 4) & 1 != 0,
                };
                used += 1;
            }
            4 => {
                let mut note = [0; 28];
                let mut at = 0;
                while at + 12 <= bytes {
                    file.read_at(offset + at, &mut note[..12])?;
                    let name = u64::from(word(&note, 0));
                    let desc = u64::from(word(&note, 4));
                    let length = 12 + name.next_multiple_of(4) + desc.next_multiple_of(4);
                    if length > bytes - at {
                        return Err(BAD);
                    }
                    if name == 7 && desc == 8 && word(&note, 8) == 1 {
                        file.read_at(offset + at + 12, &mut note[12..])?;
                        if &note[12..19] == b"wAgent\0" && entry.replace(quad(&note, 20)).is_some()
                        {
                            return Err(BAD);
                        }
                    }
                    at += length;
                }
            }
            _ => {}
        }
    }
    let segments = &segments[..used];
    let entry = entry
        .filter(|p| {
            segments
                .iter()
                .any(|s| s.executable && (s.start..s.start + s.file_bytes as u64).contains(p))
        })
        .ok_or(BAD)?;
    let base = segments.iter().map(|s| s.start).min().ok_or(BAD)?;
    let end = segments
        .iter()
        .map(|s| s.end)
        .max()
        .ok_or(BAD)?
        .next_multiple_of(4096);
    let mut image = Image {
        linked: base,
        data: memory.kernel((end - base) as usize)?,
    };
    for s in segments {
        let at = image.position(s.start)?;
        file.read_at(s.offset, &mut image.data[at..at + s.file_bytes])?;
    }
    relocations(file, &h, &mut image)?;
    image.relocated(entry)
}
