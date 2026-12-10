//! Physical storage transports. Each controller owns its DMA allocations
//! permanently, including after a timed-out command, until hardware reset.
#[cfg(target_os = "none")]
mod ahci;
#[cfg(any(target_os = "none", test))]
mod dma;
#[cfg(target_os = "none")]
mod nvme;
#[cfg(target_os = "none")]
mod hardware {
    use super::{ahci, nvme};
    use crate::{
        pci,
        sync::{InstallSlot, ThreadLock},
    };
    use alloc::vec::Vec;
    use iface_platform::Locked;

    pub(super) use crate::pci::{Registers, until};
    pub struct Disk {
        pub block_size: usize,
        pub block_count: u64,
        inner: Transport,
    }
    enum Transport {
        Nvme(ThreadLock<nvme::Controller>),
        Ahci(ThreadLock<ahci::Port>),
    }
    impl Disk {
        pub(super) fn nvme(c: nvme::Controller, size: usize, count: u64) -> Self {
            Self {
                block_size: size,
                block_count: count,
                inner: Transport::Nvme(ThreadLock::new(c)),
            }
        }
        pub(super) fn ahci(p: ahci::Port, size: usize, count: u64) -> Self {
            Self {
                block_size: size,
                block_count: count,
                inner: Transport::Ahci(ThreadLock::new(p)),
            }
        }
        pub fn read(&self, lba: u64, data: &mut [u8]) -> bool {
            if !self.bounds(lba, data.len()) {
                return false;
            }
            match &self.inner {
                Transport::Nvme(c) => {
                    c.with(|c| c.transfer(lba, Operation::Read(data), self.block_size))
                }
                Transport::Ahci(c) => {
                    c.with(|c| c.transfer(lba, Operation::Read(data), self.block_size))
                }
            }
        }
        pub fn write(&self, lba: u64, data: &[u8]) -> bool {
            if !self.bounds(lba, data.len()) {
                return false;
            }
            match &self.inner {
                Transport::Nvme(c) => {
                    c.with(|c| c.transfer(lba, Operation::Write(data), self.block_size))
                }
                Transport::Ahci(c) => {
                    c.with(|c| c.transfer(lba, Operation::Write(data), self.block_size))
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        pub fn interrupts(&self) -> Option<u64> {
            match &self.inner {
                Transport::Nvme(c) => c.with(|c| c.interrupts()),
                Transport::Ahci(_) => None,
            }
        }
        pub fn flush(&self) -> bool {
            match &self.inner {
                Transport::Nvme(c) => c.with(|c| c.flush()),
                Transport::Ahci(c) => c.with(|c| c.flush()),
            }
        }
        fn bounds(&self, lba: u64, n: usize) -> bool {
            n % self.block_size == 0
                && lba
                    .checked_add((n / self.block_size) as u64)
                    .is_some_and(|end| end <= self.block_count)
        }
    }
    pub(super) enum Operation<'a> {
        Read(&'a mut [u8]),
        Write(&'a [u8]),
    }
    impl Operation<'_> {
        pub(super) fn len(&self) -> usize {
            match self {
                Self::Read(v) => v.len(),
                Self::Write(v) => v.len(),
            }
        }
        pub(super) fn writing(&self) -> bool {
            matches!(self, Self::Write(_))
        }
        pub(super) fn prepare(&self, offset: usize, buf: &mut [u8]) {
            if let Self::Write(v) = self {
                buf.copy_from_slice(&v[offset..offset + buf.len()]);
            }
        }
        pub(super) fn finish(&mut self, offset: usize, buf: &[u8]) {
            if let Self::Read(v) = self {
                v[offset..offset + buf.len()].copy_from_slice(buf);
            }
        }
    }
    static DISKS: InstallSlot<Vec<Disk>> = InstallSlot::new();
    pub fn disks() -> &'static [Disk] {
        DISKS.get_ref().expect("physical storage inventory")
    }
    pub(crate) fn discover() {
        let mut disks = Vec::new();
        for f in pci::devices() {
            match f.class {
                0x010802 => {
                    if let Some(disk) = nvme::open(f.address) {
                        disks.push(disk);
                    }
                }
                0x010601 => ahci::open(f.address, &mut disks),
                _ => {}
            }
        }
        assert!(DISKS.install(disks));
    }
}
#[cfg(target_os = "none")]
pub(crate) use hardware::discover;
#[cfg(target_os = "none")]
pub use hardware::{Disk, disks};
