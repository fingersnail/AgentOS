#![no_std]
#![feature(allocator_api)]
#![forbid(unsafe_code)]

//! Hardware-isolated x86-64 execution. All addresses are guest virtual addresses.
extern crate alloc;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicI32, AtomicU8, AtomicU64, Ordering};
pub const PAGE_SIZE: usize = 4096;
pub const USER_TOP: u64 = 1 << 47;
/// A whole data page owned by a region. Its allocation has no object metadata
/// in the mapped bytes. Individual byte accesses can race with guest loads/stores.
#[repr(C, align(4096))]
pub struct RegionPageData(pub [AtomicU8; PAGE_SIZE]);

/// The Arc header and the page-aligned hardware backing occupy separate allocations.
pub struct RegionPage {
    data: Box<RegionPageData>,
}

impl RegionPage {
    pub fn from_data(data: Box<RegionPageData>) -> Self {
        Self { data }
    }
    pub fn as_ptr(&self) -> *const u8 {
        self.data.0.as_ptr().cast()
    }

    pub fn range(&self, offset: usize, len: usize) -> Result<&[AtomicU8], Error> {
        self.data
            .0
            .get(offset..offset.checked_add(len).ok_or(Error::InvalidRange)?)
            .ok_or(Error::InvalidRange)
    }
}

impl core::ops::Deref for RegionPage {
    type Target = RegionPageData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}
impl core::ops::DerefMut for RegionPage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

// Preserve construction and indexed byte access for existing providers.
#[allow(non_snake_case)]
pub fn RegionPage(bytes: [AtomicU8; PAGE_SIZE]) -> RegionPage {
    RegionPage::from_data(Box::new(RegionPageData(bytes)))
}

/// A pinned source for a byte-wise copy into a new, independent writable page.
#[derive(Clone, Copy)]
pub enum PageSource<'a> {
    Working(&'a RegionPage),
    Frozen(&'a ReadOnlyPage),
}

/// Allocate aligned domain backing in its final shared allocation. Only a handle
/// is placed on the caller's stack. The kernel publishes this service at domain install.
pub trait RegionPageAllocator: Send + Sync {
    /// Return a distinct writable page with all bytes set to zero.
    fn zeroed(&self) -> Arc<RegionPage>;

    /// Copy a prefix and zero the remaining bytes before returning the new page.
    fn page_with_prefix(&self, bytes: &[u8]) -> Result<Arc<RegionPage>, Error> {
        if bytes.len() > PAGE_SIZE {
            return Err(Error::InvalidRange);
        }
        let page = self.zeroed();
        self.write_range(&page, 0, bytes)?;
        Ok(page)
    }

    /// Populate a fresh writable page with byte-wise reads from the pinned source.
    fn duplicate(&self, source: PageSource<'_>) -> Arc<RegionPage> {
        let page = self.zeroed();
        match source {
            PageSource::Working(src) => self.copy_page(src, &page),
            PageSource::Frozen(src) => src.copy_to(&page),
        }
        page
    }

    /// Copy a pinned page for a user fault or mapping edit that can run out of memory.
    fn try_duplicate(&self, source: PageSource<'_>) -> Result<Arc<RegionPage>, Error> {
        let page = self.page_with_prefix(&[])?;
        match source {
            PageSource::Working(src) => self.copy_page(src, &page),
            PageSource::Frozen(src) => src.copy_to(&page),
        }
        Ok(page)
    }

    fn read_range(&self, page: &RegionPage, offset: usize, dst: &mut [u8]) -> Result<(), Error> {
        for (from, to) in page.range(offset, dst.len())?.iter().zip(dst) {
            *to = from.load(core::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }
    fn write_range(&self, page: &RegionPage, offset: usize, src: &[u8]) -> Result<(), Error> {
        for (to, from) in page.range(offset, src.len())?.iter().zip(src) {
            to.store(*from, core::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }
    fn copy_page(&self, src: &RegionPage, dst: &RegionPage) {
        for (from, to) in src.0.iter().zip(&dst.0) {
            to.store(
                from.load(core::sync::atomic::Ordering::Relaxed),
                core::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

/// The data allocation stays in place. Safe consumers can only read its bytes.
pub struct ReadOnlyPage(Arc<RegionPage>);

/// Executable mappings require the same immutable backing as committed data.
pub use ReadOnlyPage as ExecutablePage;

impl ReadOnlyPage {
    /// Transfer a committed page before publishing it to other readers.
    /// A strong alias or an upgradable weak alias can still write the source.
    pub fn seal(mut page: Arc<RegionPage>) -> Result<Arc<Self>, Arc<RegionPage>> {
        if Arc::get_mut(&mut page).is_none() {
            return Err(page);
        }
        Ok(Arc::new(Self(page)))
    }

    /// Commit a private page while allowing a task to recover from allocation failure.
    pub fn try_seal(mut page: Arc<RegionPage>) -> Result<Arc<Self>, Error> {
        Arc::get_mut(&mut page).ok_or(Error::Busy)?;
        Arc::try_new(Self(page)).map_err(|_| Error::Exhausted)
    }

    /// Address of the aligned data, valid while the caller holds the pin.
    pub fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }

    pub fn read_range(&self, offset: usize, dst: &mut [u8]) -> Result<(), Error> {
        for (source, byte) in self.0.range(offset, dst.len())?.iter().zip(dst) {
            *byte = source.load(core::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn copy_to(&self, dst: &RegionPage) {
        for (source, target) in self.0.0.iter().zip(&dst.0) {
            target.store(
                source.load(core::sync::atomic::Ordering::Relaxed),
                core::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    pub fn byte(&self, index: usize) -> u8 {
        self.0.0[index].load(core::sync::atomic::Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegionMode {
    Shared,
    CopyOnWrite,
}

pub struct WrittenPage {
    pub address: u64,
    pub page: Arc<RegionPage>,
}

impl Default for RegionPage {
    fn default() -> Self {
        RegionPage([const { AtomicU8::new(0) }; PAGE_SIZE])
    }
}

const _: () =
    assert!(size_of::<RegionPageData>() == PAGE_SIZE && align_of::<RegionPageData>() == PAGE_SIZE);
/// Reserved by the domain mechanism. RDI carries the voluntary completion status.
pub const FINISH: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    Read,
    ReadWrite,
    ReadExecute,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRange,
    InvalidRegisters,
    Overlap,
    Unmapped,
    Permission,
    Exhausted,
    Busy,
    Destroyed,
    Finished,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Registers {
    pub rip: u64,
    pub rsp: u64,
    pub rflags: u64,
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub fs_base: u64,
    pub gs_base: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Syscall {
        number: u64,
        args: [u64; 6],
    },
    PageFault {
        address: u64,
        access: Access,
        present: bool,
    },
    Exception {
        vector: u8,
        error: u64,
    },
    UnsupportedInt80,
    Preempted,
    Finished {
        status: u64,
    },
}

/// Monotonic totals on the CPU repairing a first write to a COW mapping.
/// Coalesced shootdowns count only IPIs actually sent by that repair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CowCounters {
    pub exclusive_faults: u64,
    pub copies: u64,
    pub ipis: u64,
}

pub trait Domains: Send + Sync {
    /// Sample an online CPU without allocating or taking a lock.
    /// Individual fields can advance independently during a concurrent fault.
    fn cow_counters(&self, _cpu: u32) -> Option<CowCounters> {
        None
    }

    fn create(&self) -> Result<Arc<dyn AddressSpace>, Error>;
}
pub trait AddressSpace: Send + Sync {
    /// Allocate private zeroed frames, initializing their prefix before publication.
    fn map(
        &self,
        address: u64,
        length: usize,
        protection: Protection,
        initial: &[u8],
    ) -> Result<(), Error>;
    /// Map existing region pages in order. Each live leaf holds its own pin.
    /// The backing is mutable data, so only Read and ReadWrite are supported.
    fn map_region(
        &self,
        _address: u64,
        _length: usize,
        _protection: Protection,
        _mode: RegionMode,
        _backing: &[Arc<RegionPage>],
    ) -> Result<(), Error> {
        Err(Error::Permission)
    }
    /// Map committed data read-only or as the source of private first-write copies.
    fn map_frozen_region(
        &self,
        _address: u64,
        _length: usize,
        _protection: Protection,
        _mode: RegionMode,
        _backing: &[Arc<ReadOnlyPage>],
    ) -> Result<(), Error> {
        Err(Error::Permission)
    }
    /// Freeze the written COW pages in this range and rearm first-write faults.
    fn take_written(&self, _address: u64, _length: usize) -> Result<Vec<WrittenPage>, Error> {
        Err(Error::Permission)
    }
    /// Map sealed, committed pages RX in order without copying their bytes.
    fn map_executable(
        &self,
        _address: u64,
        _length: usize,
        _pages: &[Arc<ExecutablePage>],
    ) -> Result<(), Error> {
        Err(Error::Permission)
    }
    fn unmap(&self, address: u64, length: usize) -> Result<(), Error>;
    /// Change the permissions of an entire mapped range, preserving its contents.
    fn protect(&self, _address: u64, _length: usize, _protection: Protection) -> Result<(), Error> {
        Err(Error::Permission)
    }
    fn read(&self, address: u64, output: &mut [u8]) -> Result<(), Error>;
    fn write(&self, address: u64, input: &[u8]) -> Result<(), Error>;
    /// Copy user data while sibling threads may execute. Mappings stay stable
    /// for this call. Concurrent writes can be observed at byte granularity.
    fn read_user(&self, address: u64, output: &mut [u8]) -> Result<(), Error> {
        self.read(address, output)
    }
    fn write_user(&self, address: u64, input: &[u8]) -> Result<(), Error> {
        self.write(address, input)
    }
    fn execution(self: Arc<Self>, registers: Registers) -> Result<Box<dyn Execution>, Error>;
    fn destroy(&self) -> Result<(), Error>;
}
/// A live condition on a runtime-owned word. All supplied words must still
/// equal their expected values at the syscall. A mismatch takes the normal exit.
#[derive(Clone, Copy)]
pub enum ScalarGuard<'a> {
    U64(&'a AtomicU64, u64),
    I32(&'a AtomicI32, i32),
}

/// Lifetime counts for one execution. A freshly created execution starts at zero.
/// Observers can keep the handle across runs and after this execution exits.
#[derive(Default)]
pub struct ExecutionFaultCounters {
    repaired: AtomicU64,
    local_cow_flushes: AtomicU64,
}

impl ExecutionFaultCounters {
    /// User page faults successfully resolved by the domain before resuming the
    /// same execution. Faults returned to the caller are counted by that caller.
    pub fn repaired_user_faults(&self) -> u64 {
        self.repaired.load(Ordering::Relaxed)
    }

    /// Individual-address INVPCID instructions actually issued on the CPU
    /// repairing this execution's COW fault. Remote shootdowns, context-wide
    /// invalidations, and writes by a supervisor belong to other operations.
    pub fn cow_local_pcid_flushes(&self) -> u64 {
        self.local_cow_flushes.load(Ordering::Relaxed)
    }

    /// Provider entry point, called once for each successful in-domain retry.
    /// The two monotonic counters may be observed independently.
    pub fn record_repair(&self, local_cow_flushes: u64) {
        if local_cow_flushes != 0 {
            self.local_cow_flushes
                .fetch_add(local_cow_flushes, Ordering::Relaxed);
        }
        self.repaired.fetch_add(1, Ordering::Relaxed);
    }
}

pub trait Execution: Send {
    /// A shared observation handle for this execution, including its earlier runs.
    fn fault_counters(&self) -> Arc<ExecutionFaultCounters>;
    fn registers(&self) -> Registers;
    fn set_registers(&mut self, registers: Registers) -> Result<(), Error>;
    fn run(&mut self) -> Result<Exit, Error>;
    /// Authorize constant, argument-independent replies for this run only.
    /// Each pair is (syscall number, result). The runtime supplies live guards
    /// for asynchronous work such as pending signals. Use ordinary run() when
    /// tracing, retrying, or processing a signal. Every exit expires the grant.
    /// Unsupported policies and domains dispatch through the ordinary path.
    fn run_with_scalar_returns(
        &mut self,
        _calls: &[(u64, u64)],
        _guards: &[ScalarGuard<'_>],
    ) -> Result<Exit, Error> {
        self.run()
    }
}
