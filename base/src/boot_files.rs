//! Decode the fw_cfg file directory without disturbing its selector or cursor.
use alloc::{collections::BTreeMap, string::String};

const PREFIX: &[u8] = b"opt/agent-os/file/";
const MAX_NAME: usize = 55 - PREFIX.len();
const MAX_TOTAL: usize = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub selector: u16,
    pub size: usize,
}
#[derive(Default)]
pub(crate) struct Directory {
    pub config: Option<Item>,
    pub files: BTreeMap<String, Item>,
    pub total: usize,
}

impl Directory {
    pub fn read(mut read: impl FnMut(&mut [u8])) -> Option<Self> {
        let mut count = [0; 4];
        read(&mut count);
        let count = u32::from_be_bytes(count);
        if count > 4096 {
            return None;
        }
        let mut directory = Self::default();
        for _ in 0..count {
            let mut row = [0; 64];
            read(&mut row);
            directory.add(&row)?;
        }
        Some(directory)
    }

    fn add(&mut self, row: &[u8; 64]) -> Option<()> {
        let path = row[8..].split(|&b| b == 0).next()?;
        let item = Item {
            size: u32::from_be_bytes(row[..4].try_into().ok()?) as usize,
            selector: u16::from_be_bytes([row[4], row[5]]),
        };
        if path == b"opt/agent-os/config" {
            if item.size > 65536 || self.config.replace(item).is_some() {
                return None;
            }
        } else if let Some(name) = path.strip_prefix(PREFIX) {
            if name.is_empty()
                || name.len() > MAX_NAME
                || !name
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return None;
            }
            self.total = self.total.checked_add(item.size)?;
            if self.total > MAX_TOTAL
                || self
                    .files
                    .insert(core::str::from_utf8(name).ok()?.into(), item)
                    .is_some()
            {
                return None;
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec::Vec};

    fn row(path: &[u8], selector: u16, size: u32) -> [u8; 64] {
        let mut raw = [0; 64];
        raw[..4].copy_from_slice(&size.to_be_bytes());
        raw[4..6].copy_from_slice(&selector.to_be_bytes());
        raw[8..8 + path.len()].copy_from_slice(path);
        raw
    }
    fn parse(rows: &[[u8; 64]]) -> Option<Directory> {
        let mut bytes = (rows.len() as u32).to_be_bytes().to_vec();
        for row in rows {
            bytes.extend_from_slice(row);
        }
        let mut input = bytes.as_slice();
        Directory::read(|out| {
            let (part, rest) = input.split_at(out.len());
            out.copy_from_slice(part);
            input = rest;
        })
    }

    #[test]
    fn directory_separates_settings_from_sorted_binary_files() {
        let dir = parse(&[
            row(b"etc/acpi/tables", 33, 200),
            row(b"opt/agent-os/file/z.bin", 0x123, 0x23_45_67),
            row(b"opt/agent-os/config", 0x124, 65536),
            row(b"opt/agent-os/files/other", 0x125, 123),
            row(b"opt/agent-os/file/A-9_.", 0x126, 0),
        ])
        .unwrap();
        assert_eq!(
            dir.config,
            Some(Item {
                selector: 0x124,
                size: 65536
            })
        );
        assert_eq!(
            dir.files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["A-9_.", "z.bin"]
        );
        assert_eq!(
            dir.files["z.bin"],
            Item {
                selector: 0x123,
                size: 0x23_45_67
            }
        );
        assert_eq!(dir.files["A-9_."].size, 0);
        assert_eq!(dir.total, 0x23_45_67);
        assert!(parse(&[]).unwrap().files.is_empty());
    }

    #[test]
    fn names_duplicates_and_aggregate_size_are_checked() {
        for suffix in ["", "a/b", "a=b", "two words", "á"] {
            assert!(
                parse(&[row(format!("opt/agent-os/file/{suffix}").as_bytes(), 32, 0)]).is_none()
            );
        }
        let longest = format!("opt/agent-os/file/{}", "x".repeat(37));
        assert!(parse(&[row(longest.as_bytes(), 32, MAX_TOTAL as u32)]).is_some());
        let unterminated = format!("{longest}x");
        assert!(parse(&[row(unterminated.as_bytes(), 32, 0)]).is_none());
        let a = row(b"opt/agent-os/file/a", 32, MAX_TOTAL as u32);
        assert!(parse(&[a, a]).is_none());
        let empty = row(b"opt/agent-os/file/empty", 33, 0);
        assert!(parse(&[empty, empty]).is_none());
        assert!(parse(&[a, row(b"opt/agent-os/file/b", 33, 1)]).is_none());
        assert!(parse(&[row(b"opt/agent-os/config", 34, 65537)]).is_none());
        let mut reads = 0;
        assert!(
            Directory::read(|out| {
                reads += 1;
                out.copy_from_slice(&4097u32.to_be_bytes());
            })
            .is_none()
        );
        assert_eq!(reads, 1);
    }
}
