//! The first queue of Intel gigabit PCI functions. Each descriptor has a
//! private 2 KiB packet buffer and transfers ownership via DD and the tail.
const SLOTS: usize = 64;
const BUFFER: usize = 2048;
const FRAME: usize = 1514;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Family {
    E1000e,
    Igb,
}
fn family(device: u16) -> Option<Family> {
    match device {
        // 82574L, I217, I218 and I219 LM/V copper functions.
        0x10d3 | 0x153a | 0x153b | 0x1559 | 0x155a | 0x15a0 | 0x15a1 | 0x15a2 | 0x15a3 | 0x156f
        | 0x1570 | 0x15b7 | 0x15b8 | 0x15d7 | 0x15d8 | 0x15e3 => Some(Family::E1000e),
        // 82576, I210, I211, and I350 copper functions.
        0x10c9 | 0x10e8 | 0x1521 | 0x1523 | 0x1533 | 0x1539 | 0x157b => Some(Family::Igb),
        _ => None,
    }
}
fn tx_descriptor(family: Family, addr: u64, n: usize) -> [u32; 4] {
    let command = (1 << 24) | (1 << 25) | (1 << 27); // EOP, IFCS, RS
    let (cmd, info) = match family {
        Family::E1000e => (command, 0),
        Family::Igb => (command | (1 << 29) | (3 << 20), (n as u32) << 14), // DEXT, DTYP_DATA, PAYLEN
    };
    [addr as u32, (addr >> 32) as u32, n as u32 | cmd, info]
}
fn rx_completion(family: Family, d: [u32; 4]) -> Option<(usize, bool)> {
    let (status, bytes, errors) = match family {
        Family::E1000e => (d[3], d[2] & 0xffff, d[3] & 0x9700),
        Family::Igb => (d[2], d[3] & 0xffff, d[2] & 0x97000000),
    };
    (status & 1 != 0).then_some((bytes as usize, status & 2 != 0 && errors == 0))
}
#[cfg(target_os = "none")]
mod device;
#[cfg(target_os = "none")]
pub use device::{IntelNic, open};
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_formats_share_ownership_but_decode_different_fields() {
        for kind in [Family::E1000e, Family::Igb] {
            assert_eq!(rx_completion(kind, [0; 4]), None);
            let d = tx_descriptor(kind, 0x1234_5678_9abc, 1500);
            assert_eq!(&d[..2], &[0x56789abc, 0x1234]);
            assert_eq!(d[2] & 0xffff, 1500);
            assert_eq!(d[2] >> 29 & 1, u32::from(kind == Family::Igb));
        }
        assert_eq!(rx_completion(Family::Igb, [0, 0, 3, 70]), Some((70, true)));
        assert_eq!(
            rx_completion(Family::E1000e, [0, 0, 71, 3]),
            Some((71, true))
        );
        assert_eq!(
            rx_completion(Family::Igb, [0, 0, 0x01000003, 72]),
            Some((72, false))
        );
        assert_eq!(
            rx_completion(Family::E1000e, [0, 0, 73, 1]),
            Some((73, false))
        );
    }
}
