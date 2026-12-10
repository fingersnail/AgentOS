use super::{BUFFER, FRAME, Family, SLOTS, family, rx_completion, tx_descriptor};
use crate::{
    memory::Pages,
    pci::{self, Registers, irq::Source, until},
    sync::{InstallSlot, ThreadLock},
};
use core::{
    ptr,
    sync::atomic::{Ordering, fence},
};
use iface_net::NetworkError;
use iface_platform::Locked;

const RX: usize = 0x2800;
const TX: usize = 0x3800;
struct Ring {
    desc: Pages,
    packets: Pages,
    next: usize,
    clean: usize,
}
impl Ring {
    fn new() -> Option<Self> {
        Some(Self {
            desc: Pages::allocate(1)?,
            packets: Pages::allocate(SLOTS * BUFFER / 4096)?,
            next: 0,
            clean: 0,
        })
    }
    fn descriptor(&self, i: usize) -> *mut [u32; 4] {
        debug_assert!(i < SLOTS);
        (self.desc.address() + i * 16) as *mut _
    }
    fn packet(&self, i: usize) -> usize {
        debug_assert!(i < SLOTS);
        self.packets.address() + i * BUFFER
    }
    fn offer(&self, i: usize) {
        let p = self.packet(i) as u64;
        unsafe {
            self.descriptor(i)
                .write_volatile([p as u32, (p >> 32) as u32, 0, 0]);
        }
    }
    fn program(&self, regs: Registers, base: usize) {
        regs.pair(base, self.desc.address() as u64);
        regs.write(base + 8, (SLOTS * 16) as u32);
        regs.write(base + 0x10, 0);
        regs.write(base + 0x18, 0);
    }
}
pub struct IntelNic {
    regs: Registers,
    pub mac: [u8; 6],
    family: Family,
    irq: &'static Source,
    rx: ThreadLock<Ring>,
    tx: ThreadLock<Ring>,
}
impl IntelNic {
    pub fn generation(&self) -> u64 {
        self.irq.generation()
    }
    pub fn capacity(&self) -> usize {
        SLOTS - 1
    }
    pub fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError> {
        if frame.is_empty() || frame.len() > FRAME {
            return Err(NetworkError::Oversize);
        }
        if self.regs.read(8) & 2 == 0 {
            return Err(NetworkError::Busy);
        }
        self.tx.with(|q| {
            while q.clean != q.next {
                let dd = unsafe { q.descriptor(q.clean).cast::<u32>().add(3).read_volatile() };
                if dd & 1 == 0 {
                    break;
                }
                fence(Ordering::Acquire);
                q.clean = (q.clean + 1) % SLOTS;
            }
            let next = (q.next + 1) % SLOTS;
            if next == q.clean {
                return Err(NetworkError::Busy);
            }
            let buffer = q.packet(q.next);
            unsafe {
                ptr::copy_nonoverlapping(frame.as_ptr(), buffer as *mut u8, frame.len());
                q.descriptor(q.next).write_volatile(tx_descriptor(
                    self.family,
                    buffer as u64,
                    frame.len(),
                ));
            }
            fence(Ordering::Release);
            q.next = next;
            self.regs.write(TX + 0x18, next as u32);
            Ok(())
        })
    }
    pub fn receive(&self, out: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        self.rx.with(|q| {
            let i = q.next;
            let descriptor = q.descriptor(i);
            let status = unsafe {
                descriptor
                    .cast::<u32>()
                    .add(if self.family == Family::Igb { 2 } else { 3 })
                    .read_volatile()
            };
            if status & 1 == 0 {
                return Ok(None);
            }
            fence(Ordering::Acquire);
            let (len, ok) = rx_completion(self.family, unsafe { descriptor.read_volatile() })
                .ok_or(NetworkError::Io)?;
            if ok && len <= FRAME && out.len() < len {
                return Err(NetworkError::BufferTooSmall);
            }
            let result = if ok && (14..=FRAME).contains(&len) {
                unsafe {
                    ptr::copy_nonoverlapping(q.packet(i) as *const u8, out.as_mut_ptr(), len);
                }
                Ok(Some(len))
            } else {
                Err(NetworkError::Io)
            };
            q.offer(i);
            fence(Ordering::Release);
            self.regs.write(RX + 0x18, i as u32);
            q.next = (i + 1) % SLOTS;
            result
        })
    }
}
fn station_address(regs: Registers) -> Option<[u8; 6]> {
    let low = regs.read(0x5400);
    let high = regs.read(0x5404);
    let mut mac = [0; 6];
    mac[..4].copy_from_slice(&low.to_le_bytes());
    mac[4..].copy_from_slice(&(high as u16).to_le_bytes());
    if high >> 31 == 0 || mac == [0; 6] || mac[0] & 1 != 0 {
        for i in 0..3 {
            regs.write(0x14, 1 | (i << 2));
            if !until(20, || regs.read(0x14) & 2 != 0) {
                return None;
            }
            mac[2 * i as usize..2 * i as usize + 2]
                .copy_from_slice(&((regs.read(0x14) >> 16) as u16).to_le_bytes());
        }
    }
    (mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}
// Clause 22 management interface of the integrated copper PHY (address 1).
fn phy_control(regs: Registers, value: Option<u16>) -> Option<u16> {
    let op = value.map_or(2 << 26, |v| (1 << 26) | u32::from(v));
    regs.write(0x20, (1 << 21) | op);
    if !until(10, || regs.read(0x20) & (1 << 28) != 0) {
        return None;
    }
    let result = regs.read(0x20);
    (result & (1 << 30) == 0).then_some(result as u16)
}
fn negotiate(regs: Registers) {
    if regs.read(8) & 2 != 0 {
        return;
    }
    if let Some(control) = phy_control(regs, None) {
        // Exit power-down and isolation, retain advertised capabilities.
        phy_control(regs, Some((control & !0x0c00) | 0x1200));
        until(3500, || regs.read(8) & 2 != 0);
    }
}
fn attach(f: pci::Function, kind: Family) -> Option<IntelNic> {
    let regs = Registers::new(f.address, 0, 0x6000)?;
    f.address.update16(4, |v| v | 6);
    regs.write(0xd8, u32::MAX); // IMC
    regs.write(0x100, 0);
    regs.write(0x400, 0);
    regs.write(0, regs.read(0) | (1 << 26));
    if !until(100, || regs.read(0) & (1 << 26) == 0) {
        return None;
    }
    // Some controllers expose valid receive address registers without
    // asserting AUTO_RD. After the reload deadline, validate the address
    // or explicitly read the EEPROM before posting any descriptors.
    until(100, || regs.read(0x10) & (1 << 9) != 0);
    regs.write(0xd8, u32::MAX);
    let mac = station_address(regs)?;
    regs.write(0x5400, u32::from_le_bytes(mac[..4].try_into().ok()?));
    regs.write(
        0x5404,
        u32::from(u16::from_le_bytes([mac[4], mac[5]])) | (1 << 31),
    );
    let rx = Ring::new()?;
    let tx = Ring::new()?;
    let irq = pci::irq::prepare(f.address, Some(regs.ptr(0xc0) as usize), true)?;
    for i in 0..SLOTS {
        rx.offer(i);
    }
    rx.program(regs, RX);
    tx.program(regs, TX);
    regs.write(
        0,
        (regs.read(0) | (1 << 6)) & !((1 << 3) | (1 << 11) | (1 << 12)),
    ); // SLU, auto speed and duplex
    negotiate(regs);
    if kind == Family::Igb {
        regs.write(RX + 0xc, 2 | (1 << 25)); // SRRCTL: 2 KiB, advanced one-buffer
        regs.write(TX + 0x28, 8 | (1 << 8) | (1 << 16) | (1 << 25));
        regs.write(RX + 0x28, 8 | (8 << 8) | (1 << 16) | (1 << 25));
    } else {
        regs.write(0x5008, regs.read(0x5008) & !(1 << 15)); // legacy RX descriptors
        regs.write(TX + 0x28, regs.read(TX + 0x28) | (1 << 22));
    }
    regs.write(0x410, 8 | (8 << 10) | (6 << 20)); // copper IPG
    regs.write(0x400, 2 | 8 | (15 << 4) | (64 << 12)); // enable, pad short frames
    regs.write(0x100, 2 | (1 << 15) | (1 << 26)); // broadcast, strip CRC, 2 KiB
    fence(Ordering::Release);
    regs.write(RX + 0x18, (SLOTS - 1) as u32);
    if irq.msix() {
        if kind == Family::Igb {
            regs.write(0x1514, 1 << 4); // GPIE.MSIX_MODE
            regs.write(0x1700, 0x8080);
            regs.write(0x1740, 0x8000);
            regs.write(0x1524, 1); // EIMS
        } else {
            regs.write(0xe4, 0x80080808); // all queue and other causes to vector zero
        }
    }
    regs.read(0xc0);
    crate::apic::network_vector(irq.vector());
    irq.enable();
    regs.write(0xd0, 0x1f00000 | 0x95); // TXDW, LSC, RXDMT0, RXT0 and queue causes
    Some(IntelNic {
        regs,
        mac,
        irq,
        family: kind,
        rx: ThreadLock::new(rx),
        tx: ThreadLock::new(tx),
    })
}
static NIC: InstallSlot<IntelNic> = InstallSlot::new();
static INIT: ThreadLock<()> = ThreadLock::new(());
pub fn open() -> Option<&'static IntelNic> {
    INIT.with(|_| {
        if NIC.get_ref().is_none() {
            for &function in pci::devices() {
                if function.class >> 8 == 0x0200
                    && function.id as u16 == 0x8086
                    && let Some(kind) = family((function.id >> 16) as u16)
                    && let Some(nic) = attach(function, kind)
                {
                    assert!(NIC.install(nic));
                    break;
                }
            }
        }
        NIC.get_ref()
    })
}
