//! PCI configuration mechanism #1. All CF8/CFC transactions, including
//! sub-dword writes to Command, share one lock across device classes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Bar {
    Io(u32),
    Memory(u64),
}
fn decode_bar(low: u32, high: Option<u32>) -> Option<Bar> {
    if low == u32::MAX {
        return None;
    }
    if low & 1 != 0 {
        return (low & !3 != 0).then_some(Bar::Io(low & !3));
    }
    let hi = match low >> 1 & 3 {
        0 => 0,
        2 => u64::from(high?) << 32,
        _ => return None,
    };
    let addr = hi | u64::from(low & !15);
    (addr != 0).then_some(Bar::Memory(addr))
}

#[cfg(target_os = "none")]
mod bus {
    use super::{Bar, decode_bar};
    use crate::sync::{InstallSlot, ThreadLock};
    use alloc::vec::Vec;
    use core::arch::asm;
    use iface_platform::Locked;
    static CONFIG: ThreadLock<()> = ThreadLock::new(());
    static DEVICES: InstallSlot<Vec<Function>> = InstallSlot::new();

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Address(u16);
    impl Address {
        pub fn slot(self) -> u8 {
            ((self.0 >> 3) & 31) as u8
        }
        fn select(self, off: u8) {
            let key = 0x80000000 | (u32::from(self.0) << 8) | u32::from(off & !3);
            unsafe {
                asm!("out dx,eax",in("dx")0xcf8u16,in("eax")key,options(nostack));
            }
        }
        pub fn read(self, off: u8) -> u32 {
            CONFIG.with(|_| {
                self.select(off);
                let v;
                unsafe {
                    asm!("in eax,dx",in("dx")0xcfcu16,out("eax")v,options(nostack));
                }
                v
            })
        }
        pub fn update16(self, off: u8, change: impl FnOnce(u16) -> u16) -> u16 {
            assert!(off & 1 == 0);
            CONFIG.with(|_| {
                self.select(off);
                let port = 0xcfcu16 + u16::from(off & 2);
                let v: u16;
                unsafe {
                    asm!("in ax,dx",in("dx")port,out("ax")v,options(nostack));
                }
                let v = change(v);
                unsafe {
                    asm!("out dx,ax",in("dx")port,in("ax")v,options(nostack));
                }
                v
            })
        }
        pub fn write(self, off: u8, v: u32) {
            assert_eq!(off & 3, 0);
            CONFIG.with(|_| {
                self.select(off);
                unsafe {
                    asm!("out dx,eax",in("dx")0xcfcu16,in("eax")v,options(nostack));
                }
            })
        }
        pub fn bar(self, index: u8) -> Option<Bar> {
            if index >= 6 {
                return None;
            }
            let reg = 16 + 4 * index;
            let low = self.read(reg);
            let high = (low & 7 == 4 && index < 5).then(|| self.read(reg + 4));
            decode_bar(low, high)
        }
        pub fn aperture(self, index: u8) -> Option<u64> {
            if index >= 6 {
                return None;
            }
            let reg = 16 + 4 * index;
            CONFIG.with(|_| unsafe {
                let read = |off| {
                    self.select(off);
                    let v: u32;
                    asm!("in eax,dx",in("dx")0xcfcu16,out("eax")v,options(nostack));
                    v
                };
                let write = |off, v: u32| {
                    self.select(off);
                    asm!("out dx,eax",in("dx")0xcfcu16,in("eax")v,options(nostack));
                };
                let low = read(reg);
                if low & 1 != 0 || !matches!(low & 6, 0 | 4) {
                    return None;
                }
                let wide = low & 6 == 4;
                if wide && index == 5 {
                    return None;
                }
                let high = if wide { read(reg + 4) } else { 0 };
                self.select(4);
                let cmd: u16;
                asm!("in ax,dx",in("dx")0xcfcu16,out("ax")cmd,options(nostack));
                asm!("out dx,ax",in("dx")0xcfcu16,in("ax")cmd&!3,options(nostack));
                write(reg, u32::MAX);
                if wide {
                    write(reg + 4, u32::MAX);
                }
                let mask_low = read(reg) & !15;
                let mask_high = if wide { read(reg + 4) } else { u32::MAX };
                write(reg, low);
                if wide {
                    write(reg + 4, high);
                }
                self.select(4);
                asm!("out dx,ax",in("dx")0xcfcu16,in("ax")cmd,options(nostack));
                let mask = u64::from(mask_high) << 32 | u64::from(mask_low);
                let size = mask.wrapping_neg();
                size.is_power_of_two().then_some(size)
            })
        }
        pub fn cap(self, kind: u8) -> Option<u8> {
            if self.read(4) & (1 << 20) == 0 {
                return None;
            }
            let mut cap = self.read(0x34) as u8 & !3;
            let mut seen = 0u64;
            while cap >= 0x40 {
                let bit = 1u64 << (cap / 4);
                if seen & bit != 0 {
                    return None;
                }
                seen |= bit;
                let v = self.read(cap);
                if v as u8 == kind {
                    return Some(cap);
                }
                cap = (v >> 8) as u8 & !3;
            }
            None
        }
    }
    #[derive(Clone, Copy)]
    pub(crate) struct Function {
        pub address: Address,
        pub id: u32,
        pub class: u32,
    }
    pub(crate) fn scan() {
        let mut devices = Vec::new();
        for bus in 0u16..256 {
            for slot in 0u16..32 {
                let first = Address(bus << 8 | slot << 3);
                let id = first.read(0);
                if id as u16 == 0xffff {
                    continue;
                }
                let count = if first.read(12) & (0x80 << 16) != 0 {
                    8
                } else {
                    1
                };
                for f in 0..count {
                    let address = Address(first.0 | f);
                    let id = if f == 0 { id } else { address.read(0) };
                    if id as u16 != 0xffff {
                        devices.push(Function {
                            address,
                            id,
                            class: address.read(8) >> 8,
                        });
                    }
                }
            }
        }
        assert!(DEVICES.install(devices));
    }
    pub(crate) fn devices() -> &'static [Function] {
        DEVICES.get_ref().expect("PCI enumeration")
    }
}
#[cfg(target_os = "none")]
pub(crate) use bus::*;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bar_width_and_flags() {
        assert_eq!(decode_bar(0xc001, None), Some(Bar::Io(0xc000)));
        assert_eq!(decode_bar(0xfeb00008, None), Some(Bar::Memory(0xfeb00000)));
        assert_eq!(decode_bar(0x0000000c, Some(3)), Some(Bar::Memory(3 << 32)));
        assert_eq!(decode_bar(4, None), None);
        assert_eq!(decode_bar(0, None), None);
    }
}

#[cfg(target_os = "none")]
mod registers;
#[cfg(target_os = "none")]
pub(crate) use registers::{Registers, until};
#[cfg(target_os = "none")]
pub(crate) mod irq;
