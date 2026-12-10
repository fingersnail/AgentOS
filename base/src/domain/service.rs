use super::{
    cpu::{self, Saved},
    pages::Map,
};
use crate::{apic::LocalCpu, smp, sync::ThreadLock};
use agent_assembly::Registry;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use iface_domain::{
    AddressSpace, CowCounters, Domains, Error, ExecutablePage, Execution, ExecutionFaultCounters,
    Exit, Protection, RegionMode, RegionPage, RegionPageAllocator, Registers, ScalarGuard,
    WrittenPage,
};
use iface_measure::{Measurements, Record};
use iface_platform::{BootConfig, Clock, Locked};

pub fn record(measure: &dyn Measurements, kind: &'static str, ns: u64) {
    measure.record(Record {
        time_ns: LocalCpu.now_ns(),
        cpu: smp::current(),
        kind: kind.into(),
        object: None,
        activity: None,
        cause: None,
        value: ns,
    });
}
struct Service(Arc<dyn Measurements>);
struct Space {
    map: ThreadLock<Option<Map>>,
    runners: Arc<AtomicUsize>,
    active: Arc<AtomicU32>,
    measure: Arc<dyn Measurements>,
}
struct Thread {
    space: Arc<Space>,
    faults: Arc<ExecutionFaultCounters>,
    saved: Saved,
}

// Entry increments under the map lock, so destroy and page retirement cannot
// miss a new runner. Once back in kernel CR3 the runner only releases its pin.
// The separate counter stays live through Space even if Map is later removed.
struct Running<'a>(&'a AtomicUsize);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}
impl RegionPageAllocator for Service {
    fn zeroed(&self) -> Arc<RegionPage> {
        super::zeroed_page()
    }
    fn page_with_prefix(&self, bytes: &[u8]) -> Result<Arc<RegionPage>, Error> {
        super::page_with_prefix(bytes, crate::memory::domain_page)
    }
    fn try_duplicate(&self, source: iface_domain::PageSource<'_>) -> Result<Arc<RegionPage>, Error> {
        super::duplicate_page(source)
    }
    fn read_range(&self, page: &RegionPage, offset: usize, dst: &mut [u8]) -> Result<(), Error> {
        super::read_region(page, offset, dst)
    }
    fn write_range(&self, page: &RegionPage, offset: usize, src: &[u8]) -> Result<(), Error> {
        super::write_region(page, offset, src)
    }
    fn copy_page(&self, src: &RegionPage, dst: &RegionPage) {
        super::copy_region(src, dst);
    }
}
struct CowCounts {
    exclusive: AtomicU64,
    copies: AtomicU64,
    ipis: AtomicU64,
}
static COW: [crate::sync::CacheLine<CowCounts>; smp::MAX_CPUS] = [const {
    crate::sync::CacheLine(CowCounts {
        exclusive: AtomicU64::new(0),
        copies: AtomicU64::new(0),
        ipis: AtomicU64::new(0),
    })
}; smp::MAX_CPUS];

pub(super) fn record_cow(copied: bool, ipis: u32) {
    let row = &COW[smp::current() as usize].0;
    let counter = if copied { &row.copies } else { &row.exclusive };
    counter.fetch_add(1, Ordering::Relaxed);
    if ipis != 0 {
        row.ipis.fetch_add(u64::from(ipis), Ordering::Relaxed);
    }
}

impl Domains for Service {
    fn cow_counters(&self, cpu: u32) -> Option<CowCounters> {
        if cpu >= smp::count() {
            return None;
        }
        let row = &COW[cpu as usize].0;
        Some(CowCounters {
            exclusive_faults: row.exclusive.load(Ordering::Relaxed),
            copies: row.copies.load(Ordering::Relaxed),
            ipis: row.ipis.load(Ordering::Relaxed),
        })
    }

    fn create(&self) -> Result<Arc<dyn AddressSpace>, Error> {
        let map = Map::new()?;
        Ok(Arc::new(Space {
            runners: map.runners.clone(),
            active: map.active.clone(),
            map: ThreadLock::new(Some(map)),
            measure: self.0.clone(),
        }))
    }
}
impl Space {
    fn with<T>(&self, f: impl FnOnce(&mut Map) -> Result<T, Error>) -> Result<T, Error> {
        self.map
            .with(|slot| f(slot.as_mut().ok_or(Error::Destroyed)?))
    }
}
impl AddressSpace for Space {
    fn map(&self, va: u64, len: usize, p: Protection, bytes: &[u8]) -> Result<(), Error> {
        self.with(|m| m.map(va, len, p, bytes))
    }
    fn map_region(
        &self,
        va: u64,
        len: usize,
        p: Protection,
        mode: RegionMode,
        backing: &[Arc<RegionPage>],
    ) -> Result<(), Error> {
        self.with(|m| m.map_region(va, len, p, mode, backing))
    }
    fn map_frozen_region(
        &self,
        va: u64,
        len: usize,
        p: Protection,
        mode: RegionMode,
        pages: &[Arc<iface_domain::ReadOnlyPage>],
    ) -> Result<(), Error> {
        self.with(|m| m.map_frozen_region(va, len, p, mode, pages))
    }
    fn take_written(&self, va: u64, len: usize) -> Result<Vec<WrittenPage>, Error> {
        self.with(|m| m.take_written(va, len))
    }
    fn map_executable(
        &self,
        va: u64,
        len: usize,
        pages: &[Arc<ExecutablePage>],
    ) -> Result<(), Error> {
        self.with(|m| m.map_executable(va, len, pages))
    }
    fn unmap(&self, va: u64, len: usize) -> Result<(), Error> {
        self.with(|m| m.unmap(va, len))
    }
    fn protect(&self, va: u64, len: usize, p: Protection) -> Result<(), Error> {
        self.with(|m| m.protect(va, len, p))
    }
    fn read(&self, va: u64, output: &mut [u8]) -> Result<(), Error> {
        self.with(|m| m.read(va, output))
    }
    fn write(&self, va: u64, input: &[u8]) -> Result<(), Error> {
        self.with(|m| m.write(va, input))
    }
    fn read_user(&self, va: u64, output: &mut [u8]) -> Result<(), Error> {
        self.with(|m| m.read_user(va, output))
    }
    fn write_user(&self, va: u64, input: &[u8]) -> Result<(), Error> {
        self.with(|m| m.write_user(va, input))
    }
    fn execution(self: Arc<Self>, registers: Registers) -> Result<Box<dyn Execution>, Error> {
        self.with(|_| Ok(()))?;
        Ok(Box::new(Thread {
            space: self,
            saved: Saved::new(registers)?,
            faults: Arc::default(),
        }))
    }
    fn destroy(&self) -> Result<(), Error> {
        let old = self.map.with(|slot| {
            if self.runners.load(Ordering::Acquire) != 0 {
                return Err(Error::Busy);
            }
            Ok(slot.take())
        })?;
        drop(old);
        Ok(())
    }
}
impl Execution for Thread {
    fn fault_counters(&self) -> Arc<ExecutionFaultCounters> {
        self.faults.clone()
    }
    fn registers(&self) -> Registers {
        self.saved.regs
    }
    fn set_registers(&mut self, r: Registers) -> Result<(), Error> {
        if self.saved.finished() {
            return Err(Error::Finished);
        }
        self.saved.regs = cpu::check(r)?;
        Ok(())
    }
    fn run(&mut self) -> Result<Exit, Error> {
        self.run_with_scalar_returns(&[], &[])
    }
    fn run_with_scalar_returns(
        &mut self,
        calls: &[(u64, u64)],
        guards: &[ScalarGuard<'_>],
    ) -> Result<Exit, Error> {
        if self.saved.finished() {
            return Err(Error::Finished);
        }
        let measure = self.space.measure.enabled();
        let mut calls = if measure { &[][..] } else { calls };
        // Pin the translation and enter on the same CPU in one IRQ-off window.
        // The map lock is released before user execution. A COW retry below
        // starts a fresh window after servicing the fault in kernel context.
        let (mut translation, mut irq, mut bit) = self.space.map.with(|slot| {
            let irq = crate::sync::IrqGuard::new();
            let bit = 1 << smp::current();
            let m = slot.as_ref().ok_or(Error::Destroyed)?;
            let count = self.space.runners.fetch_add(1, Ordering::Relaxed) + 1;
            self.space.active.fetch_or(bit, Ordering::Release);
            if crate::timing::active() {
                crate::timing::mark("domain.enter", u64::from(smp::current()), count as u64);
            }
            Ok::<_, Error>((m.translation(), irq, bit))
        })?;
        let running = Running(&self.space.runners);
        let start = measure.then(|| LocalCpu.now_ns());
        let result = loop {
            let exit = cpu::run(&mut self.saved, translation, &irq, calls, guards);
            // Clear while still pinned to this CPU in the kernel root. A subsequent
            // entry must acquire the map lock and observe its latest generation.
            self.space.active.fetch_and(!bit, Ordering::Release);
            drop(irq);
            let Ok(Exit::PageFault {
                address,
                access,
                present,
            }) = exit
            else {
                break exit;
            };
            let updated = self.space.map.with(|slot| {
                let m = slot.as_mut().ok_or(Error::Destroyed)?;
                Ok::<_, Error>(
                    m.retry_fault(address, access, present, &self.faults)?
                        .then(|| {
                            let irq = crate::sync::IrqGuard::new();
                            let bit = 1 << smp::current();
                            self.space.active.fetch_or(bit, Ordering::Release);
                            (m.translation(), irq, bit)
                        }),
                )
            })?;
            let Some(next) = updated else {
                break exit;
            };
            (translation, irq, bit) = next;
            calls = &[]; // The fault retry gets an ordinary dispatch boundary.
        };
        let elapsed = start.map(|start| LocalCpu.now_ns() - start);
        drop(running);
        if result.is_ok()
            && let Some(elapsed) = elapsed
        {
            record(self.space.measure.as_ref(), "domain.run.ns", elapsed);
        }
        result
    }
}
pub fn install(r: &mut Registry) {
    super::controls::configure(r.require::<Arc<dyn BootConfig>>().as_ref());
    let service = Service(r.require::<Arc<dyn Measurements>>().clone());
    let service = Arc::new(service);
    r.provide::<Arc<dyn Domains>>(service.clone());
    r.provide::<Arc<dyn RegionPageAllocator>>(service);
}
