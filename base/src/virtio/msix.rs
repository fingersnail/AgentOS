//! One message-signalled completion vector per PCI function. All queues on a
//! function share its worker. INTx is retained for older transports.
use super::{Kind, in16, out16};
use crate::pci::{Address, Bar};
use crate::sync::ThreadLock;
use core::sync::atomic::{AtomicU32, Ordering::*};
use iface_platform::Locked;

const ENABLE: u16 = 1 << 15;
const FUNCTION_MASK: u16 = 1 << 14;

pub(super) enum Route {
    Pin(u8),
    Message(Msix),
}

pub(super) struct Msix {
    slot: usize,
    address: Address,
    capability: u8,
    entry: usize,
    cpu: AtomicU32,
    route_lock: ThreadLock<()>,
}

impl Msix {
    // The caller holds PCI. Device status is reset. PCI owns BAR placement,
    // and only the first 16-byte entry is exposed in the kernel MMIO window.
    pub(super) unsafe fn install(
        address: Address,
        slot: usize,
        port: u16,
        kind: Kind,
    ) -> Option<Self> {
        unsafe {
            let cap = address.cap(0x11)?;
            if cap > 0xf4 {
                return None;
            }
            let table = address.read(cap + 4);
            let Bar::Memory(base) = address.bar((table & 7) as u8)? else {
                return None;
            };
            let physical = base.checked_add(u64::from(table & !7))?;
            if physical.checked_add(15)? >= 1 << 52 {
                return None;
            }
            let entry = crate::memory::map_msix(slot as usize, physical);
            let this = Self {
                slot,
                address,
                capability: cap,
                entry,
                cpu: AtomicU32::new(0),
                route_lock: ThreadLock::new(()),
            };
            let original = (address.read(cap) >> 16) as u16;
            address.update16(cap + 2, |v| v | ENABLE | FUNCTION_MASK);
            if (address.read(cap) >> 16) as u16 & ENABLE == 0 {
                address.update16(cap + 2, |_| original & !ENABLE);
                return None;
            }
            this.program(0);
            let queues = if matches!(kind, Kind::Ethernet) { 2 } else { 1 };
            for q in 0..queues {
                out16(port + 14, q);
                out16(port + 22, 0);
                if in16(port + 22) != 0 {
                    address.update16(cap + 2, |_| original & !ENABLE);
                    return None;
                }
            }
            Some(this)
        }
    }

    fn vector(&self) -> u8 {
        0x60 + self.slot as u8
    }

    fn program(&self, cpu: u32) {
        let entry = self.entry as *mut u32;
        unsafe {
            entry.add(3).write_volatile(1);
            entry.add(3).read_volatile();
            entry.write_volatile(0xfee0_0000 | crate::smp::physical(cpu) << 12);
            entry.add(1).write_volatile(0);
            entry.add(2).write_volatile(self.vector().into());
            entry.add(3).write_volatile(0);
            entry.add(3).read_volatile();
        }
    }

    pub(super) fn unmask(&self) {
        self.address
            .update16(self.capability + 2, |v| v & !FUNCTION_MASK);
    }
}

impl Route {
    pub(super) fn vector(&self) -> u8 {
        match self {
            Self::Pin(line) => 0x50 + line,
            Self::Message(msix) => msix.vector(),
        }
    }
    pub(super) fn set_cpu(&self, cpu: u32) {
        match self {
            Self::Pin(line) => crate::ioapic::set_cpu(*line, cpu),
            Self::Message(msix) if msix.cpu.load(Relaxed) != cpu => msix.route_lock.with(|_| {
                if msix.cpu.load(Relaxed) != cpu {
                    msix.program(cpu);
                    msix.cpu.store(cpu, Relaxed);
                }
            }),
            Self::Message(_) => {}
        }
    }
}
