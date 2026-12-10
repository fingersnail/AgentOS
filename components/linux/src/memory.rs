//! ELF and anonymous VMAs. Reserving an extent consumes one interval, and only
//! resident pages have a domain PTE. An ordinary fork freezes private domain COW
//! leaves, while anonymous MAP_SHARED mappings inherit the same sparse page set.
mod private;
use self::private::PrivateRange;
use super::mapping::unmap_pages;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
#[cfg(test)]
use alloc::boxed::Box;
use core::ops::Range;
use iface_domain::{
    Access, AddressSpace, Error, ExecutablePage, PAGE_SIZE, Protection, RegionMode, RegionPage,
    RegionPageAllocator,
};
use iface_platform::Locked;

const PAGE: u64 = PAGE_SIZE as u64;
struct Shared {
    pages: ThreadLock<BTreeMap<u64, Arc<RegionPage>>>,
    futexes: Arc<super::threads::Futexes>,
}

// Every exec of the same prepared segment uses the same indexed source pages.
pub(super) enum ImagePages {
    Data(Vec<Arc<RegionPage>>),
    Execute(Vec<Arc<ExecutablePage>>),
}

impl ImagePages {
    fn len(&self) -> usize {
        match self {
            Self::Data(pages) => pages.len(),
            Self::Execute(pages) => pages.len(),
        }
    }

    fn frame(&self, index: usize) -> Option<Frame> {
        match self {
            Self::Data(pages) => pages.get(index).cloned().map(Frame::Data),
            Self::Execute(pages) => pages.get(index).cloned().map(Frame::Text),
        }
    }
}

#[derive(Clone)]
struct ImageBacking {
    start: u64,
    pages: Arc<ImagePages>,
}

impl ImageBacking {
    fn frame(&self, va: u64) -> Option<Frame> {
        let index = va.checked_sub(self.start)? / PAGE;
        self.pages.frame(index as usize)
    }

    fn intersects(&self, range: &Range<u64>) -> bool {
        let end = self.start + self.pages.len() as u64 * PAGE;
        range.start.max(self.start) < range.end.min(end)
    }
}

#[derive(Clone)]
struct Area {
    end: u64,
    protection: Option<Protection>,
    shared: Option<Arc<Shared>>,
    image: Option<ImageBacking>,
}

#[derive(Clone)]
pub(super) enum Frame {
    Data(Arc<RegionPage>),
    // Only this mm maps the fresh page. Fork converts it to a resident COW leaf.
    Exclusive(Arc<RegionPage>),
    Text(Arc<ExecutablePage>),
}

impl Frame {
    fn map(
        &self,
        space: &dyn AddressSpace,
        va: u64,
        prot: Protection,
        shared: bool,
    ) -> Result<(), Error> {
        match self {
            Frame::Data(page) | Frame::Exclusive(page) => {
                let mode = if shared || matches!(self, Frame::Exclusive(_)) {
                    RegionMode::Shared
                } else {
                    RegionMode::CopyOnWrite
                };
                space.map_region(va, PAGE_SIZE, prot, mode, core::slice::from_ref(page))?
            }
            Frame::Text(page) => {
                space.map_executable(va, PAGE_SIZE, core::slice::from_ref(page))?;
                if prot == Protection::Read
                    && let Err(err) = space.protect(va, PAGE_SIZE, prot)
                {
                    space.unmap(va, PAGE_SIZE)?;
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn suitable(&self, protection: Protection) -> bool {
        !matches!(
            (self, protection),
            (Self::Text(_), Protection::ReadWrite)
                | (Self::Data(_) | Self::Exclusive(_), Protection::ReadExecute)
        )
    }

    fn convert(&self, pages: &dyn RegionPageAllocator, protection: Protection) -> Result<Self, Error> {
        if self.suitable(protection) {
            return Ok(self.clone());
        }
        // A mutable alias may never point at sealed code. This path is used
        // only for a real change between executable and writable storage.
        let page = match self {
            Self::Data(source) | Self::Exclusive(source) => {
                pages.try_duplicate(iface_domain::PageSource::Working(source))?
            }
            Self::Text(source) => pages.try_duplicate(iface_domain::PageSource::Frozen(source))?,
        };
        Ok(if protection == Protection::ReadExecute {
            Self::Text(ExecutablePage::try_seal(page)?)
        } else {
            Self::Data(page)
        })
    }
}

#[derive(Default)]
pub(super) struct FaultPages {
    owner: Weak<ThreadLock<Memory>>,
    extent: Range<u64>,
    private: Option<Arc<PrivateRange>>,
    spare: Option<Arc<RegionPage>>,
}

impl FaultPages {
    pub fn handle(
        &mut self,
        memory: &Arc<ThreadLock<Memory>>,
        space: &dyn AddressSpace,
        address: u64,
        access: Access,
        allocator: &dyn RegionPageAllocator,
    ) -> Result<Resolution, Error> {
        // execve may replace the image while the same carrier is running.
        if self.owner.as_ptr() != Arc::as_ptr(memory) {
            self.private = None;
            self.extent = 0..0;
            self.owner = Arc::downgrade(memory);
        }
        self.prepare(address, access, allocator);
        if let Some(range) = &self.private
            && range.bounds.contains(&address)
            && let Some(result) = range.fault(space, address, access, &mut self.spare, allocator)
        {
            return result;
        }
        memory.with(|m| m.fault(space, address, access, self))
    }

    /// Clear the next demanded page on the faulting CPU. The hint only controls
    /// allocation; fault() still validates the current VMA and installed page.
    pub fn prepare(&mut self, address: u64, access: Access, allocator: &dyn RegionPageAllocator) {
        if access == Access::Write && self.spare.is_none() && self.extent.contains(&address) {
            self.spare = allocator.page_with_prefix(&[]).ok();
        }
    }

    fn take(
        &mut self,
        start: u64,
        end: u64,
        allocator: &dyn RegionPageAllocator,
    ) -> Result<Arc<RegionPage>, Error> {
        self.extent = start..end;
        Self::take_spare(&mut self.spare, allocator)
    }
    fn take_spare(spare: &mut Option<Arc<RegionPage>>, allocator: &dyn RegionPageAllocator) -> Result<Arc<RegionPage>, Error> {
        match spare.take() {
            Some(page) => Ok(page),
            None => allocator.page_with_prefix(&[]),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Resolution {
    Outside,
    Mapped,
    FirstWrite,
}

pub(super) struct Memory {
    pages: Arc<dyn RegionPageAllocator>,
    zero: Arc<RegionPage>,
    areas: BTreeMap<u64, Area>,
    private: BTreeMap<u64, Arc<PrivateRange>>,
    installed: BTreeMap<u64, Frame>,
    // Individually installed startup pages (vDSO and out-of-line ELF headers).
    initial: Arc<BTreeMap<u64, Frame>>,
    // PROT_NONE and changes of backing type preserve the last private contents.
    saved: BTreeMap<u64, Frame>,
}

impl Memory {
    pub fn new(zero: Arc<RegionPage>, pages: Arc<dyn RegionPageAllocator>) -> Self {
        Self {
            pages,
            zero,
            areas: BTreeMap::new(),
            private: BTreeMap::new(),
            installed: BTreeMap::new(),
            initial: Arc::default(),
            saved: BTreeMap::new(),
        }
    }

    fn area(&self, va: u64) -> Option<&Area> {
        self.areas
            .range(..=va)
            .next_back()
            .map(|(_, a)| a)
            .filter(|a| va < a.end)
    }

    pub fn end_at(&self, va: u64) -> Option<u64> {
        self.area(va).map(|a| a.end)
    }

    pub fn next_start(&self, from: u64) -> Option<u64> {
        self.areas.range(from..).next().map(|(&start, _)| start)
    }

    pub fn overlap_end(&self, range: Range<u64>) -> Option<u64> {
        self.areas
            .range(..range.end)
            .next_back()
            .filter(|(_, a)| a.end > range.start)
            .map(|(_, a)| a.end)
    }

    pub fn reserve(
        &mut self,
        range: Range<u64>,
        prot: Option<Protection>,
        shared: bool,
    ) -> Result<(), Error> {
        self.reserve_area(range, prot, shared, None)
    }

    pub fn reserve_image(
        &mut self,
        range: Range<u64>,
        protection: Protection,
        pages: Arc<ImagePages>,
    ) -> Result<(), Error> {
        let extent = range.end.checked_sub(range.start).ok_or(Error::InvalidRange)?;
        if pages.len() as u64 > extent / PAGE {
            return Err(Error::InvalidRange);
        }
        let image = ImageBacking { start: range.start, pages };
        self.reserve_area(range, Some(protection), false, Some(image))
    }

    fn reserve_area(
        &mut self,
        range: Range<u64>,
        prot: Option<Protection>,
        shared: bool,
        image: Option<ImageBacking>,
    ) -> Result<(), Error> {
        if self.overlap_end(range.clone()).is_some() {
            return Err(Error::Overlap);
        }
        if shared && prot == Some(Protection::ReadExecute) {
            return Err(Error::Permission);
        }
        self.areas.insert(
            range.start,
            Area {
                end: range.end,
                protection: prot,
                image,
                shared: shared.then(|| {
                    Arc::new(Shared {
                        pages: ThreadLock::new(BTreeMap::new()),
                        futexes: super::threads::Futexes::new(),
                    })
                }),
            },
        );
        Ok(())
    }

    fn split(&mut self, va: u64) {
        let Some((&start, area)) = self.areas.range_mut(..=va).next_back() else {
            return;
        };
        if start < va && va < area.end {
            let right = area.clone();
            area.end = va;
            self.areas.insert(va, right);
        }
    }

    // These pages have already been mapped into the new domain.
    pub fn initial(&mut self, va: u64, frame: Frame) {
        Arc::make_mut(&mut self.initial).insert(va, frame.clone());
        self.installed.insert(va, frame);
    }

    #[cfg(test)]
    pub fn launch_text(&self, mut visit: impl FnMut(usize)) {
        for frame in self.installed.values() {
            if let Frame::Text(page) = frame {
                visit(page.as_ptr().addr());
            }
        }
    }

    #[cfg(test)]
    pub fn resident_count(&self) -> usize {
        self.installed.len()
            + self.saved.len()
            + self.private.values().map(|r| r.len()).sum::<usize>()
    }

    pub fn shared_futexes(&self, address: u64) -> Option<Arc<super::threads::Futexes>> {
        self.area(address)?
            .shared
            .as_ref()
            .map(|s| s.futexes.clone())
    }

    pub fn resident(&self, va: u64) -> Option<bool> {
        let area = self.area(va)?;
        Some(
            self.installed.contains_key(&va)
                || self
                    .private
                    .range(..=va)
                    .next_back()
                    .is_some_and(|(_, r)| r.bounds.contains(&va) && r.resident(va))
                || self.saved.contains_key(&va)
                || area
                    .shared
                    .as_ref()
                    .is_some_and(|shared| shared.pages.with(|p| p.contains_key(&va))),
        )
    }

    /// A sibling can resolve a missing page before this fault reaches the map.
    pub fn fault(
        &mut self,
        space: &dyn AddressSpace,
        address: u64,
        access: Access,
        pages: &mut FaultPages,
    ) -> Result<Resolution, Error> {
        let va = address & !(PAGE - 1);
        let Some((&area_start, area)) = self
            .areas
            .range(..=va)
            .next_back()
            .filter(|(_, a)| va < a.end)
        else {
            return Ok(Resolution::Outside);
        };
        let prot = area.protection.ok_or(Error::Permission)?;
        if access == Access::Execute && prot != Protection::ReadExecute
            || access == Access::Write && prot != Protection::ReadWrite
        {
            return Err(Error::Permission);
        }
        if prot == Protection::ReadWrite && area.shared.is_none() {
            let bounds = PrivateRange::bounds(area_start..area.end, va);
            let range = match self.private.entry(bounds.start) {
                alloc::collections::btree_map::Entry::Occupied(entry) => Some(entry.into_mut()),
                alloc::collections::btree_map::Entry::Vacant(entry)
                    if self.installed.range(bounds.clone()).next().is_none()
                        && self.saved.range(bounds.clone()).next().is_none()
                        && self.initial.range(bounds.clone()).next().is_none()
                        && area.image.as_ref().is_none_or(|image| !image.intersects(&bounds)) =>
                {
                    Some(entry.insert(Arc::new(PrivateRange::new(bounds, self.zero.clone()))))
                }
                _ => None,
            };
            if let Some(range) = range {
                pages.extent = range.bounds.clone();
                pages.private = Some(range.clone());
                return range
                    .fault(space, va, access, &mut pages.spare, &*self.pages)
                    .expect("VMA lock holds range active");
            }
        }
        if self.installed.contains_key(&va) {
            return Ok(Resolution::Mapped);
        }
        let area_end = area.end;
        let initial = |address| {
            self.initial.get(&address).cloned().or_else(|| {
                area.image.as_ref().and_then(|image| image.frame(address))
            })
        };
        let original = initial(va);
        let prefetch = area.shared.is_none() && !self.saved.contains_key(&va) && original.is_some();
        let saved = self.saved.get(&va).or(original.as_ref());
        let mut first_write = false;
        let frame = if let Some(shared) = &area.shared {
            Frame::Data(shared.pages.with(|shared_pages| {
                use alloc::collections::btree_map::Entry;
                match shared_pages.entry(va) {
                    Entry::Occupied(entry) => Ok(entry.get().clone()),
                    Entry::Vacant(entry) => {
                        first_write = access == Access::Write;
                        Ok::<_, Error>(entry.insert(pages.take(va, area.end, &*self.pages)?).clone())
                    }
                }
            })?)
        } else if access == Access::Write
            && saved
                .is_none_or(|frame| matches!(frame, Frame::Data(p) if Arc::ptr_eq(p, &self.zero)))
        {
            // A store to untouched private memory already needs exclusive
            // storage. Install the cleared page directly on this first fault.
            first_write = saved.is_none();
            Frame::Exclusive(pages.take(va, area.end, &*self.pages)?)
        } else {
            saved
                .cloned()
                .unwrap_or_else(|| Frame::Data(self.zero.clone()))
                .convert(&*self.pages, prot)?
        };
        frame.map(space, va, prot, area.shared.is_some())?;
        self.saved.remove(&va);
        self.installed.insert(va, frame);
        if prefetch {
            // Bound speculative work to the next three consecutive pages of
            // the same ELF VMA. Saved private contents always take precedence.
            let end = (va + 4 * PAGE).min(area_end);
            for next in (va + PAGE..end).step_by(PAGE_SIZE) {
                if self.saved.contains_key(&next) || self.installed.contains_key(&next) {
                    break;
                }
                let Some(frame) = initial(next) else {
                    break;
                };
                if !frame.suitable(prot) || frame.map(space, next, prot, false).is_err() {
                    break;
                }
                self.installed.insert(next, frame);
            }
        }
        Ok(if first_write {
            Resolution::FirstWrite
        } else {
            Resolution::Mapped
        })
    }

    pub fn prepare(
        &mut self,
        space: &dyn AddressSpace,
        start: u64,
        len: usize,
        access: Access,
    ) -> Result<(), Error> {
        let end = start
            .checked_add(len as u64)
            .filter(|&end| end <= iface_domain::USER_TOP)
            .ok_or(Error::InvalidRange)?;
        if len != 0 {
            let mut pages = FaultPages::default();
            for page in ((start & !(PAGE - 1))..end).step_by(PAGE_SIZE) {
                self.fault(space, page, access, &mut pages)?;
            }
        }
        Ok(())
    }

    // Group sparse installed pages by adjacency and backing. Domain range
    // calls require every PTE to exist and take_written accepts only COW PTEs.
    fn runs<K: Eq>(
        &self,
        range: Range<u64>,
        classify: impl Fn(&Frame) -> K,
    ) -> Vec<(Range<u64>, K)> {
        let mut runs: Vec<(Range<u64>, K)> = Vec::new();
        for (&va, frame) in self.installed.range(range) {
            let backing = classify(frame);
            if let Some((run, kind)) = runs.last_mut()
                && run.end == va
                && *kind == backing
            {
                run.end += PAGE;
            } else {
                runs.push((va..va + PAGE, backing));
            }
        }
        runs
    }

    fn freeze(&mut self, space: &dyn AddressSpace, run: &Range<u64>) -> Result<(), Error> {
        for page in space.take_written(run.start, (run.end - run.start) as usize)? {
            self.installed.insert(page.address, Frame::Data(page.page));
        }
        Ok(())
    }

    fn save_run(&mut self, space: &dyn AddressSpace, run: &Range<u64>) -> Result<(), Error> {
        space.unmap(run.start, (run.end - run.start) as usize)?;
        for va in run.clone().step_by(PAGE_SIZE) {
            let pin = match self.installed.remove(&va).unwrap() {
                Frame::Exclusive(page) => Frame::Data(page),
                other => other,
            };
            self.saved.insert(va, pin);
        }
        Ok(())
    }

    fn retire_private(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let start = self
            .private
            .range(..range.start)
            .next_back()
            .filter(|(_, r)| r.bounds.end > range.start)
            .map_or(range.start, |(&start, _)| start);
        while let Some((&key, _)) = self.private.range(start..range.end).next() {
            let segment = self.private.remove(&key).expect("range in index");
            self.installed.extend(segment.retire());
        }
    }

    pub fn fork(&mut self, parent: &dyn AddressSpace) -> Result<Self, Error> {
        self.retire_private(0..iface_domain::USER_TOP);
        for (range, area) in self
            .areas
            .iter()
            .map(|(&s, a)| (s..a.end, a.clone()))
            .collect::<Vec<_>>()
        {
            if area.shared.is_none() {
                for (run, _) in self.runs(range, core::mem::discriminant) {
                    match &self.installed[&run.start] {
                        Frame::Data(_) => self.freeze(parent, &run)?,
                        Frame::Exclusive(_) => {
                            // Keep the parent mapping resident. Both address spaces
                            // now reference the same data until their first write.
                            self.save_run(parent, &run)?;
                            let pins: Vec<_> = self
                                .saved
                                .range(run.clone())
                                .map(|(_, frame)| {
                                    let Frame::Data(page) = frame else {
                                        unreachable!()
                                    };
                                    page.clone()
                                })
                                .collect();
                            parent.map_region(
                                run.start,
                                (run.end - run.start) as usize,
                                area.protection.ok_or(Error::Permission)?,
                                RegionMode::CopyOnWrite,
                                &pins,
                            )?;
                            for va in run.step_by(PAGE_SIZE) {
                                self.installed.insert(va, self.saved.remove(&va).unwrap());
                            }
                        }
                        Frame::Text(_) => {}
                    }
                }
            }
        }
        // The child faults its inherited pins into a fresh page table. Its
        // first write goes through domain COW even if the parent writes first.
        let mut saved = self.saved.clone();
        saved.extend(
            self.installed
                .iter()
                .map(|(&va, frame)| (va, frame.clone())),
        );
        Ok(Self {
            zero: self.zero.clone(),
            pages: self.pages.clone(),
            areas: self.areas.clone(),
            private: BTreeMap::new(),
            initial: self.initial.clone(),
            installed: BTreeMap::new(),
            saved,
        })
    }

    pub fn discard(&mut self, space: &dyn AddressSpace, range: Range<u64>) -> Result<(), i32> {
        self.retire_private(range.clone());
        unmap_pages(&mut self.installed, range.clone(), |va, len| {
            space.unmap(va, len)
        })?;
        remove_range(&mut self.saved, range);
        Ok(())
    }

    pub fn unmap(&mut self, space: &dyn AddressSpace, range: Range<u64>) -> Result<(), i32> {
        self.retire_private(range.clone());
        let mut end = range.end;
        let result = unmap_pages(&mut self.installed, range.clone(), |va, len| {
            space.unmap(va, len).inspect_err(|_| end = va)
        });
        // A later sparse run can fail after the domain has retired the prefix.
        // Remove that prefix from the VMA too, so it cannot refault as zero.
        self.split(range.start);
        self.split(end);
        remove_range(&mut self.areas, range.start..end);
        // Removing a VMA drops its image slice. The vDSO and detached header
        // pages also have individual pins, shared across forks until removed.
        if self.initial.range(range.start..end).next().is_some() {
            remove_range(Arc::make_mut(&mut self.initial), range.start..end);
        }
        remove_range(&mut self.saved, range.start..end);
        result
    }

    pub fn protect(
        memory: &ThreadLock<Self>,
        space: &dyn AddressSpace,
        gate: &super::gate::Gate,
        range: Range<u64>,
        prot: Option<Protection>,
    ) -> Result<(), i32> {
        let change = memory.with(|m| {
            m.retire_private(range.clone());
            // A live private COW leaf must be frozen before it is detached.
            // Decide and apply all other permission changes in the same lock
            // so a concurrent fault cannot introduce a leaf between the two.
            let needs_pause = matches!(prot, None | Some(Protection::ReadExecute))
                && m.installed.range(range.clone()).any(|(&va, frame)| {
                    matches!(frame, Frame::Data(_))
                        && m.area(va)
                            .is_some_and(|a| a.shared.is_none() && a.protection != prot)
                });
            if needs_pause {
                None
            } else {
                Some(m.protect_pages(space, range.clone(), prot))
            }
        });
        if let Some(result) = change {
            return result;
        }
        let _paused = gate.pause();
        memory.with(|m| {
            m.retire_private(range.clone());
            m.protect_pages(space, range, prot)
        })
    }

    fn protect_pages(
        &mut self,
        space: &dyn AddressSpace,
        range: Range<u64>,
        prot: Option<Protection>,
    ) -> Result<(), i32> {
        self.split(range.start);
        self.split(range.end);
        let starts: Vec<_> = self.areas.range(range).map(|(&va, _)| va).collect();
        for start in starts {
            let area = self.areas[&start].clone();
            if area.protection == prot {
                continue;
            }
            if area.shared.is_some() && prot == Some(Protection::ReadExecute) {
                return Err(13);
            }
            for (run, text) in self.runs(start..area.end, |f| matches!(f, Frame::Text(_))) {
                let len = (run.end - run.start) as usize;
                let change =
                    if let Some(p) = prot.filter(|&p| self.installed[&run.start].suitable(p)) {
                        space.protect(run.start, len, p)
                    } else {
                        (|| {
                            if !text && area.shared.is_none() {
                                for (part, cow) in
                                    self.runs(run.clone(), |f| matches!(f, Frame::Data(_)))
                                {
                                    if cow {
                                        self.freeze(space, &part)?;
                                    }
                                }
                            }
                            self.save_run(space, &run)
                        })()
                    };
                if change.is_err() {
                    if start < run.start {
                        self.split(run.start);
                        self.areas.get_mut(&start).unwrap().protection = prot;
                    }
                    return Err(12);
                }
            }
            self.areas.get_mut(&start).unwrap().protection = prot;
        }
        Ok(())
    }
}

fn remove_range<T>(map: &mut BTreeMap<u64, T>, range: Range<u64>) {
    while let Some((&key, _)) = map.range(range.clone()).next() {
        map.remove(&key);
    }
}

#[cfg(test)]
mod tests;
