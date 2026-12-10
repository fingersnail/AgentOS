//! One vector per physical function. The source remains masked until the
//! driver has initialized its rings. Legacy pins may be shared with virtio.
use super::{Address, Bar};
use crate::{apic, sync::InstallSlot};
use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) const MESSAGES: Range<u8> = 0x90..0xa0;
enum Route {
    Msix { cap: u8, entry: usize },
    Msi { cap: u8 },
    Pin(u8),
}
pub(crate) struct Source {
    address: Address,
    vector: u8,
    route: Route,
    // Hardware-specific read-to-clear register for a pin or message NIC.
    cause: Option<usize>,
    generation: AtomicU64,
}
static SOURCES: [InstallSlot<Source>; 16] = [const { InstallSlot::new() }; 16];

impl Source {
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub(crate) fn vector(&self) -> u8 {
        self.vector
    }
    pub(crate) fn msix(&self) -> bool {
        matches!(self.route, Route::Msix { .. })
    }
    pub(crate) fn enable(&self) {
        let dest = 0xfee0_0000 | crate::smp::physical(0) << 12;
        match self.route {
            Route::Msix { cap, entry } => unsafe {
                self.address.update16(cap + 2, |v| v | 0xc000);
                let table = entry as *mut u32;
                table.add(3).write_volatile(1);
                table.add(3).read_volatile();
                table.write_volatile(dest);
                table.add(1).write_volatile(0);
                table.add(2).write_volatile(self.vector.into());
                table.add(3).write_volatile(0);
                table.add(3).read_volatile();
                self.address.update16(cap + 2, |v| v & !0x4000);
            },
            Route::Msi { cap } => {
                let flags = (self.address.read(cap) >> 16) as u16;
                let wide = flags & 0x80 != 0;
                self.address.update16(cap + 2, |v| v & !0x71);
                self.address.write(cap + 4, dest);
                if wide {
                    self.address.write(cap + 8, 0);
                }
                let data = if wide { cap + 12 } else { cap + 8 };
                self.address.update16(data, |_| self.vector.into());
                if flags & 0x100 != 0 {
                    self.address
                        .write(data + 4, self.address.read(data + 4) & !1);
                }
                self.address.update16(cap + 2, |v| v | 1);
            }
            Route::Pin(line) => {
                crate::ioapic::route(line, self.vector, true);
                self.address.update16(4, |v| v & !(1 << 10));
            }
        }
    }
}

fn table(address: Address) -> Option<Route> {
    let cap = address.cap(0x11).filter(|&c| c <= 0xf4)?;
    let field = address.read(cap + 4);
    let bar = (field & 7) as u8;
    let offset = u64::from(field & !7);
    let Bar::Memory(base) = address.bar(bar)? else {
        return None;
    };
    if offset.checked_add(16)? > address.aperture(bar)? {
        return None;
    }
    let entry = unsafe { crate::memory::map_mmio(base.checked_add(offset)?, 16)? };
    Some(Route::Msix { cap, entry })
}
/// Called during single-threaded PCI bring-up. NVMe uses a message only;
/// its legacy pin could remain asserted until software advances the CQ.
pub(crate) fn prepare(
    address: Address,
    cause: Option<usize>,
    prefer_msi: bool,
) -> Option<&'static Source> {
    if crate::smp::physical(0) > 255 {
        return None;
    }
    let i = SOURCES.iter().position(|s| s.get_ref().is_none())?;
    let msi = || {
        address
            .cap(5)
            .filter(|&cap| cap <= 0xe8)
            .map(|cap| Route::Msi { cap })
    };
    let route = if prefer_msi {
        msi().or_else(|| table(address))
    } else {
        table(address).or_else(msi)
    }
    .or_else(|| {
        let line = address.read(0x3c) as u8;
        (cause.is_some() && (1..16).contains(&line)).then_some(Route::Pin(line))
    })?;
    let vector = match route {
        Route::Pin(line) => 0x50 + line,
        _ => {
            let vector = MESSAGES.start + i as u8;
            apic::install_handler(vector, apic::Handler::Pci).ok()?;
            vector
        }
    };
    SOURCES[i].install(Source {
        address,
        vector,
        route,
        cause,
        generation: AtomicU64::new(0),
    });
    SOURCES[i].get_ref()
}
pub(crate) fn dispatch(vector: u8) {
    for source in SOURCES.iter().filter_map(InstallSlot::get_ref) {
        if source.vector == vector
            && source
                .cause
                .is_none_or(|reg| unsafe { (reg as *const u32).read_volatile() != 0 })
        {
            source.generation.fetch_add(1, Ordering::Release);
        }
    }
}
