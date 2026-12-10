use super::{Gas, Platform, parse};
use crate::{
    boot::Source,
    machine::{in8, out8},
    sync::InstallSlot,
};
use core::{arch::asm, ptr, slice};

static PLATFORM: InstallSlot<Platform> = InstallSlot::new();
pub(crate) fn platform() -> Option<&'static Platform> {
    PLATFORM.get_ref()
}

// Before the kernel replaces CR3, Multiboot maps the low GiB, and EFI
// supplies identity mappings plus the descriptor bounds for its tables.
pub(crate) unsafe fn discover(source: Source) {
    let view = |address: u64, n: usize| {
        let end = address.checked_add(n as u64)?;
        if address == 0 || end > 1 << 52 {
            return None;
        }
        match source {
            Source::Multiboot(_) if end > 1 << 30 => return None,
            Source::Efi(h) => {
                let map = unsafe { h.memory_map.bytes() };
                let mut accessible = false;
                crate::firmware::walk(map, h.descriptor_size, |r| {
                    if matches!(r.kind, 2..=7 | 9 | 10)
                        && address >= r.start
                        && end <= r.start + r.bytes
                    {
                        accessible = true;
                    }
                })?;
                if !accessible {
                    return None;
                }
            }
            _ => {}
        }
        Some(unsafe { slice::from_raw_parts(address as *const u8, n) })
    };
    let firmware = match source {
        Source::Efi(h) => parse(view, h.rsdp),
        Source::Multiboot(_) => {
            let ebda = u64::from(unsafe { ptr::read_volatile(0x40e as *const u16) }) << 4;
            let ranges = [
                if (0x80000..0xa0000).contains(&ebda) {
                    ebda..(ebda + 1024).min(0xa0000)
                } else {
                    0..0
                },
                0xe0000..0x100000,
            ];
            ranges
                .into_iter()
                .flat_map(|r| r.step_by(16))
                .find_map(|addr| {
                    if view(addr, 8)? != b"RSD PTR " {
                        return None;
                    }
                    parse(view, addr)
                })
        }
    };
    if let Some(p) = firmware {
        assert!(PLATFORM.install(p));
    }
}

#[derive(Clone, Copy)]
enum Register {
    Port(u16),
    Memory(usize),
}
fn register(g: Gas, width: u8) -> Option<Register> {
    let bytes = usize::from(width / 8);
    if g.bits < width || g.address == 0 {
        return None;
    }
    let end = g.address.checked_add(bytes as u64)?;
    match g.space {
        1 if end <= 65536 => Some(Register::Port(g.address as u16)),
        0 if g.address % bytes as u64 == 0 => unsafe {
            crate::memory::map_mmio(g.address, bytes).map(Register::Memory)
        },
        _ => None,
    }
}
impl Register {
    unsafe fn read16(self) -> u16 {
        match self {
            Self::Port(p) => {
                let v: u16;
                unsafe {
                    asm!("in ax,dx",in("dx")p,out("ax")v,options(nostack));
                }
                v
            }
            Self::Memory(a) => unsafe { (a as *const u16).read_volatile() },
        }
    }
    unsafe fn write16(self, value: u16) {
        match self {
            Self::Port(p) => unsafe {
                asm!("out dx,ax",in("dx")p,in("ax")value,options(nostack));
            },
            Self::Memory(a) => unsafe { (a as *mut u16).write_volatile(value) },
        }
    }
    unsafe fn write8(self, value: u8) {
        match self {
            Self::Port(p) => unsafe { out8(p, value) },
            Self::Memory(a) => unsafe { (a as *mut u8).write_volatile(value) },
        }
    }
}
pub(crate) fn shutdown() {
    let Some(p) = platform() else { return };
    let (Some(types), Some(a)) = (p.sleep, p.pm[0].and_then(|g| register(g, 16))) else {
        return;
    };
    let b = p.pm[1].and_then(|g| register(g, 16));
    unsafe {
        let control_a = super::s5_control(a.read16(), types[0]);
        let control_b = b.map(|r| (r, super::s5_control(r.read16(), types[1])));
        a.write16(control_a);
        if let Some((r, v)) = control_b {
            r.write16(v);
        }
    }
}
pub fn reboot() -> ! {
    unsafe {
        asm!("cli", options(nostack));
        if let Some((g, value)) = platform().and_then(|p| p.reset)
            && let Some(reg) = register(g, 8)
        {
            reg.write8(value);
        }
        for _ in 0..100_000 {
            let s = in8(0x64);
            if s != 0xff && s & 2 == 0 {
                out8(0x64, 0xfe);
                break;
            }
            core::hint::spin_loop();
        }
        let empty = [0u8; 10];
        asm!("lidt [{}]","int3","ud2",in(reg)empty.as_ptr(),options(noreturn));
    }
}
