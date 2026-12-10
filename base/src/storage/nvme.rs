//! NVM command set, one outstanding command per synchronous queue. A
//! completion is consumed only after its phase, queue ID and CID agree.
use super::{
    dma::prp2,
    hardware::{Disk, Operation, Registers, until},
};
use crate::{memory::Pages, pci};
use core::{
    mem::ManuallyDrop,
    sync::atomic::{Ordering, fence},
};

struct Queue {
    sq: Pages,
    cq: Pages,
    tail: usize,
    head: usize,
    count: usize,
    phase: u32,
    cid: u16,
}
impl Queue {
    fn new(count: usize) -> Option<Self> {
        Some(Self {
            sq: Pages::allocate(1)?,
            cq: Pages::allocate(1)?,
            tail: 0,
            head: 0,
            count,
            phase: 1,
            cid: 0,
        })
    }
}
struct Resources {
    admin: Queue,
    io: Queue,
    data: Pages,
    list: Pages,
}
pub(super) struct Controller {
    regs: Registers,
    irq: Option<&'static pci::irq::Source>,
    ram: ManuallyDrop<Resources>,
    stride: usize,
    ns: u32,
    max_bytes: usize,
    failed: bool,
    timeout: u32,
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.regs.write(0x14, self.regs.read(0x14) & !1);
        if until(self.timeout, || self.regs.read(0x1c) & 1 == 0) {
            unsafe {
                ManuallyDrop::drop(&mut self.ram);
            }
        }
        // If hardware cannot quiesce, these pages still belong to it.
    }
}
impl Controller {
    fn command(&mut self, ioq: bool, mut command: [u32; 16]) -> bool {
        if self.failed {
            return false;
        }
        let regs = self.regs;
        let id = usize::from(ioq);
        let queue = if ioq {
            &mut self.ram.io
        } else {
            &mut self.ram.admin
        };
        let cid = queue.cid;
        queue.cid = cid.wrapping_add(1);
        command[0] |= u32::from(cid) << 16;
        let dest = (queue.sq.address() + queue.tail * 64) as *mut [u32; 16];
        unsafe {
            dest.write_volatile(command);
        }
        fence(Ordering::Release);
        queue.tail = (queue.tail + 1) % queue.count;
        let interrupt = self.irq.filter(|_| ioq).map(|irq| (irq, irq.generation()));
        regs.write(0x1000 + 2 * id * self.stride, queue.tail as u32);
        let cq = (queue.cq.address() + queue.head * 16) as *const u32;
        // Interrupts may be masked during early boot. After a bounded wait
        // for the completion message, the CQ phase remains authoritative.
        if let Some((irq, before)) = interrupt {
            until(1, || irq.generation() != before);
        }
        let mut result = 0;
        if !until(self.timeout.max(5000), || {
            result = unsafe { cq.add(3).read_volatile() };
            result >> 16 & 1 == queue.phase || regs.read(0x1c) & 2 != 0
        }) || regs.read(0x1c) & 2 != 0
        {
            self.failed = true;
            return false;
        }
        fence(Ordering::Acquire);
        if result as u16 != cid || unsafe { cq.add(2).read_volatile() } >> 16 != id as u32 {
            self.failed = true;
            return false;
        }
        super::dma::advance_cq(&mut queue.head, &mut queue.phase, queue.count);
        regs.write(0x1000 + (2 * id + 1) * self.stride, queue.head as u32);
        result >> 17 == 0
    }
    fn identify(&mut self, ns: u32, cns: u32) -> bool {
        self.ram.data.as_mut_slice()[..4096].fill(0);
        let mut cmd = [0; 16];
        cmd[0] = 6;
        cmd[1] = ns;
        cmd[10] = cns;
        pair(&mut cmd, 6, self.ram.data.address() as u64);
        self.command(false, cmd)
    }
    #[cfg(feature = "diagnostics")]
    pub(super) fn interrupts(&self) -> Option<u64> {
        self.irq.map(|i| i.generation())
    }
    pub(super) fn flush(&mut self) -> bool {
        let mut cmd = [0; 16];
        cmd[1] = self.ns;
        self.command(true, cmd)
    }
    pub(super) fn transfer(&mut self, lba: u64, mut op: Operation<'_>, sector: usize) -> bool {
        if self.failed {
            return false;
        }
        let max = (self.max_bytes / sector).min(65536) * sector;
        if max == 0 {
            return false;
        }
        let first = self.ram.data.address() as u64;
        let list_pa = self.ram.list.address() as u64;
        let mut offset = 0;
        while offset < op.len() {
            let n = (op.len() - offset).min(max);
            op.prepare(offset, &mut self.ram.data.as_mut_slice()[..n]);
            let list = unsafe { core::slice::from_raw_parts_mut(list_pa as *mut u64, 1024) };
            let Some(next) = prp2(first, n, list_pa, list) else {
                return false;
            };
            let mut cmd = [0; 16];
            cmd[0] = if op.writing() { 1 } else { 2 };
            cmd[1] = self.ns;
            pair(&mut cmd, 6, first);
            pair(&mut cmd, 8, next);
            pair(&mut cmd, 10, lba + (offset / sector) as u64);
            cmd[12] = (n / sector - 1) as u32;
            if !self.command(true, cmd) {
                return false;
            }
            op.finish(offset, &self.ram.data.as_slice()[..n]);
            offset += n;
        }
        true
    }
}
fn pair(cmd: &mut [u32; 16], index: usize, value: u64) {
    cmd[index] = value as u32;
    cmd[index + 1] = (value >> 32) as u32;
}
pub(super) fn open(address: pci::Address) -> Option<Disk> {
    let aperture = usize::try_from(address.aperture(0)?).ok()?.min(1 << 20);
    let regs = Registers::new(address, 0, aperture)?;
    if aperture < 0x1000 + 16 {
        return None;
    }
    address.update16(4, |v| v | 6);
    let low = regs.read(0);
    let high = regs.read(4);
    let count = ((low & 0xffff) as usize + 1).min(32);
    let stride = 4usize << (high & 15);
    if count < 2
        || high >> 16 & 15 != 0
        || high & (1 << 5) == 0
        || 0x1000 + 3 * stride + 4 > aperture
    {
        return None;
    }
    let timeout = ((low >> 24) + 1) * 500;
    regs.write(0x14, regs.read(0x14) & !1);
    if !until(timeout, || regs.read(0x1c) & 1 == 0) {
        return None;
    }
    let irq = pci::irq::prepare(address, None, false);
    let ram = Resources {
        admin: Queue::new(count)?,
        io: Queue::new(count)?,
        data: Pages::allocate(768)?,
        list: Pages::allocate(2)?,
    };
    let mut c = Controller {
        regs,
        irq,
        ram: ManuallyDrop::new(ram),
        stride,
        ns: 1,
        max_bytes: 768 * 4096,
        failed: false,
        timeout,
    };
    let depth = (count - 1) as u32;
    if let Some(source) = irq {
        source.enable();
    }
    if !irq.is_some_and(|s| s.msix()) {
        regs.write(0x0c, u32::MAX);
    }
    regs.write(0x24, depth | (depth << 16));
    regs.pair(0x28, c.ram.admin.sq.address() as u64);
    regs.pair(0x30, c.ram.admin.cq.address() as u64);
    regs.write(0x14, 1 | (6 << 16) | (4 << 20));
    if !until(timeout, || regs.read(0x1c) & 3 != 0) || regs.read(0x1c) & 3 != 1 || !c.identify(0, 1)
    {
        return None;
    }
    let mdts = c.ram.data.as_slice()[77];
    if (1..10).contains(&mdts) {
        c.max_bytes = c
            .max_bytes
            .min(4096usize.checked_shl(u32::from(mdts)).unwrap_or(usize::MAX));
    }
    if c.identify(0, 2) {
        c.ns = u32::from_le_bytes(c.ram.data.as_slice()[..4].try_into().ok()?);
    }
    if c.ns == 0 || !c.identify(c.ns, 0) {
        return None;
    }
    let id = c.ram.data.as_slice();
    let blocks = u64::from_le_bytes(id[..8].try_into().ok()?);
    let format = usize::from(id[26] & 15);
    let lbaf = &id[128 + 4 * format..132 + 4 * format];
    if blocks == 0
        || format > usize::from(id[25])
        || lbaf[..2] != [0, 0]
        || !(9..=16).contains(&lbaf[2])
    {
        return None;
    }
    let sector = 1usize << lbaf[2];
    let mut cq = [0; 16];
    cq[0] = 5;
    pair(&mut cq, 6, c.ram.io.cq.address() as u64);
    cq[10] = 1 | (depth << 16);
    cq[11] = 1 | (u32::from(irq.is_some()) << 1);
    if !c.command(false, cq) {
        return None;
    }
    let mut sq = [0; 16];
    sq[0] = 1;
    pair(&mut sq, 6, c.ram.io.sq.address() as u64);
    sq[10] = cq[10];
    sq[11] = 1 | 1 << 16;
    if !c.command(false, sq) {
        return None;
    }
    if irq.is_some_and(|s| !s.msix()) {
        regs.write(0x10, 1);
    }
    Some(Disk::nvme(c, sector, blocks))
}
