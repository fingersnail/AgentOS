//! Build the NVMe PRP2 field and chained PRP lists for a contiguous DMA
//! allocation. A list page's final entry is a link only when another page
//! follows. The first transfer page may start at a nonzero offset.
pub(super) fn prp2(first: u64, len: usize, list_pa: u64, list: &mut [u64]) -> Option<u64> {
    if len == 0 || first & 3 != 0 {
        return None;
    }
    first.checked_add(len as u64)?;
    let rest = len.saturating_sub(4096 - (first as usize & 4095));
    if rest == 0 {
        return Some(0);
    }
    let second = (first & !4095) + 4096;
    let pages = rest.div_ceil(4096);
    if pages == 1 {
        return Some(second);
    }
    if list_pa & 4095 != 0 || list.len() % 512 != 0 {
        return None;
    }
    let mut page = 0;
    for (i, slot) in list.iter_mut().enumerate() {
        if i % 512 == 511 && pages - page > 1 {
            *slot = list_pa.checked_add(((i + 1) * 8) as u64)?;
        } else {
            *slot = second.checked_add(4096 * page as u64)?;
            page += 1;
            if page == pages {
                return Some(list_pa);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unaligned_first_and_chain_boundary() {
        let mut list = [0; 1024];
        let f = 0x1800;
        assert_eq!(prp2(f, 2048, 0x800000, &mut list), Some(0));
        assert_eq!(prp2(f, 2049, 0x800000, &mut list), Some(0x2000));
        assert_eq!(
            prp2(f, 2048 + 512 * 4096, 0x800000, &mut list),
            Some(0x800000)
        );
        assert_eq!(list[511], 0x2000 + 511 * 4096);
        assert_eq!(
            prp2(f, 2048 + 513 * 4096, 0x800000, &mut list),
            Some(0x800000)
        );
        assert_eq!(&list[511..514], &[0x801000, 0x201000, 0x202000]);
        assert!(prp2(f, 2048 + 513 * 4096, 0x800000, &mut list[..512]).is_none());
    }
}

// AHCI command table: CFIS starts at byte zero and PRDT starts at 128.
// The data byte count is zero-based and a non-data command has no PRD.
pub(super) fn sata_table(
    table: &mut [u8],
    opcode: u8,
    lba: u64,
    sectors: u16,
    data_pa: u64,
    bytes: usize,
) {
    assert!(lba < 1 << 48 && bytes <= 1 << 22);
    table[..144].fill(0);
    table[..4].copy_from_slice(&[0x27, 0x80, opcode, 0]);
    let address = lba.to_le_bytes();
    table[4..7].copy_from_slice(&address[..3]);
    table[7] = 0x40;
    table[8..11].copy_from_slice(&address[3..6]);
    table[12..14].copy_from_slice(&sectors.to_le_bytes());
    if bytes != 0 {
        table[128..136].copy_from_slice(&data_pa.to_le_bytes());
        table[140..144].copy_from_slice(&((bytes as u32 - 1) | (1 << 31)).to_le_bytes());
    }
}

pub(super) fn advance_cq(head: &mut usize, phase: &mut u32, count: usize) {
    *head += 1;
    if *head == count {
        *head = 0;
        *phase ^= 1;
    }
}
#[cfg(test)]
mod sata_tests {
    use super::*;
    #[test]
    fn lba48_dma_and_nondata_command() {
        let mut b = [255; 144];
        sata_table(&mut b, 0x35, 0x123456abcdef, 256, 0x123456780, 131072);
        assert_eq!(
            &b[..14],
            &[
                0x27, 0x80, 0x35, 0, 0xef, 0xcd, 0xab, 0x40, 0x56, 0x34, 0x12, 0, 0, 1
            ]
        );
        assert_eq!(
            u64::from_le_bytes(b[128..136].try_into().unwrap()),
            0x123456780
        );
        assert_eq!(u32::from_le_bytes(b[140..].try_into().unwrap()), 0x8001ffff);
        sata_table(&mut b, 0xea, 0, 0, 0, 0);
        assert_eq!(&b[128..], &[0; 16]);
    }
    #[test]
    fn cq_reverses_phase_on_each_wrap() {
        let (mut head, mut phase) = (0, 1);
        for expected in [(1, 1), (0, 0), (1, 0), (0, 1)] {
            advance_cq(&mut head, &mut phase, 2);
            assert_eq!((head, phase), expected);
        }
    }
}
