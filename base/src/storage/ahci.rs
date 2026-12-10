//! AHCI command slot 0 with a register H2D FIS and a contiguous PRDT.
use super::hardware::{Disk, Operation, Registers, until};
use crate::{memory::Pages, pci};
use alloc::vec::Vec;
use core::{
    mem::ManuallyDrop,
    sync::atomic::{Ordering, fence},
};

struct Buffers {
    headers: Pages,
    fis: Pages,
    table: Pages,
    data: Pages,
}
pub(super) struct Port {
    regs: Registers,
    base: usize,
    ram: ManuallyDrop<Buffers>,
    failed: bool,
}
impl Port {
    fn read(&self, off: usize) -> u32 {
        self.regs.read(self.base + off)
    }
    fn write(&self, off: usize, v: u32) {
        self.regs.write(self.base + off, v)
    }
    fn stop(regs: Registers, base: usize) -> bool {
        regs.write(base + 0x18, regs.read(base + 0x18) & !1);
        if !until(500, || regs.read(base + 0x18) & (1 << 15) == 0) {
            return false;
        }
        regs.write(base + 0x18, regs.read(base + 0x18) & !(1 << 4));
        until(500, || regs.read(base + 0x18) & (1 << 14) == 0)
    }
    fn run(&mut self, opcode: u8, lba: u64, sectors: u16, bytes: usize, write: bool) -> bool {
        if self.failed || bytes > 128 * 1024 {
            return false;
        }
        if !until(1000, || self.read(0x20) & 0x88 == 0 && self.read(0x38) == 0) {
            self.failed = true;
            return false;
        }
        let table_pa = self.ram.table.address() as u64;
        let data_pa = self.ram.data.address() as u64;
        let table = self.ram.table.as_mut_slice();
        super::dma::sata_table(table, opcode, lba, sectors, data_pa, bytes);
        let h = &mut self.ram.headers.as_mut_slice()[..32];
        h.fill(0);
        h[0] = 5 | (u8::from(write) << 6);
        h[2] = u8::from(bytes != 0);
        h[8..16].copy_from_slice(&table_pa.to_le_bytes());
        self.write(0x10, u32::MAX);
        fence(Ordering::Release);
        self.write(0x38, 1);
        if !until(10_000, || {
            self.read(0x38) & 1 == 0 || self.read(0x10) & 0x7d000000 != 0
        }) {
            self.failed = true;
            return false;
        }
        if self.read(0x10) & 0x7d000000 != 0 || self.read(0x20) & 1 != 0 {
            self.failed = true;
            return false;
        }
        fence(Ordering::Acquire);
        let actual = unsafe { ((self.ram.headers.address() + 4) as *const u32).read_volatile() };
        actual as usize == bytes
    }
    pub(super) fn flush(&mut self) -> bool {
        self.run(0xea, 0, 0, 0, false)
    }
    pub(super) fn transfer(&mut self, lba: u64, mut op: Operation<'_>, sector: usize) -> bool {
        let mut offset = 0;
        while offset < op.len() {
            let bytes = (op.len() - offset).min(128 * 1024);
            op.prepare(offset, &mut self.ram.data.as_mut_slice()[..bytes]);
            let write = op.writing();
            if !self.run(
                if write { 0x35 } else { 0x25 },
                lba + (offset / sector) as u64,
                (bytes / sector) as u16,
                bytes,
                write,
            ) {
                return false;
            }
            op.finish(offset, &self.ram.data.as_slice()[..bytes]);
            offset += bytes;
        }
        true
    }
    fn open(regs: Registers, base: usize, wide: bool) -> Option<Disk> {
        if regs.read(base + 0x28) & 0xf != 3 || !Self::stop(regs, base) {
            return None;
        }
        let buffers = Buffers {
            headers: Pages::allocate(1)?,
            fis: Pages::allocate(1)?,
            table: Pages::allocate(1)?,
            data: Pages::allocate(32)?,
        };
        if !wide
            && [
                &buffers.headers,
                &buffers.fis,
                &buffers.table,
                &buffers.data,
            ]
            .iter()
            .any(|p| p.address() as u64 + p.as_slice().len() as u64 > 1 << 32)
        {
            return None;
        }
        let mut p = Port {
            regs,
            base,
            ram: ManuallyDrop::new(buffers),
            failed: false,
        };
        regs.pair(base, p.ram.headers.address() as u64);
        regs.pair(base + 8, p.ram.fis.address() as u64);
        p.write(0x14, 0);
        p.write(0x30, u32::MAX);
        p.write(0x10, u32::MAX);
        p.write(0x18, p.read(0x18) | 1 << 4 | 1 << 2 | 1 << 1);
        p.write(0x18, p.read(0x18) | 1);
        if p.read(0x24) != 0x101 || !p.run(0xec, 0, 0, 512, false) {
            return None;
        }
        let id = p.ram.data.as_slice();
        let word = |i: usize| u16::from_le_bytes([id[2 * i], id[2 * i + 1]]);
        if word(83) & (1 << 10) == 0 {
            return None;
        }
        let count = u64::from_le_bytes(id[200..208].try_into().ok()?);
        let size = if word(106) & 0xd000 == 0x5000 {
            u32::from_le_bytes(id[234..238].try_into().ok()?).checked_mul(2)? as usize
        } else {
            512
        };
        if count == 0
            || count > 1 << 48
            || !(512..=65536).contains(&size)
            || !size.is_power_of_two()
        {
            return None;
        }
        Some(Disk::ahci(p, size, count))
    }
}
impl Drop for Port {
    fn drop(&mut self) {
        if Self::stop(self.regs, self.base) {
            self.regs.pair(self.base, 0);
            self.regs.pair(self.base + 8, 0);
            unsafe {
                ManuallyDrop::drop(&mut self.ram);
            }
        }
    }
}
pub(super) fn open(address: pci::Address, disks: &mut Vec<Disk>) {
    let Some(length) = address.aperture(5).map(|v| v.min(0x1100) as usize) else {
        return;
    };
    if length < 0x180 {
        return;
    }
    let Some(regs) = Registers::new(address, 5, length) else {
        return;
    };
    address.update16(4, |cmd| cmd | 6);
    if regs.read(0x24) & 1 != 0 {
        regs.write(0x28, regs.read(0x28) | 2);
        if !until(2000, || regs.read(0x28) & 0x11 == 0) {
            return;
        }
    }
    regs.write(4, (regs.read(4) | 1 << 31) & !2);
    let cap = regs.read(0);
    let implemented = regs.read(12);
    for i in 0..=((cap & 31) as usize) {
        let base = 0x100 + 0x80 * i;
        if base + 0x80 <= length
            && implemented & (1 << i) != 0
            && let Some(d) = Port::open(regs, base, cap >> 31 != 0)
        {
            disks.push(d);
        }
    }
}
