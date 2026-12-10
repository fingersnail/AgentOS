//! User data pages and four-level page tables. The same bookkeeping runs in host tests.
use super::InvalidationCounts;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    ops::Range,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
use iface_domain::{
    Access, Error, ExecutablePage, PAGE_SIZE as PAGE, Protection, RegionMode, RegionPage, USER_TOP,
    WrittenPage,
};

const P: u64 = 1;
const W: u64 = 2;
const U: u64 = 4;
const NX: u64 = 1 << 63;

#[cfg(target_os = "none")]
type Frame = crate::memory::Pages;

#[cfg(test)]
#[repr(align(4096))]
struct HostPage(core::cell::UnsafeCell<[u8; PAGE]>);
#[cfg(test)]
struct Frame(alloc::boxed::Box<HostPage>);
#[cfg(test)]
impl Frame {
    fn user_page(prefix: &[u8]) -> Option<Self> {
        let mut frame = Self::allocate(1)?;
        frame.as_mut_slice()[..prefix.len()].copy_from_slice(prefix);
        Some(frame)
    }
    fn recycle_table(self) {
        assert!(self.as_slice().iter().all(|&b| b == 0));
    }
    fn allocate(n: usize) -> Option<Self> {
        assert_eq!(n, 1);
        Some(Self(alloc::boxed::Box::new(HostPage(
            core::cell::UnsafeCell::new([0; PAGE]),
        ))))
    }
    fn address(&self) -> usize {
        self.0.0.get().addr()
    }
    fn as_slice(&self) -> &[u8] {
        unsafe { &*self.0.0.get() }
    }
    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.0.get_mut()
    }
}

fn frame() -> Result<Frame, Error> {
    Frame::user_page(&[]).ok_or(Error::Exhausted)
}

fn entry(table: &Frame, slot: usize, bits: u64) {
    debug_assert!(slot < 512);
    // Each table is one permanently aligned, owned frame. The space lock serializes
    // software updates. An aligned atomic store publishes a complete entry to the walker.
    unsafe { (&*(table.address() as *const AtomicU64).add(slot)).store(bits, Ordering::Release) }
}
fn range(va: u64, len: usize) -> Result<Range<u64>, Error> {
    let end = va.checked_add(len as u64).ok_or(Error::InvalidRange)?;
    if va < PAGE as u64 || va >= USER_TOP || end > USER_TOP {
        return Err(Error::InvalidRange);
    }
    Ok(va..end)
}
fn pages(va: u64, len: usize) -> Result<core::iter::StepBy<Range<u64>>, Error> {
    if len == 0 || !va.is_multiple_of(PAGE as u64) || !len.is_multiple_of(PAGE) {
        return Err(Error::InvalidRange);
    }
    Ok(range(va, len)?.step_by(PAGE))
}
fn prefix(level: u8, va: u64) -> u64 {
    va >> (12 + 9 * level)
}
fn slot(level: u8, va: u64) -> usize {
    (prefix(level, va) & 511) as usize
}

struct Table {
    frame: Frame,
    children: usize,
}
enum Backing {
    Private(Frame),
    Region(Arc<RegionPage>),
    Frozen(Arc<iface_domain::ReadOnlyPage>),
    Executable(Arc<ExecutablePage>),
}

impl Backing {
    fn physical_address(&self) -> usize {
        let address = match self {
            Self::Private(frame) => return frame.address(),
            Self::Region(page) => page.as_ptr().addr(),
            Self::Frozen(page) | Self::Executable(page) => page.as_ptr().addr(),
        };
        // The Arc pins one aligned heap page, including when the heap spans
        // scattered frames. Only the hardware entry needs the physical address.
        #[cfg(target_os = "none")]
        let address =
            crate::memory::physical_address(address).expect("pinned domain page outside RAM");
        address
    }

    fn read(&self, at: usize, dst: &mut [u8]) {
        match self {
            Self::Private(f) => dst.copy_from_slice(&f.as_slice()[at..at + dst.len()]),
            Self::Frozen(page) | Self::Executable(page) => unsafe {
                core::ptr::copy_nonoverlapping(page.as_ptr().add(at), dst.as_mut_ptr(), dst.len());
            },
            Self::Region(page) => super::read_region(page, at, dst).unwrap(),
        }
    }

    fn write(&mut self, at: usize, src: &[u8]) {
        match self {
            Self::Private(f) => f.as_mut_slice()[at..at + src.len()].copy_from_slice(src),
            Self::Frozen(_) | Self::Executable(_) => unreachable!("write access was checked before copying"),
            Self::Region(page) => super::write_region(page, at, src).unwrap(),
        }
    }
}

struct Leaf {
    frame: Backing,
    protection: Protection,
    cow: bool,
    written: bool,
}

// A physical root can be reused after destruction. A fresh generation distinguishes
// both that case and quiescent updates that do not send a remote shootdown.
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .expect("address space generation exhausted")
}

pub(super) struct Map {
    root: Frame,
    pcid: u16,
    generation: u64,
    tables: BTreeMap<(u8, u64), Table>,
    leaves: BTreeMap<u64, Leaf>,
    pub runners: Arc<AtomicUsize>,
    pub active: Arc<AtomicU32>,
}
impl Map {
    pub fn new() -> Result<Self, Error> {
        let root = frame()?;
        #[cfg(target_os = "none")]
        entry(&root, 256, crate::memory::supervisor_branch());
        let generation = next_generation();
        Ok(Self {
            root,
            pcid: (1 + (generation - 1) % 4095) as u16,
            generation,
            tables: BTreeMap::new(),
            leaves: BTreeMap::new(),
            runners: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicU32::new(0)),
        })
    }
    pub fn root(&self) -> usize {
        self.root.address()
    }
    pub fn translation(&self) -> (usize, u64, u16) {
        (self.root(), self.generation, self.pcid)
    }
    fn invalidate(&mut self, _va: u64, _len: usize) -> InvalidationCounts {
        let _old = core::mem::replace(&mut self.generation, next_generation());
        #[cfg(target_os = "none")]
        {
            crate::smp::invalidate_user(
                self.active.load(Ordering::Acquire),
                self.pcid,
                _va as usize,
                _len,
                _old,
                self.generation,
            )
        }
        #[cfg(not(target_os = "none"))]
        {
            InvalidationCounts::default()
        }
    }
    pub fn retry_fault(
        &mut self,
        address: u64,
        access: Access,
        present: bool,
        faults: &iface_domain::ExecutionFaultCounters,
    ) -> Result<bool, Error> {
        if present {
            if access != Access::Write {
                return Ok(false);
            }
            let Some(counts) = self.cow_fault(address)? else {
                return Ok(false);
            };
            counts.record_repair(faults);
            return Ok(true);
        }
        // A sibling can install a previously absent PTE before the faulting
        // walker reaches the kernel. Check the final mapping under its lock.
        let retry = self
            .leaves
            .get(&(address & !(PAGE as u64 - 1)))
            .is_some_and(|leaf| match access {
                Access::Read => true,
                Access::Write => leaf.protection == Protection::ReadWrite,
                Access::Execute => leaf.protection == Protection::ReadExecute,
            });
        if retry {
            faults.record_repair(0);
            #[cfg(all(feature = "diagnostics", target_os = "none"))]
            super::mapping_stats::resumed();
        }
        Ok(retry)
    }
    fn link(&mut self, level: u8, va: u64, bits: u64) {
        let i = slot(level, va);
        if level == 3 {
            entry(&self.root, i, bits);
        } else {
            let parent = self
                .tables
                .get_mut(&(level + 1, prefix(level + 1, va)))
                .unwrap();
            entry(&parent.frame, i, bits);
            if bits == 0 {
                parent.children -= 1;
            } else {
                parent.children += 1;
            }
        }
    }
    pub fn map(
        &mut self,
        va: u64,
        len: usize,
        perm: Protection,
        initial: &[u8],
    ) -> Result<(), Error> {
        if initial.len() > len {
            return Err(Error::InvalidRange);
        }
        self.map_pages(va, len, perm, false, |index| {
            let src = initial.get(index * PAGE..).unwrap_or_default();
            let data =
                Frame::user_page(&src[..PAGE.min(src.len())]).ok_or(Error::Exhausted)?;
            Ok(Backing::Private(data))
        })
    }

    pub fn map_region(
        &mut self,
        va: u64,
        len: usize,
        perm: Protection,
        mode: RegionMode,
        backing: &[Arc<RegionPage>],
    ) -> Result<(), Error> {
        if perm == Protection::ReadExecute {
            return Err(Error::Permission);
        }
        if backing.len().checked_mul(PAGE) != Some(len) {
            return Err(Error::InvalidRange);
        }
        self.map_pages(va, len, perm, mode == RegionMode::CopyOnWrite, |index| {
            Ok(Backing::Region(backing[index].clone()))
        })
    }

    pub fn map_frozen_region(
        &mut self,
        va: u64,
        len: usize,
        perm: Protection,
        mode: RegionMode,
        pages: &[Arc<iface_domain::ReadOnlyPage>],
    ) -> Result<(), Error> {
        if perm == Protection::ReadExecute
            || (perm == Protection::ReadWrite && mode == RegionMode::Shared)
        {
            return Err(Error::Permission);
        }
        if pages.len().checked_mul(PAGE) != Some(len) {
            return Err(Error::InvalidRange);
        }
        self.map_pages(va, len, perm, mode == RegionMode::CopyOnWrite, |i| {
            Ok(Backing::Frozen(pages[i].clone()))
        })
    }

    pub fn map_executable(
        &mut self,
        va: u64,
        len: usize,
        pages: &[Arc<ExecutablePage>],
    ) -> Result<(), Error> {
        if pages.len().checked_mul(PAGE) != Some(len) {
            return Err(Error::InvalidRange);
        }
        self.map_pages(va, len, Protection::ReadExecute, false, |i| {
            Ok(Backing::Executable(pages[i].clone()))
        })
    }

    fn map_pages(
        &mut self,
        va: u64,
        len: usize,
        perm: Protection,
        cow: bool,
        mut acquire: impl FnMut(usize) -> Result<Backing, Error>,
    ) -> Result<(), Error> {
        #[cfg(all(target_os = "none", feature = "diagnostics"))]
        let edits = crate::smp::measure_user_edits().then(crate::smp::user_edits);
        let addresses = pages(va, len)?;
        if self.leaves.range(va..va + len as u64).next().is_some() {
            return Err(Error::Overlap);
        }
        // At most 256 MiB of frames are addressable by this platform. Reject
        // impossible requests before allocating transaction metadata.
        if len > 256 << 20 {
            return Err(Error::Exhausted);
        }
        let mut tables = BTreeMap::new();
        let mut leaves = Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut leaves, len / PAGE)
            .map_err(|_| Error::Exhausted)?;
        for (index, addr) in addresses.enumerate() {
            for level in 1..=3 {
                if index != 0 && prefix(level, addr) == prefix(level, addr - PAGE as u64) {
                    break;
                }
                let key = (level, prefix(level, addr));
                if !self.tables.contains_key(&key) {
                    tables.insert(
                        key,
                        Table {
                            frame: frame()?,
                            children: 0,
                        },
                    );
                }
            }
            leaves.push((addr, acquire(index)?));
        }
        // All fallible frame acquisitions precede publication, parent tables first.
        for ((level, key), node) in tables.into_iter().rev() {
            let addr = key << (12 + 9 * level);
            self.link(level, addr, node.frame.address() as u64 | P | W | U);
            self.tables.insert((level, key), node);
        }
        let flags = P
            | U
            | match perm {
                Protection::Read => NX,
                Protection::ReadWrite if !cow => NX | W,
                Protection::ReadWrite => NX,
                Protection::ReadExecute => 0,
            };
        for (addr, frame) in leaves {
            self.link(0, addr, frame.physical_address() as u64 | flags);
            self.leaves.insert(
                addr,
                Leaf {
                    frame,
                    protection: perm,
                    cow,
                    written: false,
                },
            );
        }
        // No present translation existed. Removals acknowledge stale entries
        // before reuse, and x86 does not cache a walk ending in a missing PTE.
        #[cfg(all(target_os = "none", feature = "diagnostics"))]
        if let Some((old_edits, old_nmis)) = edits {
            let (edits, nmis) = crate::smp::user_edits();
            let invalidations = edits.wrapping_sub(old_edits);
            if super::mapping_stats::active() {
                super::mapping_stats::mapped(
                    len / PAGE,
                    invalidations,
                    nmis.wrapping_sub(old_nmis),
                );
            }
            crate::timing::mark("tlb.map.add", (len / PAGE) as u64, invalidations as u64);
        }
        Ok(())
    }
    pub fn protect(&mut self, va: u64, len: usize, protection: Protection) -> Result<(), Error> {
        let range = pages(va, len)?;
        let mut crossing_wx = false;
        let mut changed = false;
        for addr in range.clone() {
            let leaf = self.leaves.get(&addr).ok_or(Error::Unmapped)?;
            if matches!(
                (&leaf.frame, protection),
                (Backing::Region(_) | Backing::Frozen(_), Protection::ReadExecute)
                    | (Backing::Executable(_), Protection::ReadWrite)
            ) || (matches!(leaf.frame, Backing::Frozen(_)) && protection == Protection::ReadWrite && !leaf.cow) {
                return Err(Error::Permission);
            }
            changed |= leaf.protection != protection;
            crossing_wx |= matches!(
                (leaf.protection, protection),
                (Protection::ReadWrite, Protection::ReadExecute)
                    | (Protection::ReadExecute, Protection::ReadWrite)
            );
        }
        if !changed {
            return Ok(());
        }
        if crossing_wx {
            // Break before make. No new execution or write permission is
            // visible while a stale translation can still confer its opposite.
            for addr in range.clone() {
                entry(&self.tables[&(1, prefix(1, addr))].frame, slot(0, addr), 0);
            }
            self.invalidate(va, len);
        }
        for addr in range {
            let leaf = self.leaves.get_mut(&addr).unwrap();
            leaf.protection = protection;
            let flags = match protection {
                Protection::Read => NX,
                Protection::ReadExecute => 0,
                Protection::ReadWrite if !leaf.cow || leaf.written => NX | W,
                Protection::ReadWrite => NX,
            };
            entry(
                &self.tables[&(1, prefix(1, addr))].frame,
                slot(0, addr),
                leaf.frame.physical_address() as u64 | P | U | flags,
            );
        }
        if !crossing_wx {
            self.invalidate(va, len);
        }
        Ok(())
    }
    fn replace_region_pte(&self, address: u64, writable: bool) {
        let entry_bits = self.leaves[&address].frame.physical_address() as u64 | P | U | NX;
        entry(
            &self.tables[&(1, prefix(1, address))].frame,
            slot(0, address),
            entry_bits | if writable { W } else { 0 },
        );
    }

    /// A stale read-only TLB entry can fault twice before a remote CPU observes the replacement.
    fn cow_fault(&mut self, address: u64) -> Result<Option<InvalidationCounts>, Error> {
        self.cow_fault_with(address, super::duplicate_page)
    }

    fn cow_fault_with(
        &mut self, address: u64,
        duplicate: impl FnOnce(iface_domain::PageSource<'_>) -> Result<Arc<RegionPage>, Error>,
    ) -> Result<Option<InvalidationCounts>, Error> {
        let address = address & !(PAGE as u64 - 1);
        let Some(leaf) = self.leaves.get_mut(&address) else {
            return Ok(None);
        };
        if !leaf.cow || leaf.protection != Protection::ReadWrite {
            return Ok(None);
        }
        if leaf.written {
            return Ok(Some(InvalidationCounts::default()));
        }

        // In-place promotion is valid only for unique mutable working pages.
        // A sealed page remains immutable even when this is its last mapping.
        let source = match &mut leaf.frame {
            Backing::Region(old) => {
                if Arc::get_mut(old).is_some() {
                    None
                } else {
                    Some(iface_domain::PageSource::Working(old))
                }
            }
            Backing::Frozen(old) => Some(iface_domain::PageSource::Frozen(old)),
            _ => unreachable!(),
        };
        let private = source.map(duplicate).transpose()?;
        let retired = private.map(|p| core::mem::replace(&mut leaf.frame, Backing::Region(p)));
        leaf.written = true;
        self.replace_region_pte(address, true);
        let counts = self.invalidate(address, PAGE);
        #[cfg(target_os = "none")]
        super::service::record_cow(retired.is_some(), counts.remote_ipis);
        drop(retired);
        Ok(Some(counts))
    }

    pub fn take_written(&mut self, va: u64, len: usize) -> Result<Vec<WrittenPage>, Error> {
        if self.runners.load(Ordering::Acquire) != 0 {
            return Err(Error::Busy);
        }
        let range = pages(va, len)?;
        let mut result = Vec::new();
        for addr in range {
            let leaf = self.leaves.get(&addr).ok_or(Error::Unmapped)?;
            if !leaf.cow {
                return Err(Error::Permission);
            }
            if leaf.written {
                let Backing::Region(page) = &leaf.frame else {
                    unreachable!()
                };
                result.try_reserve(1).map_err(|_| Error::Exhausted)?;
                result.push(WrittenPage {
                    address: addr,
                    page: page.clone(),
                });
            }
        }
        for p in &result {
            self.leaves.get_mut(&p.address).unwrap().written = false;
            self.replace_region_pte(p.address, false);
        }
        if !result.is_empty() {
            self.invalidate(va, len);
        }
        Ok(result)
    }

    pub fn unmap(&mut self, va: u64, len: usize) -> Result<(), Error> {
        self.unmap_after(va, len, || {})
    }

    fn unmap_after(
        &mut self,
        va: u64,
        len: usize,
        synchronize: impl FnOnce(),
    ) -> Result<(), Error> {
        let addresses = pages(va, len)?;
        if len / PAGE > self.leaves.len()
            || addresses.clone().any(|a| !self.leaves.contains_key(&a))
        {
            return Err(Error::Unmapped);
        }
        // Keep ownership in the existing maps until all CPUs have acknowledged
        // the unlink. This needs one shootdown and no retirement allocation,
        // even for a range crossing many leaf tables.
        for addr in addresses.clone() {
            self.link(0, addr, 0);
            for level in 1..=3 {
                if self.tables[&(level, prefix(level, addr))].children != 0 {
                    break;
                }
                self.link(level, addr, 0);
            }
        }
        self.invalidate(va, len);
        synchronize();
        for addr in addresses {
            self.leaves.remove(&addr);
        }
        let last = va + len as u64 - 1;
        for level in 1..=3 {
            for index in prefix(level, va)..=prefix(level, last) {
                let key = (level, index);
                if self.tables[&key].children == 0 {
                    self.tables.remove(&key).unwrap().frame.recycle_table();
                }
            }
        }
        Ok(())
    }
    fn check_copy(&self, va: u64, n: usize, write: bool) -> Result<(), Error> {
        if n == 0 {
            return Ok(());
        }
        let bytes = range(va, n)?;
        for addr in ((bytes.start & !4095)..bytes.end).step_by(PAGE) {
            let page = self.leaves.get(&addr).ok_or(Error::Unmapped)?;
            if write && page.protection != Protection::ReadWrite {
                return Err(Error::Permission);
            }
        }
        Ok(())
    }
    pub fn read(&self, va: u64, dst: &mut [u8]) -> Result<(), Error> {
        if self.runners.load(Ordering::Acquire) != 0 {
            return Err(Error::Busy);
        }
        self.copy_out(va, dst, false)
    }
    pub fn read_user(&self, va: u64, dst: &mut [u8]) -> Result<(), Error> {
        self.copy_out(va, dst, true)
    }
    fn copy_out(&self, mut va: u64, mut dst: &mut [u8], concurrent: bool) -> Result<(), Error> {
        self.check_copy(va, dst.len(), false)?;
        while !dst.is_empty() {
            let at = va as usize % PAGE;
            let n = dst.len().min(PAGE - at);
            let frame = &self.leaves[&(va & !4095)].frame;
            if concurrent && let Backing::Private(frame) = frame {
                unsafe {
                    super::copy_bytes((frame.address() + at) as *const u8, dst.as_mut_ptr(), n);
                }
            } else {
                frame.read(at, &mut dst[..n]);
            }
            dst = &mut dst[n..];
            va += n as u64;
        }
        Ok(())
    }
    pub fn write(&mut self, va: u64, src: &[u8]) -> Result<(), Error> {
        if self.runners.load(Ordering::Acquire) != 0 {
            return Err(Error::Busy);
        }
        self.copy_in(va, src, false)
    }
    pub fn write_user(&mut self, va: u64, src: &[u8]) -> Result<(), Error> {
        self.copy_in(va, src, true)
    }
    fn copy_in(&mut self, mut va: u64, mut src: &[u8], concurrent: bool) -> Result<(), Error> {
        self.check_copy(va, src.len(), true)?;
        // Acquire private pages before changing any user bytes. A later
        // allocation failure must leave the entire input range readable as before.
        if !src.is_empty() {
            let first = va & !(PAGE as u64 - 1);
            let last = (va + (src.len() - 1) as u64) & !(PAGE as u64 - 1);
            for address in (first..=last).step_by(PAGE) {
                self.cow_fault(address)?;
            }
        }
        while !src.is_empty() {
            let at = va as usize % PAGE;
            let n = src.len().min(PAGE - at);
            let frame = &mut self.leaves.get_mut(&(va & !4095)).unwrap().frame;
            if concurrent && let Backing::Private(frame) = frame {
                unsafe {
                    super::copy_bytes(src.as_ptr(), (frame.address() + at) as *mut u8, n);
                }
            } else {
                frame.write(at, &src[..n]);
            }
            src = &src[n..];
            va += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod region_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_pages_have_identical_rx_ptes_and_survive_until_the_final_ack() {
        let va = 0x600000;
        let page = crate::domain::zeroed_page();
        page.0[0].store(73, Ordering::Relaxed);
        let physical = page.as_ptr().addr();
        assert!(ExecutablePage::seal(page.clone()).is_err());
        let weak = Arc::downgrade(&page);
        let page = ExecutablePage::seal(page).err().unwrap();
        drop(weak);
        let page = ExecutablePage::seal(page).ok().unwrap();
        assert_eq!(page.as_ptr().addr(), physical);
        let pin = Arc::downgrade(&page);
        let mut a = Map::new().unwrap();
        let mut b = Map::new().unwrap();
        for map in [&mut a, &mut b] {
            map.map_executable(va, PAGE, core::slice::from_ref(&page))
                .unwrap();
            let table = &map.tables[&(1, prefix(1, va))].frame;
            let offset = slot(0, va) * 8;
            let bits = u64::from_ne_bytes(table.as_slice()[offset..offset + 8].try_into().unwrap());
            assert_eq!(bits, physical as u64 | P | U);
            assert_eq!(
                map.protect(va, PAGE, Protection::ReadWrite),
                Err(Error::Permission)
            );
            assert_eq!(map.write(va, &[1]), Err(Error::Permission));
        }
        drop(page);
        a.unmap(va, PAGE).unwrap();
        let mut byte = [0];
        b.read(va, &mut byte).unwrap();
        assert_eq!(byte, [73]);
        b.unmap_after(va, PAGE, || assert!(pin.upgrade().is_some()))
            .unwrap();
        assert!(pin.upgrade().is_none());
    }

    #[test]
    fn user_buffer_copy_with_sibling_runner_validates_before_cross_page_write() {
        let mut map = Map::new().unwrap();
        let va = 0x600000;
        let shared = crate::domain::zeroed_page();
        map.map(va, PAGE, Protection::ReadWrite, &[]).unwrap();
        map.map_region(
            va + PAGE as u64,
            PAGE,
            Protection::ReadWrite,
            RegionMode::Shared,
            core::slice::from_ref(&shared),
        )
        .unwrap();
        map.runners.store(1, Ordering::Release);
        let edge = va + PAGE as u64 - 1;
        assert_eq!(map.write(edge, &[1, 2]), Err(Error::Busy));
        assert_eq!(map.read(edge, &mut [0; 2]), Err(Error::Busy));
        extern crate std;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..200 {
                    shared.0[1].store(n, Ordering::Relaxed);
                }
            });
            map.write_user(edge, &[17, 23]).unwrap();
            let mut out = [0; 2];
            map.read_user(edge, &mut out).unwrap();
            assert_eq!(out, [17, 23]);
        });
        map.protect(va + PAGE as u64, PAGE, Protection::Read)
            .unwrap();
        assert_eq!(map.write_user(edge, &[99, 1]), Err(Error::Permission));
        let mut out = [0; 2];
        map.read_user(edge, &mut out).unwrap();
        assert_eq!(out, [17, 23]);
    }

    #[test]
    fn permission_changes_validate_the_full_range_and_preserve_private_data() {
        let mut m = Map::new().unwrap();
        let va = 0x600000;
        m.map(va, PAGE, Protection::ReadWrite, &[37]).unwrap();
        m.map_region(
            va + PAGE as u64,
            PAGE,
            Protection::ReadWrite,
            RegionMode::Shared,
            &[Arc::default()],
        )
        .unwrap();
        assert_eq!(
            m.protect(va, 2 * PAGE, Protection::ReadExecute),
            Err(Error::Permission)
        );
        m.write(va, &[63]).unwrap();
        m.protect(va, PAGE, Protection::ReadExecute).unwrap();
        assert_eq!(m.write(va, &[0]), Err(Error::Permission));
        let mut byte = [0];
        m.read(va, &mut byte).unwrap();
        assert_eq!(byte, [63]);
        m.protect(va, PAGE, Protection::ReadWrite).unwrap();
        m.write(va, &[17]).unwrap();
        assert_eq!(
            m.protect(va, 3 * PAGE, Protection::Read),
            Err(Error::Unmapped)
        );
        m.write(va, &[1]).unwrap();
    }

    #[test]
    fn unmap_pins_the_last_backing_until_the_final_ack() {
        extern crate std;
        use std::sync::mpsc::sync_channel;

        let va = 0x600000;
        let mut map = Map::new().unwrap();
        let page = crate::domain::zeroed_page();
        let retired = Arc::downgrade(&page);
        map.map_region(va, PAGE, Protection::ReadWrite, RegionMode::Shared, &[page])
            .unwrap();
        map.runners.store(4, Ordering::Relaxed);

        // The remote CPU can still have a cached translation until it acknowledges.
        let (request, pending) = sync_channel(0);
        let (ack, acknowledged) = sync_channel(0);
        std::thread::scope(|scope| {
            let cached = retired.clone();
            scope.spawn(move || {
                pending.recv().unwrap();
                assert!(cached.upgrade().is_some());
                ack.send(()).unwrap();
            });
            map.unmap_after(va, PAGE, move || {
                request.send(()).unwrap();
                acknowledged.recv().unwrap();
            })
            .unwrap();
        });
        assert!(retired.upgrade().is_none());
    }

    #[test]
    fn private_pages_transactional_ranges_and_pruned_tables() {
        let mut a = Map::new().unwrap();
        let mut b = Map::new().unwrap();
        assert_ne!(a.root(), b.root());
        let original = a.translation();
        assert_ne!(original.1, b.translation().1);
        let va = 0x1ff000;
        a.map(va, 2 * PAGE, Protection::ReadWrite, b"abc").unwrap();
        assert_eq!(original, a.translation());
        let faults = iface_domain::ExecutionFaultCounters::default();
        assert!(a.retry_fault(va, Access::Write, false, &faults).unwrap());
        assert!(!a.retry_fault(va, Access::Execute, false, &faults).unwrap());
        assert!(!a.retry_fault(va, Access::Write, true, &faults).unwrap());
        assert_eq!(faults.repaired_user_faults(), 1);
        assert_eq!(faults.cow_local_pcid_flushes(), 0);
        b.map(va, PAGE, Protection::Read, b"own").unwrap();
        a.write(va + 4095, b"cross").unwrap();
        let mut data = [0; 5];
        a.read(va + 4095, &mut data).unwrap();
        assert_eq!(&data, b"cross");
        b.read(va, &mut data).unwrap();
        assert_eq!(&data, b"own\0\0");
        assert_eq!(
            a.map(va - 4096, 2 * PAGE, Protection::Read, &[]),
            Err(Error::Overlap)
        );
        assert_eq!(a.unmap(va - 4096, 2 * PAGE), Err(Error::Unmapped));
        assert_eq!(b.write(va, b"x"), Err(Error::Permission));
        a.unmap(va + 4096, PAGE).unwrap();
        assert_eq!(a.write(va + 4095, b"xx"), Err(Error::Unmapped));
        a.read(va + 4095, &mut data[..1]).unwrap();
        assert_eq!(data[0], b'c');
        a.runners.store(1, Ordering::Relaxed);
        assert_eq!(a.read(va, &mut data), Err(Error::Busy));
        a.runners.store(0, Ordering::Relaxed);
        a.unmap(va, PAGE).unwrap();
        assert!(a.tables.is_empty());
        for (bad, n) in [
            (0, PAGE),
            (12345, PAGE),
            (USER_TOP - PAGE as u64, PAGE * 2),
            (u64::MAX, PAGE),
            (va, 0),
            (va, 1),
        ] {
            assert_eq!(
                a.map(bad, n, Protection::ReadExecute, &[]),
                Err(Error::InvalidRange)
            );
        }
    }
}
