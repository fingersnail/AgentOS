#![no_std]
#![forbid(unsafe_code)]

//! Encode histogram records and optional measurement details on scratch storage.
extern crate alloc;

use alloc::{format, string::String, vec, vec::Vec};

/// Optional records immediately following the histogram, before sector padding.
pub enum Tail<'a> {
    None,
    Gateway(&'a [[u64; 4]]),
    Chunks(&'a [(u64, u64, Vec<u64>)]),
}

pub fn nonce(text: &str) -> [u8; 16] {
    assert!(text.len() == 32 && text.is_ascii(), "M8 nonce");
    core::array::from_fn(|i| {
        u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("M8 nonce byte")
    })
}

/// Emit this line after all scratch disk writes succeed.
pub fn completion(nonce: &str, name: &str) -> String {
    format!("m8 samples {nonce} {name}\n")
}

const MAX_RECORDS: usize = 1_000_000;

pub struct Frame {
    bytes: Vec<u8>,
    per_field: Vec<usize>,
    capacity_per_field: usize,
}

impl Frame {
    pub fn new(nonce: [u8; 16], fields: usize, count: usize) -> Self {
        assert!((1..=MAX_RECORDS).contains(&fields) && count > 0);
        let records = fields.saturating_mul(count).min(MAX_RECORDS);
        let mut bytes = Vec::with_capacity(32 + records * 24);
        bytes.extend_from_slice(b"M8HIST1\0");
        bytes.extend_from_slice(&nonce);
        bytes.extend_from_slice(&(fields as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        Self {
            bytes,
            per_field: vec![0; fields],
            capacity_per_field: count,
        }
    }

    pub fn push(&mut self, field: usize, cpu: u32, value: u64) {
        let n = &mut self.per_field[field];
        assert!(*n < self.capacity_per_field && self.bytes.len() < 32 + 24 * MAX_RECORDS);
        *n += 1;
        self.bytes.extend_from_slice(&(field as u32).to_le_bytes());
        self.bytes.extend_from_slice(&cpu.to_le_bytes());
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.bytes.extend_from_slice(&1u64.to_le_bytes());
    }

    /// Missing fields retain their wire indices and contain zero records.
    pub fn finish(self, sector: usize, missing: &[usize], tail: Tail<'_>) -> Vec<u8> {
        assert!(missing.iter().all(|&field| self.per_field.get(field) == Some(&0)));
        let mut bytes = self.bytes;
        let records = (bytes.len() - 32) / 24;
        bytes[28..32].copy_from_slice(&(records as u32).to_le_bytes());
        let (magic, count) = match tail {
            Tail::None => (None, 0),
            Tail::Gateway(rows) => (Some(b"M8CALLS\0"), rows.len()),
            Tail::Chunks(rows) => (Some(b"M8CHUNK2"), rows.len()),
        };
        if let Some(magic) = magic {
            assert!((1..=1_000_000).contains(&count));
            bytes.extend_from_slice(magic);
            bytes.extend_from_within(8..24);
            bytes.extend_from_slice(&(count as u32).to_le_bytes());
        }
        match tail {
            Tail::None => {}
            Tail::Gateway(rows) => {
                for times in rows {
                    for t in times {
                        bytes.extend_from_slice(&t.to_le_bytes());
                    }
                }
            }
            Tail::Chunks(turns) => {
                for (elapsed, append, parse) in turns {
                    bytes.extend_from_slice(&elapsed.to_le_bytes());
                    bytes.extend_from_slice(&u32::try_from(parse.len()).unwrap().to_le_bytes());
                    bytes.extend_from_slice(&append.to_le_bytes());
                    for t in parse {
                        bytes.extend_from_slice(&t.to_le_bytes());
                    }
                }
            }
        }
        bytes.resize(bytes.len().next_multiple_of(sector), 0);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unequal_fields_keep_record_order_and_wire_bytes() {
        for tail in [Tail::None, Tail::Gateway(&[[5, 6, 7, 8]])] {
            let gateway = matches!(tail, Tail::Gateway(_));
            let mut frame = Frame::new([9; 16], 3, 2);
            let rows = [(1u32, 3u32, 9u64), (0, 2, 17), (1, 4, 5)];
            for (field, cpu, value) in rows {
                frame.push(field as usize, cpu, value);
            }
            let mut expected = b"M8HIST1\0".to_vec();
            expected.extend_from_slice(&[9; 16]);
            expected.extend_from_slice(&[3, 0, 0, 0, 3, 0, 0, 0]);
            for (field, cpu, value) in rows {
                expected.extend(field.to_le_bytes());
                expected.extend(cpu.to_le_bytes());
                expected.extend(value.to_le_bytes());
                expected.extend(1u64.to_le_bytes());
            }
            if gateway {
                expected.extend_from_slice(b"M8CALLS\0");
                expected.extend_from_slice(&[9; 16]);
                expected.extend(1u32.to_le_bytes());
                for t in 5u64..9 {
                    expected.extend(t.to_le_bytes());
                }
            }
            expected.resize(256, 0);
            assert_eq!(frame.finish(256, &[2], tail), expected);
        }
    }

    #[test]
    fn sparse_fields_can_have_a_large_individual_capacity() {
        let mut frame = Frame::new([0; 16], 3, MAX_RECORDS / 2);
        frame.push(2, 0, 7);
        let bytes = frame.finish(64, &[0, 1], Tail::None);
        assert_eq!(&bytes[28..32], &1u32.to_le_bytes());
    }

    #[test]
    fn missing_fields_and_chunk_tail_survive_sector_rounding() {
        let token = nonce("00112233445566778899aabbccddeeff");
        let mut frame = Frame::new(token, 2, 1);
        frame.push(1, 7, 42);
        let bytes = frame.finish(128, &[0], Tail::Chunks(&[(11, 4, vec![3])]));
        assert_eq!(bytes.len(), 128);
        assert_eq!(&bytes[..8], b"M8HIST1\0");
        assert_eq!(bytes[8..24], token);
        assert_eq!(&bytes[24..32], &[2, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&bytes[32..40], &[1, 0, 0, 0, 7, 0, 0, 0]);
        assert_eq!(&bytes[40..48], &42u64.to_le_bytes());
        assert_eq!(&bytes[48..56], &1u64.to_le_bytes());
        assert_eq!(&bytes[56..64], b"M8CHUNK2");
        assert_eq!(bytes[64..80], token);
        assert_eq!(&bytes[80..84], &1u32.to_le_bytes());
        assert_eq!(&bytes[84..92], &11u64.to_le_bytes());
        assert_eq!(&bytes[92..96], &1u32.to_le_bytes());
        assert_eq!(&bytes[96..104], &4u64.to_le_bytes());
        assert_eq!(&bytes[104..112], &3u64.to_le_bytes());
        assert_eq!(bytes[112..], [0; 16]);
    }
}
