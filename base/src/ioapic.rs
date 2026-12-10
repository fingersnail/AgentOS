//! I/O APIC register windows and global interrupt bases come from MADT.
use crate::{
    acpi, memory,
    sync::{InstallSlot, ThreadLock},
};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use iface_platform::Locked;

#[derive(Clone, Copy, Default)]
struct Controller {
    va: usize,
    first: u32,
    last: u32,
}
impl Controller {
    // Serialize the shared IOREGSEL/IOWIN selector and data registers.
    fn access(self, index: u32, write: Option<u32>) -> u32 {
        unsafe {
            let r = self.va as *mut u32;
            r.write_volatile(index);
            if let Some(v) = write {
                r.add(4).write_volatile(v);
                v
            } else {
                r.add(4).read_volatile()
            }
        }
    }
}
static CHIPS: InstallSlot<([Controller; 8], usize)> = InstallSlot::new();
static REGISTERS: ThreadLock<()> = ThreadLock::new(());
static TARGETS: [AtomicU32; 256] = [const { AtomicU32::new(u32::MAX) }; 256];

pub(crate) unsafe fn init() {
    let legacy = acpi::IoApic {
        base: 0xfec00000,
        first: 0,
    };
    let chips = acpi::platform().filter(|p| p.io_count != 0).map_or_else(
        || {
            if crate::fw_cfg::present() {
                core::slice::from_ref(&legacy)
            } else {
                &[][..]
            }
        },
        |p| &p.controllers[..p.io_count],
    );
    let mut mapped = [Controller::default(); 8];
    for (i, c) in chips.iter().enumerate() {
        let va = unsafe { memory::map_mmio(c.base, 0x20) }.expect("I/O APIC window");
        let mut chip = Controller {
            va,
            first: c.first,
            last: c.first,
        };
        let version = chip.access(1, None);
        assert!(
            version != u32::MAX && version & 0xff != 0,
            "invalid I/O APIC version"
        );
        let max = (version >> 16) & 255;
        assert!(max <= 119, "invalid I/O APIC register count");
        chip.last = chip.first.checked_add(max).expect("I/O APIC GSI range");
        mapped[i] = chip;
    }
    assert!(CHIPS.install((mapped, chips.len())));
}

fn entry(line: u8) -> Option<(Controller, u32, u16)> {
    let iso = acpi::platform().and_then(|p| p.overrides.get(usize::from(line)).copied().flatten());
    let (gsi, flags) = iso.map_or((u32::from(line), 0), |v| (v.gsi, v.flags));
    let (chips, n) = CHIPS.get_ref()?;
    let chip = chips[..*n]
        .iter()
        .find(|c| (c.first..=c.last).contains(&gsi))?;
    Some((*chip, 0x10 + 2 * (gsi - chip.first), flags))
}
pub fn route(line: u8, vector: u8, level: bool) {
    let Some((chip, reg, flags)) = entry(line) else {
        return;
    };
    let cpu = crate::smp::physical(0);
    if cpu > 255 {
        return;
    }
    let level = match (flags >> 2) & 3 {
        1 => false,
        3 => true,
        _ => level,
    };
    REGISTERS.with(|_| {
        chip.access(reg, Some(1 << 16));
        chip.access(reg + 1, Some(cpu << 24));
        chip.access(
            reg,
            Some(u32::from(vector) | (u32::from(level) << 15) | (u32::from(flags & 3 == 3) << 13)),
        );
        TARGETS[line as usize].store(cpu, Relaxed);
    });
}
pub fn set_cpu(line: u8, cpu: u32) {
    let apic = crate::smp::physical(cpu);
    let target = &TARGETS[usize::from(line)];
    if apic > 255 || target.load(Relaxed) == apic {
        return;
    }
    if let Some((chip, reg, _)) = entry(line) {
        REGISTERS.with(|_| {
            chip.access(reg + 1, Some(apic << 24));
            target.store(apic, Relaxed);
        });
    }
}
