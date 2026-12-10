use crate::apic::LocalCpu;
use iface_platform::Clock;
#[derive(Clone, Copy)]
pub(crate) struct Registers {
    va: usize,
    len: usize,
}
impl Registers {
    pub(crate) fn new(address: super::Address, bar: u8, len: usize) -> Option<Self> {
        let super::Bar::Memory(base) = address.bar(bar)? else {
            return None;
        };
        // The caller matches the controller class before sizing its BAR.
        if len as u64 > address.aperture(bar)? {
            return None;
        }
        let va = unsafe { crate::memory::map_mmio(base, len)? };
        Some(Self { va, len })
    }
    pub(crate) fn ptr(self, off: usize) -> *mut u32 {
        assert!(off % 4 == 0 && off <= self.len - 4);
        (self.va + off) as *mut u32
    }
    pub(crate) fn read(self, off: usize) -> u32 {
        unsafe { self.ptr(off).read_volatile() }
    }
    pub(crate) fn write(self, off: usize, v: u32) {
        unsafe { self.ptr(off).write_volatile(v) }
    }
    pub(crate) fn pair(self, off: usize, v: u64) {
        self.write(off, v as u32);
        self.write(off + 4, (v >> 32) as u32);
    }
}

pub(crate) fn until(ms: u32, mut ready: impl FnMut() -> bool) -> bool {
    let end = LocalCpu.now_ns().saturating_add(u64::from(ms) * 1_000_000);
    loop {
        if ready() {
            return true;
        }
        if LocalCpu.now_ns() >= end {
            return false;
        }
        core::hint::spin_loop();
    }
}
