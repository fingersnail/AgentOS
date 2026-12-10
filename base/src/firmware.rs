//! UEFI descriptors have a versioned stride. At transition the active firmware page tables can still occupy boot-services
//! RAM. Use conventional memory until the kernel owns its translation tables.
pub(crate) struct Region {
    pub start: u64,
    pub bytes: u64,
    pub kind: u32,
    pub available: bool,
}

pub(crate) fn walk(map: &[u8], stride: usize, mut visit: impl FnMut(Region)) -> Option<()> {
    if stride < 40 || map.is_empty() || map.len() % stride != 0 {
        return None;
    }
    for row in map.chunks_exact(stride) {
        let kind = u32::from_le_bytes(row[..4].try_into().ok()?);
        let start = u64::from_le_bytes(row[8..16].try_into().ok()?);
        let pages = u64::from_le_bytes(row[24..32].try_into().ok()?);
        let attributes = u64::from_le_bytes(row[32..40].try_into().ok()?);
        let bytes = pages.checked_mul(4096)?;
        start.checked_add(bytes)?;
        if start % 4096 != 0 {
            return None;
        }
        visit(Region {
            start,
            bytes,
            kind,
            available: kind == 7 && attributes >> 63 == 0,
        });
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_ram_reserved_and_extended_stride() {
        let mut rows = [0; 3 * 48];
        for (i, kind) in [7u8, 10, 2].into_iter().enumerate() {
            let row = &mut rows[i * 48..(i + 1) * 48];
            row[0] = kind;
            row[8..16].copy_from_slice(&(0x1_0000_0000u64 + i as u64 * 4096).to_le_bytes());
            row[24] = 1;
        }
        let mut n = 0;
        walk(&rows, 48, |r| {
            assert_eq!(r.start, 0x1_0000_0000 + n * 4096);
            assert_eq!(r.bytes, 4096);
            assert_eq!(r.available, r.kind == 7);
            n += 1;
        })
        .unwrap();
        assert_eq!(n, 3);
        assert!(walk(&rows[..143], 48, |_| unreachable!()).is_none());
        rows[24..32].fill(255);
        assert!(walk(&rows, 48, |_| unreachable!()).is_none());
    }
}
