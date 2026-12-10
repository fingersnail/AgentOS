mod local_files;
mod image_windows;
use image_windows::{ImageWindows, WindowIndex};
use super::*;
use super::images::ImageError;
use alloc::collections::{BTreeSet, VecDeque};
use core::{ops::Range, sync::atomic::Ordering::Relaxed};
use iface_domain::{
    AddressSpace, ExecutablePage, PAGE_SIZE, Protection, RegionMode, RegionPage,
    RegionPageAllocator, USER_TOP,
};
use iface_environment::{ImageRegionMappings, Region, TOOL_VOLUME_FILE_KIND};
use iface_object::{RegionLease, RegionPages};

const PAGE: u64 = PAGE_SIZE as u64;
const BASE: u64 = 0x4000_0000_0000;
pub(super) const AT_REGIONS: u64 = 0x4153_0001;
pub(super) const AT_REGION_COUNT: u64 = 0x4153_0002;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    SharedWrite,
    Read,
    Private(Protection),
}

#[derive(Clone)]
struct Area {
    end: u64,
    data: u64,
    // Split and fork retain the same immutable binding. The area still owns
    // its protection, touched flag and choice of pinned file revision.
    region: Arc<Region>,
    // The logical offset survives a bounded file's move to a dedicated backing.
    file: Option<(Arc<vfs::RegionFile>, u64)>,
    mode: Mode,
    snapshot: Option<Arc<FileSnapshot>>,
    touched: bool,
    inaccessible: bool,
}

#[derive(Clone)]
pub(super) struct FileSnapshot {
    source: VersionHandle,
    pages: FilePages,
}

impl iface_harness::FileBytes for FileSnapshot {
    fn revision(&self) -> &ObjectVersion {
        self.source.revision()
    }

    fn read(&self, offset: usize, dst: &mut [u8]) -> Result<(), CallError> {
        self.read_bytes(offset, dst).map_err(CallError::from)
    }
}

impl FileSnapshot {
    fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), ImageError> {
        match &self.pages {
            FilePages::Object(view) => view.read_range(offset, dst).map_err(ImageError::from),
            FilePages::Volume(file) => file.read(offset, dst).map_err(ImageError::from),
            FilePages::Boot(pack) => {
                let end = offset
                    .checked_add(dst.len())
                    .ok_or(CallError::InvalidArguments)?;
                let bytes = pack
                    .bytes()
                    .and_then(|b| b.get(offset..end))
                    .ok_or(CallError::InvalidArguments)?;
                dst.copy_from_slice(bytes);
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
enum FilePage {
    Frozen(Arc<iface_domain::ReadOnlyPage>),
    Working(Arc<RegionPage>),
}

impl FilePage {
    fn read(
        &self,
        pages: &dyn RegionPageAllocator,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<(), iface_domain::Error> {
        match self {
            Self::Frozen(page) => page.read_range(offset, dst),
            Self::Working(page) => pages.read_range(page, offset, dst),
        }
    }

    fn duplicate(&self, pages: &dyn RegionPageAllocator) -> Result<Arc<RegionPage>, iface_domain::Error> {
        pages.try_duplicate(match self {
            Self::Frozen(page) => iface_domain::PageSource::Frozen(page),
            Self::Working(page) => iface_domain::PageSource::Working(page),
        })
    }

    fn sealed(&self, mapper: &Mapper) -> Result<Arc<iface_domain::ReadOnlyPage>, iface_domain::Error> {
        match self {
            Self::Frozen(page) => Ok(page.clone()),
            Self::Working(page) => mapper.executable_page(page),
        }
    }

    fn map(
        &self,
        space: &dyn AddressSpace,
        va: u64,
        prot: Protection,
        mode: RegionMode,
    ) -> Result<(), iface_domain::Error> {
        match self {
            Self::Frozen(page) => {
                space.map_frozen_region(va, PAGE_SIZE, prot, mode, core::slice::from_ref(page))
            }
            Self::Working(page) => {
                space.map_region(va, PAGE_SIZE, prot, mode, core::slice::from_ref(page))
            }
        }
    }
}

#[derive(Clone)]
enum FilePages {
    Object(RegionPages),
    Boot(Arc<toolbox::BootPack>),
    Volume(Arc<toolbox::volume::File>),
}

/// Classify the source at the Linux page cache boundary. Loading a new
/// object version or acquiring a new write lease can read backing storage.
#[derive(Clone, Copy)]
pub(super) enum FaultSource {
    Resident,
    Backing,
}

impl FilePages {
    fn len(&self) -> usize {
        match self {
            Self::Object(view) => view.len(),
            Self::Boot(pack) => pack.len,
            Self::Volume(file) => file.len,
        }
    }
    fn page(&self, index: usize) -> Result<FilePage, Fault> {
        match self {
            Self::Object(view) => view.page(index).cloned().map(FilePage::Frozen).ok_or(ObjectError::InvalidData),
            Self::Boot(pack) => pack.page(index).map(FilePage::Frozen),
            Self::Volume(file) => file.page(index).map(FilePage::Frozen),
        }
        .map_err(Fault::from)
    }
}

struct Piece {
    index: usize,
    guest: Range<usize>,
    source: Range<usize>,
}

/// A contiguous file interval exposed within one guest page.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct PageWindow {
    file_offset: u64,
    guest_offset: u16,
    len: u16,
}

impl PageWindow {
    fn full_page(self) -> Option<usize> {
        (usize::from(self.len) == PAGE_SIZE && self.file_offset.is_multiple_of(PAGE))
            .then_some((self.file_offset / PAGE) as usize)
    }

    fn overlaps(self, other: Self) -> bool {
        let start = self.file_offset.max(other.file_offset);
        start - self.file_offset < u64::from(self.len)
            && start - other.file_offset < u64::from(other.len)
    }

    fn pieces(self) -> impl Iterator<Item = Piece> {
        chunks(self.file_offset, usize::from(self.len)).map(move |(index, slice)| {
            let guest = usize::from(self.guest_offset);
            let source = ((self.file_offset + slice.start as u64) % PAGE) as usize;
            Piece {
                index,
                guest: guest + slice.start..guest + slice.end,
                source: source..source + slice.len(),
            }
        })
    }
}

impl Area {
    fn window(&self, page: u64) -> PageWindow {
        let start = self.data.max(page);
        let end = (self.data + self.region.length).min(page + PAGE);
        if start >= end {
            return PageWindow::default();
        }
        PageWindow {
            file_offset: self.region.offset + (start - self.data),
            guest_offset: (start - page) as u16,
            len: (end - start) as u16,
        }
    }
}

pub(super) fn page_from_bytes(bytes: &[u8]) -> Arc<RegionPage> {
    RegionPages::page_from_bytes(bytes).expect("valid file page prefix")
}

fn page_runs(addresses: impl Iterator<Item = u64>) -> Vec<Range<u64>> {
    let mut runs: Vec<Range<u64>> = Vec::new();
    for va in addresses {
        if let Some(run) = runs.last_mut()
            && run.end == va
        {
            run.end += PAGE;
        } else {
            runs.push(va..va + PAGE);
        }
    }
    runs
}

pub(super) fn unmap_pages<T>(
    pages: &mut BTreeMap<u64, T>,
    range: Range<u64>,
    mut unmap: impl FnMut(u64, usize) -> Result<(), iface_domain::Error>,
) -> Sys<()> {
    let mut cursor = range.start;
    while cursor < range.end {
        let mut installed = pages.range(cursor..range.end);
        let Some((&start, _)) = installed.next() else {
            break;
        };
        let mut end = start + PAGE;
        for (&address, _) in installed {
            if address != end {
                break;
            }
            end += PAGE;
        }
        // The domain retires the whole run after one TLB acknowledgement.
        // Keep its bookkeeping intact if that unmap fails.
        unmap(start, (end - start) as usize).map_err(|_| 22)?;
        for address in (start..end).step_by(PAGE_SIZE) {
            pages.remove(&address);
        }
        cursor = end;
    }
    Ok(())
}

fn map_private(
    mapper: &Mapper,
    space: &dyn AddressSpace,
    va: u64,
    prot: Protection,
    page: &FilePage,
) -> Result<(), iface_domain::Error> {
    if prot == Protection::ReadExecute {
        space.map_executable(va, PAGE_SIZE, core::slice::from_ref(&page.sealed(mapper)?))
    } else {
        page.map(space, va, prot, RegionMode::CopyOnWrite)
    }
}

fn build_page<E: From<iface_domain::Error>>(
    pages: &dyn RegionPageAllocator,
    fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
) -> Result<Arc<RegionPage>, E> {
    let mut page = pages.page_with_prefix(&[])?;
    let owned = Arc::get_mut(&mut page).ok_or(iface_domain::Error::Busy)?;
    fill(core::sync::atomic::AtomicU8::get_mut_slice(&mut owned.0))?;
    Ok(page)
}

fn project(
    pages: &dyn RegionPageAllocator,
    window: PageWindow,
    mut get: impl FnMut(usize) -> Result<FilePage, Fault>,
) -> Result<FilePage, Fault> {
    if let Some(index) = window.full_page() {
        return get(index);
    }
    let projected = build_page::<Fault>(pages, |dst| {
        for part in window.pieces() {
            let pin = get(part.index)?;
            pin.read(pages, part.source.start, &mut dst[part.guest])?;
        }
        Ok(())
    })?;
    Ok(FilePage::Frozen(ExecutablePage::try_seal(projected)?))
}

#[derive(Debug)]
pub(super) enum Fault {
    Invalid,
    Exhausted,
    BeyondEof,
    Conflict { object: ObjectId, owner: ObjectId },
    Retry,
}

impl Fault {
    fn access_errno(self) -> i32 {
        match self {
            Self::Conflict { .. } | Self::Retry => 16,
            Self::Exhausted => 12,
            Self::Invalid | Self::BeyondEof => 14,
        }
    }
}

impl From<ObjectError> for Fault {
    fn from(error: ObjectError) -> Self {
        match error {
            ObjectError::OutOfMemory | ObjectError::Exhausted => Self::Exhausted,
            _ => Self::Invalid,
        }
    }
}

impl From<ImageError> for Fault {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Object(error) => error.into(),
            error if error.out_of_memory() => Self::Exhausted,
            _ => Self::Invalid,
        }
    }
}

impl From<iface_environment::EnvironmentError> for Fault {
    fn from(error: iface_environment::EnvironmentError) -> Self {
        ImageError::from(error).into()
    }
}

impl From<Fault> for ObjectError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Exhausted => Self::OutOfMemory,
            Fault::Conflict { .. } | Fault::Retry => Self::Conflict,
            Fault::Invalid | Fault::BeyondEof => Self::InvalidData,
        }
    }
}

fn storage_error(error: iface_domain::Error) -> ObjectError {
    match error {
        iface_domain::Error::Exhausted => ObjectError::OutOfMemory,
        _ => ObjectError::Storage,
    }
}

pub(super) fn read_errno(error: ObjectError) -> i32 {
    ImageError::from(error).errno(5)
}

pub(super) fn capacity_errno(error: ObjectError) -> i32 {
    ImageError::from(error).errno(28)
}

impl From<iface_domain::Error> for Fault {
    fn from(error: iface_domain::Error) -> Self {
        match error {
            iface_domain::Error::Exhausted => Self::Exhausted,
            _ => Self::Invalid,
        }
    }
}

// A mapped executable stays discoverable even after the warm cache rotates.
// Weak entries do not pin the 4 KiB payload after the last mapping is gone.
const WARM_CODE_PAGES: usize = 1024;
#[derive(Default)]
struct ExecutablePages {
    live: BTreeMap<usize, (Weak<RegionPage>, Weak<ExecutablePage>)>,
    warm: VecDeque<Arc<ExecutablePage>>,
    next_sweep: usize,
}

impl ExecutablePages {
    fn get(&self, page: &Arc<RegionPage>) -> Option<Arc<ExecutablePage>> {
        // The weak source in the entry keeps its allocation address unique.
        self.live.get(&Arc::as_ptr(page).addr())?.1.upgrade()
    }

    fn publish(&mut self, page: &Arc<RegionPage>, code: Arc<ExecutablePage>) -> Arc<ExecutablePage> {
        if let Some(existing) = self.get(page) {
            return existing;
        }
        if self.warm.len() == WARM_CODE_PAGES {
            self.warm.pop_front();
        }
        if self.live.len() >= self.next_sweep {
            self.live.retain(|_, (source, code)| source.strong_count() > 0 && code.strong_count() > 0);
            self.next_sweep = WARM_CODE_PAGES.max(self.live.len().saturating_mul(2));
        }
        self.live.insert(Arc::as_ptr(page).addr(), (Arc::downgrade(page), Arc::downgrade(&code)));
        self.warm.push_back(code.clone());
        code
    }
}

pub(super) struct Mapper {
    pub zero: Arc<RegionPage>,
    pub pages: Arc<dyn RegionPageAllocator>,
    pub profile: profile::Handle,
    clock: Arc<dyn iface_platform::Clock>,
    file_time_origin: Option<(u64, u64)>,
    env: Arc<dyn Environments>,
    objects: Arc<dyn Objects>,
    snapshots: super::images::Cache<VersionHandle, RegionPages>,
    readonly_sources: super::images::Cache<ObjectVersion, VersionHandle>,
    toolbox: Arc<toolbox::Toolbox>,
    store: Arc<dyn ObjectStore>,
    executable: ThreadLock<ExecutablePages>,
    registering: ThreadLock<BTreeMap<ObjectId, ObjectId>>,
}
impl Mapper {
    pub fn new(
        env: Arc<dyn Environments>,
        objects: Arc<dyn Objects>,
        store: Arc<dyn ObjectStore>,
        profile: profile::Handle,
        toolbox: Arc<toolbox::Toolbox>,
        pages: Arc<dyn RegionPageAllocator>,
        clock: Arc<dyn iface_platform::Clock>,
    ) -> Self {
        Self {
            file_time_origin: env.file_time_origin(),
            clock,
            zero: pages.zeroed(),
            pages,
            profile,
            env,
            objects,
            snapshots: super::images::Cache::new(),
            readonly_sources: super::images::Cache::new(),
            toolbox,
            store,
            executable: ThreadLock::new(ExecutablePages::default()),
            registering: ThreadLock::new(BTreeMap::new()),
        }
    }
    pub(super) fn discard_file_caches(&self) {
        self.snapshots.discard();
        self.readonly_sources.discard();
        drop(self.executable.with(|cache| core::mem::take(&mut cache.warm)));
        self.executable.with(|cache| {
            cache.live.retain(|_, (source, code)| source.strong_count() > 0 && code.strong_count() > 0);
            cache.next_sweep = WARM_CODE_PAGES.max(cache.live.len().saturating_mul(2));
        });
    }

    fn executable_page(&self, page: &Arc<RegionPage>) -> Result<Arc<ExecutablePage>, iface_domain::Error> {
        // A committed snapshot (including a frozen private COW leaf) keeps its
        // identity until replaced. Only a separate, uniquely owned copy is sealed.
        if let Some(code) = self.executable.with(|cache| cache.get(page)) {
            return Ok(code);
        }
        let _span = self.profile.span("linux.profile.phase.fault.rx_seal");
        let backing = self
            .pages
            .try_duplicate(iface_domain::PageSource::Working(page))?;
        let code = ExecutablePage::try_seal(backing)?;
        Ok(self.executable.with(|cache| cache.publish(page, code)))
    }
    pub(super) fn read_source(&self, object: &ObjectId) -> Result<VersionHandle, ImageError> {
        if object.kind == toolbox::volume::KIND {
            return self
                .toolbox
                .volume
                .as_ref()
                .ok_or(CallError::UnknownInterface)?
                .revision(object)
                .map_err(ImageError::from);
        }
        if object.kind == readonly::KIND {
            // This provider serves immutable files directly from our mounted store.
            let version = self.store.latest_version(object)?;
            let revision = ObjectVersion {
                id: object.clone(),
                version,
            };
            if let Some(pin) = self.readonly_sources.get(&revision) {
                return Ok(pin);
            }
            let pin = self.store.retain_version(&revision)?;
            self.readonly_sources.insert(revision, pin.clone());
            return Ok(pin);
        }
        let source = self.env.mapping_pin(object)?.source;
        self.objects.retain_version(&source).map_err(ImageError::from)
    }

    fn packaged_pages(
        &self,
        source: &ObjectVersion,
    ) -> Result<Option<(FilePages, FaultSource)>, ImageError> {
        if source.id.kind == toolbox::volume::KIND {
            let file = self
                .toolbox
                .volume
                .as_ref()
                .ok_or(CallError::UnknownInterface)?
                .file(&source.id)?;
            return Ok(Some((FilePages::Volume(file), FaultSource::Backing)));
        }
        Ok(self.toolbox.pinned_boot(source).map(|pack| {
            (FilePages::Boot(pack.clone()), FaultSource::Resident)
        }))
    }

    pub(super) fn bound_file_snapshot(&self, object: &ObjectId) -> Result<FileSnapshot, CallError> {
        let source = self.read_source(object)?;
        let pages = if let Some((pages, _)) = self.packaged_pages(source.revision())? {
            pages
        } else {
            let view = match self.objects.region_pages(source.revision()) {
                Ok(view) => view,
                Err(ObjectError::Unsupported | ObjectError::NotFound) => {
                    self.snapshot(&source).map_err(failed)?
                }
                Err(reason) => return Err(failed(reason)),
            };
            FilePages::Object(view)
        };
        Ok(FileSnapshot { source, pages })
    }

    fn file_snapshot(&self, object: &ObjectId) -> Result<(FileSnapshot, FaultSource), Fault> {
        let source = self.read_source(object)?;
        let (pages, residency) = match self.packaged_pages(source.revision())? {
            Some(snapshot) => snapshot,
            None => {
                let (pages, residency) =
                    self.snapshot_source(&source).map_err(Fault::from)?;
                (FilePages::Object(pages), residency)
            }
        };
        Ok((FileSnapshot { source, pages }, residency))
    }
    pub(super) fn snapshot(&self, pin: &VersionHandle) -> Result<RegionPages, ObjectError> {
        self.snapshot_source(pin).map(|(pages, _)| pages)
    }
    fn snapshot_source(
        &self,
        pin: &VersionHandle,
    ) -> Result<(RegionPages, FaultSource), ObjectError> {
        if let Some(view) = self.snapshots.get(pin) {
            return Ok((view, FaultSource::Resident));
        }
        let source = pin.revision();
        let view = self.profile.timed("linux.profile.phase.file.snapshot", || {
            if source.id.kind != super::REGION {
                let pages = if source.id.kind == readonly::KIND {
                    self.store.read_pages(source).map(|r| r.pages)
                } else {
                    self.objects.region_pages(source)
                };
                match pages {
                    Ok(view) => return Ok(view),
                    Err(ObjectError::Unsupported | ObjectError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            // Byte-backed handles can outlive the provider's page index.
            // Construct their pages on the heap on the 64 KiB syscall stack.
            let record = pin.read()?;
            let bytes = &record.data.bytes;
            RegionPages::try_from_bytes(bytes)
        })?;
        self.snapshots.insert(pin.clone(), view.clone());
        Ok((view, FaultSource::Backing))
    }
    pub fn owner(&self, object: &ObjectId) -> Option<ObjectId> {
        self.objects.borrow_holder(object)
    }
    // Include concurrent Linux fault waits between their cycle check and their
    // scheduler registration. No scheduler or mapping lock spans page publication.
    pub fn dependency(
        self: &Arc<Self>,
        activities: &dyn Activities,
        id: &ObjectId,
        owner: &ObjectId,
    ) -> Option<Registration> {
        self.registering.with(|pending| {
            let mut edges = activities.graph().dependencies;
            edges.extend(pending.iter().map(|(a, b)| (a.clone(), b.clone())));
            let mut stack = vec![owner];
            let mut seen = BTreeSet::new();
            while let Some(at) = stack.pop() {
                if at == id {
                    return None;
                }
                if seen.insert(at) {
                    stack.extend(edges.iter().filter(|(a, _)| a == at).map(|(_, b)| b));
                }
            }
            pending.insert(id.clone(), owner.clone());
            Some(Registration {
                mapper: self.clone(),
                id: id.clone(),
            })
        })
    }
    fn claim(self: &Arc<Self>, object: &ObjectId, activity: &ObjectId) -> Result<Held, Fault> {
        let _span = self.profile.span("linux.profile.phase.fault.acquire_lease");
        let pin = self.env.mapping_pin(object)?;
        let lease = self
            .objects
            .clone()
            .borrow_pages_for(&pin, activity)
            .map_err(|e| {
                if e == ObjectError::Conflict {
                    self.owner(object)
                        .map_or(Fault::Retry, |owner| Fault::Conflict {
                            object: object.clone(),
                            owner,
                        })
                } else {
                    Fault::from(e)
                }
            })?;
        Ok(Held {
            lease,
            dirty: BTreeMap::new(),
            lengths: BTreeMap::new(),
            modified: BTreeMap::new(),
        })
    }
}

pub(super) struct Registration {
    mapper: Arc<Mapper>,
    id: ObjectId,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.mapper
            .registering
            .with(|pending| pending.remove(&self.id));
    }
}

struct Held {
    lease: Box<dyn RegionLease>,
    dirty: BTreeMap<usize, Arc<RegionPage>>,
    lengths: BTreeMap<(u64, u64), (Arc<vfs::RegionFile>, u64)>,
    modified: BTreeMap<(u64, u64), iface_environment::FileTime>,
}
impl Held {
    fn frozen_write(&mut self) -> iface_object::LeaseWrite<'_> {
        // A store may leave the visible bytes unchanged. A changed file
        // length is also observable even when its zero-filled tail is equal.
        if self
            .lengths
            .values()
            .all(|(file, len)| file.committed.load(Ordering::Acquire) == *len)
        {
            let view = self.lease.view();
            self.dirty.retain(|&index, page| {
                let Some(old) = view.pages().get(index) else {
                    return true;
                };
                let valid = (view.len() - index * PAGE_SIZE).min(PAGE_SIZE);
                page.0[..valid]
                    .iter()
                    .enumerate()
                    .any(|(i, b)| b.load(Relaxed) != old.byte(i))
            });
        }
        iface_object::LeaseWrite {
            lease: self.lease.as_mut(),
            pages: &self.dirty,
        }
    }

    fn published(&mut self) {
        self.dirty.clear();
        self.modified.clear();
        for (_, (file, len)) in core::mem::take(&mut self.lengths) {
            file.committed.store(len, Ordering::Release);
        }
    }
    fn page(&self, index: usize) -> Result<FilePage, Fault> {
        self.dirty
            .get(&index)
            .cloned()
            .map(FilePage::Working)
            .or_else(|| self.lease.view().page(index).cloned().map(FilePage::Frozen))
            .ok_or(Fault::Invalid)
    }
    fn merge(
        &mut self,
        pages: &dyn RegionPageAllocator,
        part: &Piece,
        written: &Arc<RegionPage>,
    ) -> Result<(), Fault> {
        let page = if part.source.len() == PAGE_SIZE {
            written.clone()
        } else {
            let base = self.page(part.index)?;
            build_page(pages, |dst| {
                let range = part.source.clone();
                base.read(pages, 0, &mut dst[..range.start])?;
                base.read(pages, range.end, &mut dst[range.end..])?;
                pages.read_range(written, part.guest.start, &mut dst[range])
            })
            .map_err(Fault::from)?
        };
        self.dirty.insert(part.index, page);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tracking {
    Domain,
    PendingWriteback,
    Live,
    AliasRead,
    AliasWrite,
}

#[derive(Clone)]
struct Leaf {
    region: Arc<Region>,
    mode: Mode,
    window: PageWindow,
    // Private mappings need this frozen page to reproduce a fork without publishing it.
    initial: FilePage,
    tracking: Tracking,
}

impl Leaf {
    fn write_back(
        &mut self,
        harvested: Option<Arc<RegionPage>>,
        held: Option<&mut Held>,
        pages: &dyn RegionPageAllocator,
    ) -> Result<(), ObjectError> {
        // take_written rearms the PTE before merging a projected file page.
        // Retain the bytes through a failed merge. A later COW write supersedes them.
        let previous = harvested.and_then(|page| {
            let clean = self.tracking == Tracking::Domain;
            self.tracking = Tracking::PendingWriteback;
            let initial = core::mem::replace(&mut self.initial, FilePage::Working(page));
            clean.then_some(initial)
        });
        if !matches!(self.tracking, Tracking::PendingWriteback | Tracking::AliasWrite) {
            return Ok(());
        }
        let FilePage::Working(page) = &self.initial else {
            return Err(ObjectError::InvalidData);
        };
        let held = held.ok_or(ObjectError::InvalidData)?;
        for part in self.window.pieces() {
            held.merge(pages, &part, page)?;
        }
        if self.tracking == Tracking::PendingWriteback {
            self.tracking = Tracking::Domain;
            if let Some(initial) = previous {
                self.initial = initial;
            }
        }
        Ok(())
    }
}

#[derive(Debug, serde::Serialize)]
pub(super) struct Window {
    pub address: u64,
    pub offset: u64,
    pub length: u64,
}
impl From<&Area> for Window {
    fn from(a: &Area) -> Self {
        Self {
            address: a.data,
            offset: a.region.offset,
            length: a.region.length,
        }
    }
}
#[derive(Debug, serde::Serialize)]
pub(super) struct WindowConflict {
    pub object: String,
    pub windows: [Window; 2],
    pub pc: u64,
}

// A different PC or changed registers (including progress through REP) starts a
// new observation. A single switch between two pages is normal on an initial fault.
#[derive(Default)]
struct FaultTrace {
    registers: Option<iface_domain::Registers>,
    older: Option<(u64, bool)>,
    previous: Option<(u64, bool)>,
}
impl FaultTrace {
    fn repeated(&mut self, mut regs: iface_domain::Registers, va: u64, write: bool) -> Option<u64> {
        regs.rflags &= !(1 << 16); // x86 sets RF on a restarted instruction.
        if self.registers != Some(regs) {
            self.registers = Some(regs);
            self.older = None;
            self.previous = None;
        }
        if let Some((last, was_write)) = &mut self.previous
            && *last == va
        {
            *was_write |= write;
            return None;
        }
        let other = self
            .older
            .and_then(|(older, w)| {
                self.previous
                    .filter(|(_, p)| older == va && (write || w || *p))
            })
            .map(|(v, _)| v);
        self.older = self.previous.replace((va, write));
        other
    }
}

pub(super) struct Regions {
    pub gate: Arc<super::gate::Gate>,
    mapper: Arc<Mapper>,
    pub owner: Option<ObjectId>,
    pub(super) file_env: Option<ObjectId>,
    volume_epoch: Option<u64>,
    trace: FaultTrace,
    pub fatal: Option<WindowConflict>,
    areas: BTreeMap<u64, Area>,
    image_windows: ImageWindows,
    leaves: BTreeMap<u64, Leaf>,
    // Private pages detached by mprotect(PROT_NONE), including any COW writes.
    detached: BTreeMap<u64, FilePage>,
    // A shared file mapping can retain a snapshot even after its last PTE
    // disappears. Keep this conservative flag across unmap and ordinary fork.
    shared_mapping_used: bool,
    local_shared_mapped: bool,
    held: BTreeMap<ObjectId, Held>,
    pending_files: BTreeMap<(ObjectId, iface_environment::LocalFileId), vfs::PendingFile>,
}

fn rounded(n: u64) -> Result<u64, i32> {
    elf::page_end(n).ok_or(22)
}

impl Regions {
    pub(super) fn empty(mapper: Arc<Mapper>) -> Self {
        Self {
            gate: super::gate::Gate::new(),
            mapper,
            owner: None,
            file_env: None,
            volume_epoch: None,
            trace: FaultTrace::default(),
            fatal: None,
            areas: BTreeMap::new(),
            image_windows: ImageWindows::default(),
            leaves: BTreeMap::new(),
            detached: BTreeMap::new(),
            shared_mapping_used: false,
            local_shared_mapped: false,
            held: BTreeMap::new(),
            pending_files: BTreeMap::new(),
        }
    }
    pub fn layout(
        mapper: Arc<Mapper>,
        bindings: ImageRegionMappings,
        memory: &super::memory::Memory,
        mut descriptor: impl FnMut([u64; 3]) -> Sys<()>,
    ) -> Sys<Self> {
        let mut regions = Self::empty(mapper);
        regions.volume_epoch = bindings.trial_volume_epoch;
        let mut next = BASE;
        let mut windows = WindowIndex::default();
        for (slot, region, mounted) in bindings.entries() {
            let size = region.length;
            let mut address = 0;
            if size != 0 {
                let prefix = region.offset % PAGE;
                let len = rounded(size.checked_add(prefix).ok_or(12)?)?;
                loop {
                    let end = next.checked_add(len).filter(|p| *p <= USER_TOP).ok_or(12)?;
                    match memory.overlap_end(next..end) {
                        Some(used_end) => next = used_end,
                        None => break,
                    }
                }
                address = next + prefix;
                let end = if let Some(row) = mounted {
                    windows.push(next, row)?;
                    next + len
                } else {
                    let region = region.try_clone().map_err(|_| 12)?;
                    let mode = regions.image_mode(&region);
                    regions.insert(next, address, region, mode)?
                };
                next = end.checked_add(PAGE).ok_or(12)?;
            }
            descriptor([u64::from(slot), address, size])?;
        }
        regions.image_windows = ImageWindows::new(bindings.mounted, windows);
        Ok(regions)
    }

    fn image_mode(&self, region: &Region) -> Mode {
        let trial_file = self.volume_epoch.is_some() && region.object.kind == TOOL_VOLUME_FILE_KIND;
        if !trial_file && super::readonly::is(&region.object.kind) { Mode::Read } else { Mode::SharedWrite }
    }

    fn materialize(&mut self, address: u64) -> Sys<Option<u64>> {
        if let Some(key) = self.area_key(address) { return Ok(Some(key)); }
        let Some(w) = self.image_windows.at(address) else { return Ok(None); };
        let (start, index) = (w.start, w.index);
        let region = w.region.try_clone().map_err(|_| 12)?;
        let mode = self.image_mode(&region);
        let area = Area {
            end: w.end, data: w.data, mode, region: Arc::try_new(region).map_err(|_| 12)?,
            file: None, snapshot: None, touched: false, inaccessible: false,
        };
        self.image_windows.remove(index..index + 1)?;
        self.areas.insert(start, area);
        Ok(Some(start))
    }
    pub fn insert(&mut self, start: u64, data: u64, region: Region, mode: Mode) -> Sys<u64> {
        let end = rounded(data.checked_add(region.length).ok_or(22)?)?;
        self.insert_extent(start, data, region, mode, end, None)
    }
    pub fn insert_extent(
        &mut self,
        start: u64,
        data: u64,
        region: Region,
        mode: Mode,
        end: u64,
        file: Option<(Arc<vfs::RegionFile>, u64)>,
    ) -> Sys<u64> {
        if end <= start
            || end % PAGE != 0
            || start % PAGE != 0
            || data < start
            || data - start >= PAGE
            || end > USER_TOP
            || region.offset.checked_add(region.length).is_none()
            || self.overlaps(start..end)
        {
            return Err(22);
        }
        let region = Arc::try_new(region).map_err(|_| 12)?;
        self.local_shared_mapped |= file.is_some() && !matches!(mode, Mode::Private(_));
        self.areas.insert(
            start,
            Area {
                end,
                data,
                region,
                file,
                mode,
                snapshot: None,
                touched: false,
                inaccessible: false,
            },
        );
        Ok(end)
    }
    fn area_key(&self, va: u64) -> Option<u64> {
        self.areas
            .range(..=va)
            .next_back()
            .filter(|(_, a)| va < a.end)
            .map(|(base, _)| *base)
    }
    pub fn overlaps(&self, range: Range<u64>) -> bool {
        self.image_windows.intersects(&range) || self.areas
            .range(..range.end)
            .next_back()
            .is_some_and(|(_, a)| a.end > range.start)
    }
    pub fn has_lease(&self) -> bool {
        !self.held.is_empty()
    }
    // The first user of a write-capable alias acquires the same object for
    // faults and futex keys. A split VMA keeps the captured source, even if
    // the original environment slot was subsequently rebound.
    fn capture_volume_area(&mut self, key: u64) -> Result<(), Fault> {
        let area = &self.areas[&key];
        if area.mode == Mode::SharedWrite && area.region.object.kind == TOOL_VOLUME_FILE_KIND {
            let env = self.file_env.as_ref().ok_or(Fault::Invalid)?;
            let region = self.mapper.env.capture_writable_region(env, &area.region, self.volume_epoch)?;
            self.areas.get_mut(&key).unwrap().region = Arc::try_new(region).map_err(|_| Fault::Exhausted)?;
        }
        Ok(())
    }

    pub fn shared_word(&mut self, va: u64) -> Sys<Option<threads::Key>> {
        let Some(key) = self.materialize(va)? else { return Ok(None); };
        // Only a completed lookup may select another futex table. Losing a
        // shared key on allocation failure strands the waiter on a private key.
        self.capture_volume_area(key).map_err(Fault::access_errno)?;
        Ok(self.shared_word_key(&self.areas[&key], va))
    }

    fn shared_word_key(&self, area: &Area, va: u64) -> Option<threads::Key> {
        let delta = va.checked_sub(area.data)?;
        if matches!(area.mode, Mode::Private(_)) || va.checked_add(4)? > area.end {
            return None;
        }
        if let Some((file, start)) = &area.file {
            let local = file.local.as_ref()?;
            let offset = start.checked_add(delta)?;
            let size = self.file_size(file);
            return (offset.checked_add(4)? <= size).then(|| threads::Key::File(local.env.clone(), local.id, offset));
        }
        (delta.checked_add(4)? <= area.region.length)
            .then(|| threads::Key::Region(area.region.object.clone(), area.region.offset + delta))
    }
    pub fn private_mode(&self, va: u64) -> Option<Protection> {
        let area = self.areas.get(&self.area_key(va)?)?;
        if area.inaccessible {
            return None;
        }
        match area.mode {
            Mode::Private(p) => Some(p),
            _ => None,
        }
    }
    pub fn rx_pages(&self) -> u64 {
        self.leaves
            .values()
            .filter(|l| l.mode == Mode::Private(Protection::ReadExecute))
            .count() as u64
    }
    pub fn resident(&self, address: u64) -> Option<bool> {
        self.end_at(address)
            .map(|_| self.leaves.contains_key(&address))
    }

    fn split_at(&mut self, edge: u64) {
        if let Some(key) = self.area_key(edge)
            && key < edge
        {
            let right = self.areas[&key].clone();
            self.areas.get_mut(&key).unwrap().end = edge;
            self.areas.insert(edge, right);
        }
    }
    pub fn end_at(&self, address: u64) -> Option<u64> {
        self.area_key(address).map(|key| self.areas[&key].end)
            .or_else(|| self.image_windows.at(address).map(|w| w.end))
    }

    pub fn next_start(&self, from: u64) -> Option<u64> {
        self.areas.range(from..).next().map(|(&start, _)| start)
            .into_iter().chain(self.image_windows.next_start(from)).min()
    }

    pub fn discard(&mut self, space: &dyn AddressSpace, range: Range<u64>) -> Sys<()> {
        // Preserve pending descriptor-visible data before evicting shared aliases.
        let shared: BTreeSet<_> = self
            .leaves
            .range(range.clone())
            .filter(|(_, leaf)| leaf.mode == Mode::SharedWrite)
            .map(|(_, leaf)| leaf.region.object.clone())
            .collect();
        for id in shared {
            self.collect(space, &id, None, true).map_err(read_errno)?;
        }
        unmap_pages(&mut self.leaves, range.clone(), |va, len| {
            space.unmap(va, len)
        })?;
        self.detached.retain(|va, _| !range.contains(va));
        Ok(())
    }

    pub fn private_end(&self, address: u64) -> Option<u64> {
        let area = self.areas.get(&self.area_key(address)?)?;
        matches!(area.mode, Mode::Private(_)).then_some(area.end)
    }

    fn sealed_private_run(
        &self,
        run: Range<u64>,
    ) -> Result<Vec<Arc<ExecutablePage>>, iface_domain::Error> {
        let count = (run.end - run.start) as usize / PAGE_SIZE;
        let pages = self
            .leaves
            .range(run)
            .map(|(_, leaf)| &leaf.initial);
        let mut sealed = Vec::new();
        sealed.try_reserve_exact(count).map_err(|_| iface_domain::Error::Exhausted)?;
        for page in pages {
            sealed.push(page.sealed(&self.mapper)?);
        }
        Ok(sealed)
    }

    fn map_private_run(
        space: &dyn AddressSpace,
        run: Range<u64>,
        prot: Protection,
        sealed: &[Arc<ExecutablePage>],
    ) -> Result<(), iface_domain::Error> {
        let len = (run.end - run.start) as usize;
        if prot == Protection::ReadExecute {
            space.map_executable(run.start, len, sealed)
        } else {
            space.map_frozen_region(run.start, len, prot, RegionMode::CopyOnWrite, sealed)
        }
    }

    pub fn protect_private(
        &mut self,
        space: &dyn AddressSpace,
        range: Range<u64>,
        protection: Option<Protection>,
    ) -> Sys<()> {
        let old = self.private_mode(range.start);
        if old == protection {
            return Ok(());
        }
        self.split_at(range.start);
        self.split_at(range.end);
        let Some(prot) = protection else {
            // ELF segments may leave holes inside a file mapping. The loader
            // reserves those addresses with PROT_NONE before placing segments.
            let gate = self.gate.clone();
            let _pause = (old == Some(Protection::ReadWrite)).then(|| gate.pause());
            for run in page_runs(self.leaves.range(range.clone()).map(|(&va, _)| va)) {
                let len = (run.end - run.start) as usize;
                if old == Some(Protection::ReadWrite) {
                    for dirty in space.take_written(run.start, len).map_err(|_| 12)? {
                        self.leaves.get_mut(&dirty.address).unwrap().initial =
                            FilePage::Working(dirty.page);
                    }
                }
                space.unmap(run.start, len).map_err(|_| 12)?;
                for va in run.step_by(PAGE_SIZE) {
                    self.detached
                        .insert(va, self.leaves.remove(&va).unwrap().initial);
                }
            }
            self.areas.get_mut(&range.start).unwrap().inaccessible = true;
            return Ok(());
        };
        let Some(old) = old else {
            let area = self.areas.get_mut(&range.start).unwrap();
            area.mode = Mode::Private(prot);
            area.inaccessible = false;
            return Ok(());
        };
        for run in page_runs(self.leaves.range(range.clone()).map(|(&va, _)| va)) {
            let len = (run.end - run.start) as usize;
            let gate = self.gate.clone();
            let _pause = (old == Protection::ReadWrite).then(|| gate.pause());
            let change = (|| {
                if old == Protection::ReadWrite {
                    for dirty in space.take_written(run.start, len)? {
                        self.leaves.get_mut(&dirty.address).unwrap().initial =
                            FilePage::Working(dirty.page);
                    }
                }
                if old != Protection::ReadExecute && prot != Protection::ReadExecute {
                    space.protect(run.start, len, prot)?;
                } else {
                    let sealed = self.sealed_private_run(run.clone())?;
                    space.unmap(run.start, len)?;
                    if let Err(err) = Self::map_private_run(space, run.clone(), prot, &sealed) {
                        // A partial map never publishes leaves. If restoring also fails,
                        // fault them in again with the old VMA and their original bytes.
                        if Self::map_private_run(space, run.clone(), old, &sealed).is_err() {
                            for address in (run.start..run.end).step_by(PAGE_SIZE) {
                                if let Some(leaf) = self.leaves.remove(&address) {
                                    self.detached.insert(address, leaf.initial);
                                }
                            }
                        }
                        return Err(err);
                    }
                }
                Ok(())
            })();
            if let Err(err) = change {
                if run.start > range.start {
                    self.split_at(run.start);
                    self.areas.get_mut(&range.start).unwrap().mode = Mode::Private(prot);
                }
                return Err(if err == iface_domain::Error::Permission {
                    13
                } else {
                    12
                });
            }
            for (_, leaf) in self.leaves.range_mut(run) {
                leaf.mode = Mode::Private(prot);
            }
        }
        self.areas.get_mut(&range.start).unwrap().mode = Mode::Private(prot);
        Ok(())
    }
    pub fn held(&self, id: &ObjectId) -> bool {
        self.held.contains_key(id)
    }

    pub fn incompatible_instruction(
        &mut self,
        regs: iface_domain::Registers,
        address: u64,
        write: bool,
    ) -> bool {
        let page = address & !(PAGE - 1);
        let Some(other) = self.trace.repeated(regs, page, write) else {
            return false;
        };
        let (Ok(Some(a)), Ok(Some(b))) = (self.materialize(page), self.materialize(other)) else {
            return false;
        };
        let (a, b) = (&self.areas[&a], &self.areas[&b]);
        if a.region.object != b.region.object
            || !self.held(&a.region.object)
            || matches!(a.mode, Mode::Private(_))
            || matches!(b.mode, Mode::Private(_))
        {
            return false;
        }
        let (first, second) = (a.window(page), b.window(other));
        if first == second || !first.overlaps(second) {
            return false;
        }
        self.fatal = Some(WindowConflict {
            object: a.region.object.to_string(),
            windows: [Window::from(a), Window::from(b)],
            pc: regs.rip,
        });
        true
    }

    // A peer may have promoted a read alias while this fault was waiting for
    // the kernel gate. Its trapped instruction can then retry directly.
    pub fn writable_alias(&self, address: u64) -> bool {
        self.leaves
            .get(&(address & !(PAGE - 1)))
            .is_some_and(|l| l.mode == Mode::SharedWrite && matches!(l.tracking, Tracking::AliasRead | Tracking::AliasWrite))
    }

    fn install(
        &mut self,
        space: &dyn AddressSpace,
        va: u64,
        leaf: Leaf,
        protection: Protection,
        mode: RegionMode,
    ) -> Result<(), Fault> {
        if matches!(leaf.mode, Mode::Private(_)) {
            map_private(&self.mapper, space, va, protection, &leaf.initial)?;
        } else {
            leaf.initial.map(space, va, protection, mode)?;
        }
        self.leaves.insert(va, leaf);
        Ok(())
    }

    fn aliases(&self, object: &ObjectId, window: PageWindow) -> Vec<(u64, Leaf)> {
        self.leaves
            .iter()
            .filter(|(_, l)| {
                &l.region.object == object
                    && !matches!(l.mode, Mode::Private(_))
                    && window.overlaps(l.window)
            })
            .map(|(&va, l)| (va, l.clone()))
            .collect()
    }

    fn promote(&mut self, space: &dyn AddressSpace, va: u64) -> Result<(), Fault> {
        let gate = self.gate.clone();
        let _pause = gate.pause();
        let _span = self.mapper.profile.span("linux.profile.phase.fault.alias_cow");
        let leaf = &self.leaves[&va];
        let region = leaf.region.clone();
        let window = leaf.window;
        let frame = build_page(&*self.mapper.pages, |dst| space.read(va, dst))?;
        let aliases = self.aliases(&region.object, window);
        self.collect(space, &region.object, Some(window), true)?;
        // One first-write copy serves every alias with identical byte placement.
        // Different masks must be reconstructed on their next access.
        for (address, mut alias) in aliases.into_iter().filter(|(_, l)| l.window == window) {
            let prot = if alias.mode == Mode::SharedWrite {
                Protection::ReadWrite
            } else {
                Protection::Read
            };
            alias.initial = FilePage::Working(frame.clone());
            alias.tracking = Tracking::AliasWrite;
            self.install(space, address, alias, prot, RegionMode::Shared)?;
        }
        Ok(())
    }

    pub fn fault(
        &mut self,
        space: &dyn AddressSpace,
        address: u64,
        write: bool,
    ) -> Result<FaultSource, Fault> {
        let va = address & !(PAGE - 1);
        let key = self.materialize(va).map_err(|_| Fault::Exhausted)?.ok_or(Fault::Invalid)?;
        if self.areas[&key].inaccessible {
            return Err(Fault::Invalid);
        }
        self.capture_volume_area(key)?;
        let area = &self.areas[&key];
        let mode = area.mode;
        let _span = self.mapper.profile.span(match mode {
            Mode::Private(Protection::ReadExecute) => "linux.profile.phase.fault.private_rx",
            Mode::Private(_) => "linux.profile.phase.fault.private_data",
            Mode::Read => "linux.profile.phase.fault.shared_read",
            Mode::SharedWrite => "linux.profile.phase.fault.shared_write",
        });
        let live = area.file.as_ref().and_then(|(file, offset)| {
            let (local, shared) = file.shared()?;
            // A private VMA keeps the source it selected before a window moved.
            (!matches!(mode, Mode::Private(_)) || local.backing().object == area.region.object)
                .then_some((local, shared, *offset))
        });
        if live.is_none() && va >= rounded(area.data + area.region.length).map_err(|_| Fault::Invalid)? {
            return Err(Fault::BeyondEof);
        }
        if write
            && matches!(
                mode,
                Mode::Read | Mode::Private(Protection::Read | Protection::ReadExecute)
            )
        {
            return Err(Fault::Invalid);
        }
        if let Some(leaf) = self.leaves.get(&va) {
            if write && leaf.mode == Mode::SharedWrite && leaf.tracking == Tracking::AliasRead {
                self.promote(space, va)?;
            }
            return Ok(FaultSource::Resident);
        }
        let region = area.region.clone();
        let object = &region.object;
        let window = area.window(va);
        if let Some((local, shared, offset)) = live {
            let relative = offset.checked_add(va.checked_sub(area.data).ok_or(Fault::Invalid)?)
                .ok_or(Fault::Invalid)?;
            let writable = mode == Mode::SharedWrite;
            let page = shared.map_page(local, relative as usize / PAGE_SIZE, writable, &self.gate)
                .map_err(|errno| if errno == 12 { Fault::Exhausted } else { Fault::BeyondEof })?;
            let (initial, perm, sharing) = match mode {
                Mode::Read => (FilePage::Working(page), Protection::Read, RegionMode::Shared),
                Mode::SharedWrite => (FilePage::Working(page), Protection::ReadWrite, RegionMode::Shared),
                Mode::Private(perm) => {
                    let snapshot = self.mapper.pages.try_duplicate(iface_domain::PageSource::Working(&page))?;
                    (FilePage::Frozen(ExecutablePage::try_seal(snapshot)?), perm, RegionMode::CopyOnWrite)
                }
            };
            let leaf = Leaf { region, mode, window, initial, tracking: Tracking::Live };
            self.install(space, va, leaf, perm, sharing)?;
            return Ok(FaultSource::Resident);
        }
        let required = area.region.offset + area.region.length;
        if !matches!(mode, Mode::Private(_)) {
            self.shared_mapping_used = true;
        }
        let mut residency = FaultSource::Resident;
        if mode == Mode::SharedWrite && !self.held.contains_key(object) {
            let held = self
                .mapper
                .claim(object, self.owner.as_ref().ok_or(Fault::Invalid)?)?;
            self.held.insert(object.clone(), held);
            residency = FaultSource::Backing;
            self.gate.has_leases.store(true, Ordering::Release);
        }
        let own = self.held(object) && !matches!(mode, Mode::Private(_));
        let aliases = if own {
            self.aliases(object, window)
        } else {
            Vec::new()
        };
        let page = if let Some(page) = self.detached.get(&va) {
            page.clone()
        } else if own {
            // Distinct byte windows can cover the same source page with different masks.
            // Keep its most recent bytes in the lease before installing another projection.
            self.collect(space, object, Some(window), true)?;
            let held = &self.held[object];
            if required > held.lease.view().len() as u64 {
                return Err(Fault::Invalid);
            }
            project(&*self.mapper.pages, window, |i| held.page(i))?
        } else {
            let area = self.areas.get_mut(&key).unwrap();
            if area.snapshot.is_none() {
                let (snapshot, source) = self.mapper.file_snapshot(object)?;
                area.snapshot = Some(Arc::try_new(snapshot).map_err(|_| Fault::Exhausted)?);
                residency = source;
            }
            let view = &area.snapshot.as_ref().unwrap().pages;
            if required > view.len() as u64 {
                return Err(Fault::Invalid);
            }
            project(&*self.mapper.pages, window, |i| view.page(i))?
        };
        let prot = match mode {
            Mode::SharedWrite => Protection::ReadWrite,
            Mode::Read => Protection::Read,
            Mode::Private(p) => p,
        };
        let sharing = if mode == Mode::Read {
            RegionMode::Shared
        } else {
            RegionMode::CopyOnWrite
        };
        let mut leaf = Leaf {
            region,
            mode,
            window,
            initial: page,
            tracking: Tracking::Domain,
        };
        if aliases.is_empty() {
            self.install(space, va, leaf, prot, sharing)?;
        } else {
            // Keep read projections resident together. One instruction may read
            // two different views of the same backing.
            for (old, mut alias) in aliases {
                alias.initial = project(&*self.mapper.pages, alias.window, |i| {
                    self.held[&leaf.region.object].page(i)
                })?;
                alias.tracking = Tracking::AliasRead;
                self.install(space, old, alias, Protection::Read, RegionMode::Shared)?;
            }
            leaf.tracking = Tracking::AliasRead;
            self.install(space, va, leaf, Protection::Read, RegionMode::Shared)?;
            if write {
                self.promote(space, va)?;
            }
        }
        self.detached.remove(&va);
        self.areas.get_mut(&key).unwrap().touched = true;
        Ok(residency)
    }

    fn collect(
        &mut self,
        space: &dyn AddressSpace,
        object: &ObjectId,
        window: Option<PageWindow>,
        evict: bool,
    ) -> Result<(), ObjectError> {
        if !self.shared_mapping_used {
            return Ok(());
        }
        let addresses: Vec<_> = self
            .leaves
            .iter()
            .filter(|(_, l)| {
                &l.region.object == object
                    && l.tracking != Tracking::Live
                    && !matches!(l.mode, Mode::Private(_))
                    && window.is_none_or(|wanted| wanted.overlaps(l.window))
            })
            .map(|(&v, _)| v)
            .collect();
        if addresses.is_empty() {
            return Ok(());
        }
        // Rearming a dirty PTE or replacing a projected alias requires a
        // quiescent mapping. Ordinary descriptor I/O without aliases skips it.
        let gate = self.gate.clone();
        let _pause = gate.pause();
        for va in addresses {
            let leaf = self.leaves.get_mut(&va).unwrap();
            let dirty = match (leaf.mode, leaf.tracking) {
                (Mode::SharedWrite, Tracking::Domain | Tracking::PendingWriteback) => space
                    .take_written(va, PAGE_SIZE)
                    .map_err(storage_error)?
                    .pop()
                    .map(|p| p.page),
                _ => None,
            };
            leaf.write_back(dirty, self.held.get_mut(object), &*self.mapper.pages)?;
            // A shared shadow is mutable until every hardware alias is removed.
            if evict || leaf.tracking == Tracking::AliasWrite {
                space
                    .unmap(va, PAGE_SIZE)
                    .map_err(storage_error)?;
                self.leaves.remove(&va);
            }
        }
        Ok(())
    }

    fn has_shared_writer(&self, id: &ObjectId) -> bool {
        self.shared_mapping_used
            && self
                .areas
                .values()
                .any(|a| a.touched && a.mode == Mode::SharedWrite && &a.region.object == id)
    }

    /// A new address space inherits open file descriptions and their offsets.
    /// Publish ordinary file edits before another carrier can run the child.
    pub(super) fn publish_inherited_files(
        &mut self,
        parent: &elf::Image,
        child: &elf::Image,
        mut targets: BTreeSet<ObjectId>,
    ) -> Sys<()> {
        targets.retain(|id| {
            self.held
                .get(id)
                .is_some_and(|h| !h.dirty.is_empty() || !h.lengths.is_empty())
                && !self.has_shared_writer(id)
        });
        if targets.is_empty() {
            return Ok(());
        }
        self.sync(&*parent.space, Some(&targets)).map_err(read_errno)?;
        // The child has private leaves only, but a read mapping may have
        // inherited the parent's snapshot from before this publication.
        child
            .regions
            .with(|r| r.sync(&*child.space, Some(&targets)))
            .map_err(read_errno)
    }

    pub fn sync(
        &mut self,
        space: &dyn AddressSpace,
        targets: Option<&BTreeSet<ObjectId>>,
    ) -> Result<(), ObjectError> {
        let ids: Vec<_> = self
            .held
            .keys()
            .filter(|id| targets.is_none_or(|set| set.contains(*id)))
            .cloned()
            .collect();
        if self.shared_mapping_used {
            self.sync_mappings(space, targets, &ids)?;
        }
        // Ordinary descriptor writes use the same publication boundary even
        // when all resident mappings are private.
        self.publish_files(ids)
    }
    pub(super) fn publish_files(&mut self, ids: Vec<ObjectId>) -> Result<(), ObjectError> {
        if ids.is_empty() {
            return Ok(());
        }
        let ids: BTreeSet<_> = ids.into_iter().collect();
        let mut changes: Vec<_> = self
            .held
            .iter_mut()
            .filter(|(id, _)| ids.contains(*id))
            .map(|(_, held)| held.frozen_write())
            .collect();
        self.mapper.objects.commit_page_leases(&mut changes)?;
        self.publish_fixed_times(&ids)?;
        self.publish_local_metadata(&ids)?;
        for id in ids {
            self.held.get_mut(&id).unwrap().published();
            if !self.has_shared_writer(&id) {
                self.held.remove(&id);
            }
        }
        self.gate
            .has_leases
            .store(!self.held.is_empty(), Ordering::Release);
        Ok(())
    }

    fn sync_mappings(
        &mut self,
        space: &dyn AddressSpace,
        targets: Option<&BTreeSet<ObjectId>>,
        ids: &[ObjectId],
    ) -> Result<(), ObjectError> {
        let selected = |id: &ObjectId| targets.is_none_or(|set| set.contains(id));
        let gate = self.gate.clone();
        let _pause = self
            .leaves
            .values()
            .any(|leaf| !matches!(leaf.mode, Mode::Private(_)) && selected(&leaf.region.object))
            .then(|| gate.pause());
        for id in ids {
            self.collect(space, id, None, false)?;
        }
        let reads: Vec<_> = self
            .leaves
            .iter()
            .filter(|(_, l)| l.mode == Mode::Read && selected(&l.region.object))
            .map(|(&v, _)| v)
            .collect();
        for run in page_runs(reads.into_iter()) {
            unmap_pages(&mut self.leaves, run, |va, len| space.unmap(va, len))
                .map_err(|_| ObjectError::Storage)?;
        }
        for area in self
            .areas
            .values_mut()
            .filter(|a| a.mode == Mode::Read && selected(&a.region.object))
        {
            area.snapshot = None;
        }
        // Release the pause before publishing. Rearmed PTEs separate later
        // user writes, and new alias faults wait for the checked-out Regions.
        Ok(())
    }
    pub fn sync_range(&mut self, space: &dyn AddressSpace, range: Range<u64>) -> Sys<()> {
        let mut ids = BTreeSet::new();
        let mut shared_files = BTreeMap::new();
        if self.image_windows.intersects(&range) && (self.shared_mapping_used || !self.held.is_empty()) {
            // Only another alias or a live descriptor can have state to flush
            // for an untouched window. Avoid copying the entire mounted index
            // when munmap spans a large part of the address space.
            let mut candidates: BTreeSet<_> = self.held.keys().collect();
            if self.shared_mapping_used {
                candidates.extend(self.areas.values().filter(|a| a.mode == Mode::Read && a.snapshot.is_some())
                    .map(|a| &a.region.object));
                candidates.extend(self.leaves.values().filter(|l| l.mode == Mode::Read).map(|l| &l.region.object));
            }
            self.image_windows.visit(&range, |region| {
                if candidates.contains(&region.object) {
                    ids.insert(region.object.clone());
                }
            });
        }
        for (_, area) in self.areas.range(..range.end) {
            if area.end <= range.start || matches!(area.mode, Mode::Private(_)) {
                continue;
            }
            if let Some((local, shared)) = area.file.as_ref().and_then(|(file, _)| file.shared()) {
                shared_files.entry(local.key()).or_insert((local, shared));
            } else {
                ids.insert(area.region.object.clone());
            }
        }
        for (_, (local, shared)) in shared_files {
            shared.sync(local)?;
        }
        self.sync(space, Some(&ids)).map_err(read_errno)
    }
    pub fn unmap(&mut self, space: &dyn AddressSpace, range: Range<u64>) -> Sys<()> {
        if range.is_empty() { return Ok(()); }
        self.sync_range(space, range.clone())?;
        // Partial windows use the normal split rules below. Entire untouched
        // windows have no PTE or private state to allocate or tear down.
        if self.image_windows.at(range.start).is_some_and(|w| w.start < range.start) {
            self.materialize(range.start)?;
        }
        if self.image_windows.at(range.end - 1).is_some_and(|w| w.end > range.end) {
            self.materialize(range.end - 1)?;
        }
        self.image_windows.reserve_removal(&range)?;
        unmap_pages(&mut self.leaves, range.clone(), |va, len| {
            space.unmap(va, len)
        })?;
        self.image_windows.remove_starts(&range)?;
        self.detached.retain(|va, _| !range.contains(va));
        let keys: Vec<_> = self
            .areas
            .range(..range.end)
            .filter(|(_, a)| a.end > range.start)
            .map(|(&va, _)| va)
            .collect();
        for key in keys {
            let mut a = self.areas.remove(&key).unwrap();
            if a.end > range.end {
                self.areas.insert(range.end, a.clone());
            }
            if key < range.start {
                a.end = range.start;
                self.areas.insert(key, a);
            }
        }
        self.held.retain(|id, held| {
            !held.dirty.is_empty()
                || !held.lengths.is_empty()
                || self
                    .areas
                    .values()
                    .any(|a| a.touched && a.mode == Mode::SharedWrite && a.region.object == *id)
        });
        self.gate
            .has_leases
            .store(!self.held.is_empty(), Ordering::Release);
        Ok(())
    }
    pub fn fork(
        &mut self,
        parent: &dyn AddressSpace,
        child: &dyn AddressSpace,
    ) -> Result<Self, iface_domain::Error> {
        let mut areas = self.areas.clone();
        for a in areas.values_mut() {
            a.touched = false;
        }
        let mut leaves = BTreeMap::new();
        for (&start, area) in &areas {
            let Mode::Private(prot) = area.mode else {
                continue;
            };
            let runs = page_runs(self.leaves.range(start..area.end).map(|(&va, _)| va));
            for run in runs {
                if prot == Protection::ReadWrite {
                    for page in parent.take_written(run.start, (run.end - run.start) as usize)? {
                        self.leaves.get_mut(&page.address).unwrap().initial =
                            FilePage::Working(page.page);
                    }
                }
                let sealed = self.sealed_private_run(run.clone())?;
                Self::map_private_run(child, run.clone(), prot, &sealed)?;
                leaves.extend(self.leaves.range(run).map(|(&va, l)| (va, l.clone())));
            }
        }
        Ok(Self {
            gate: super::gate::Gate::new(),
            mapper: self.mapper.clone(),
            owner: None,
            file_env: self.file_env.clone(),
            volume_epoch: self.volume_epoch,
            trace: FaultTrace::default(),
            fatal: None,
            areas,
            image_windows: self.image_windows.fork()?,
            leaves,
            detached: self.detached.clone(),
            shared_mapping_used: self.shared_mapping_used,
            local_shared_mapped: self.local_shared_mapped,
            held: BTreeMap::new(),
            pending_files: BTreeMap::new(),
        })
    }
    pub fn prepare(
        &mut self,
        space: &dyn AddressSpace,
        addr: u64,
        len: usize,
        write: bool,
    ) -> Sys<()> {
        let end = addr
            .checked_add(len as u64)
            .filter(|n| *n <= USER_TOP)
            .ok_or(14)?;
        if len == 0 || !self.overlaps(addr..end) {
            return Ok(());
        }
        for va in ((addr & !(PAGE - 1))..end).step_by(PAGE_SIZE) {
            if self.end_at(va).is_some() {
                self.fault(space, va, write).map_err(Fault::access_errno)?;
            }
        }
        Ok(())
    }
    // The descriptor holds the immutable version until its last close. Writable
    // regions still resolve their current version or local lease on each read.
    pub(super) fn read_immutable(
        &self,
        cached: &mut Option<FileSnapshot>,
        region: &Region,
        offset: u64,
        dst: &mut [u8],
    ) -> Sys<()> {
        if cached.is_none() {
            let (snapshot, _) = self.mapper.file_snapshot(&region.object).map_err(|fault| read_errno(fault.into()))?;
            *cached = Some(snapshot);
        }
        let source = cached.as_ref().unwrap();
        let start = region.offset.checked_add(offset).ok_or(22)?;
        let end = start.checked_add(dst.len() as u64).ok_or(22)?;
        if end > source.pages.len() as u64 {
            return Err(5);
        }
        source.read_bytes(start as usize, dst).map_err(|error| error.errno(5))
    }
    pub fn read_file(
        &mut self,
        space: Option<&dyn AddressSpace>,
        region: &Region,
        offset: u64,
        dst: &mut [u8],
    ) -> Sys<()> {
        let _span = self.mapper.profile.span("linux.profile.phase.file.read");
        if offset
            .checked_add(dst.len() as u64)
            .is_none_or(|end| end > region.length)
        {
            return Err(22);
        }
        let start = region.offset.checked_add(offset).ok_or(22)?;
        let source;
        let view = if self.held(&region.object) {
            if let Some(space) = space {
                self.collect(space, &region.object, None, false)
                    .map_err(read_errno)?;
            }
            None
        } else {
            source = self.mapper.read_source(&region.object).map_err(|error| error.errno(5))?;
            if source.revision().id.kind == toolbox::volume::KIND {
                let file = self.mapper.toolbox.volume.as_ref().ok_or(5)?.file(&source.revision().id).map_err(read_errno)?;
                return file.read(start as usize, dst).map_err(read_errno);
            }
            if let Some(bytes) = self.mapper.toolbox.boot_bytes(source.revision()) {
                let start = usize::try_from(start).map_err(|_| 5)?;
                let end = start.checked_add(dst.len()).ok_or(5)?;
                dst.copy_from_slice(bytes.get(start..end).ok_or(5)?);
                return Ok(());
            }
            Some(self.mapper.snapshot(&source).map_err(read_errno)?)
        };
        let len = view.as_ref().map_or_else(
            || self.held[&region.object].lease.view().len(),
            RegionPages::len,
        );
        if start
            .checked_add(dst.len() as u64)
            .is_none_or(|end| end > len as u64)
        {
            return Err(5);
        }
        for (index, chunk) in chunks(start, dst.len()) {
            let p = match &view {
                Some(view) => FilePage::Frozen(view.page(index).cloned().ok_or(5)?),
                None => self.held[&region.object].page(index).map_err(|_| 5)?,
            };
            let off = ((start + chunk.start as u64) % PAGE) as usize;
            p.read(self.mapper.pages.as_ref(), off, &mut dst[chunk])
                .map_err(|_| 5)?;
        }
        Ok(())
    }
    pub fn file_size(&self, file: &vfs::RegionFile) -> u64 {
        if let Some((_, shared)) = file.shared() {
            return shared.size.load(Ordering::Acquire);
        }
        if let Some(local) = &file.local {
            return self.pending_files.get(&local.key()).map_or_else(
                || file.committed.load(Ordering::Acquire), |p| p.update.eof);
        }
        let r = &file.region;
        self.held
            .get(&r.object)
            .and_then(|h| h.lengths.get(&(r.offset, r.length)))
            .map_or_else(|| file.committed.load(Ordering::Acquire), |(_, size)| *size)
    }

    pub fn stage_length(&mut self, file: &Arc<vfs::RegionFile>, size: u64) {
        let r = &file.region;
        self.held
            .get_mut(&r.object)
            .unwrap()
            .lengths
            .insert((r.offset, r.length), (file.clone(), size));
    }

    pub fn edit_file(
        &mut self,
        space: Option<&dyn AddressSpace>,
        region: &Region,
        offset: u64,
        len: usize,
        src: Option<&[u8]>,
    ) -> Sys<()> {
        let _span = self.mapper.profile.span("linux.profile.phase.file.write");
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > region.length)
            || src.is_some_and(|b| b.len() != len)
        {
            return Err(22);
        }
        if len == 0 {
            return Ok(());
        }
        self.claim_file(&region.object)?;
        if let Some(space) = space {
            self.collect(space, &region.object, None, true).map_err(read_errno)?;
        }
        let held = self.held.get_mut(&region.object).unwrap();
        let start = region.offset.checked_add(offset).ok_or(22)?;
        if start
            .checked_add(len as u64)
            .is_none_or(|end| end > held.lease.view().len() as u64)
        {
            return Err(22);
        }
        for (index, chunk) in chunks(start, len) {
            let off = ((start + chunk.start as u64) % PAGE) as usize;
            let end = off + chunk.len();
            let base = held.page(index).map_err(|_| 5)?;
            let pages = self.mapper.pages.as_ref();
            let p = if let Some(bytes) = src {
                let patch = &bytes[chunk];
                if patch.len() == PAGE_SIZE {
                    pages.page_with_prefix(patch).map_err(|_| 12)?
                } else {
                    let page = base.duplicate(pages).map_err(|_| 12)?;
                    pages.write_range(&page, off, patch).map_err(|_| 5)?;
                    page
                }
            } else {
                // The hole in the middle retains the constructor's zeros.
                build_page(pages, |dst| {
                    base.read(pages, 0, &mut dst[..off])?;
                    base.read(pages, end, &mut dst[end..])
                })
                .map_err(|e| if e == iface_domain::Error::Exhausted { 12 } else { 5 })?
            };
            held.dirty.insert(index, p);
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_pages_share_live_mappings_beyond_the_warm_set() {
        let source = Arc::new(RegionPage::default());
        let fresh_code = || ExecutablePage::seal(Arc::new(RegionPage::default())).ok().unwrap();
        let mut cache = ExecutablePages::default();
        let mapped = cache.publish(&source, fresh_code());
        let observed = Arc::downgrade(&mapped);
        for _ in 0..=WARM_CODE_PAGES {
            let other = Arc::new(RegionPage::default());
            cache.publish(&other, fresh_code());
        }
        assert!(Arc::ptr_eq(&mapped, &cache.get(&source).unwrap()));
        assert!(Arc::ptr_eq(&mapped, &cache.publish(&source, fresh_code())));
        drop(mapped);
        assert!(observed.upgrade().is_none());
        assert!(cache.get(&source).is_none());
        assert_eq!(cache.warm.len(), WARM_CODE_PAGES);
    }

    #[test]
    fn unmap_batches_contiguous_pages_and_keeps_the_failed_run_for_retry() {
        let mut pages =
            BTreeMap::from([(PAGE, ()), (2 * PAGE, ()), (4 * PAGE, ()), (6 * PAGE, ())]);
        let mut calls = Vec::new();
        let range = PAGE..6 * PAGE;
        let result = unmap_pages(&mut pages, range.clone(), |va, len| {
            calls.push((va, len));
            if va == 4 * PAGE {
                Err(iface_domain::Error::Busy)
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err(22));
        assert_eq!(calls, [(PAGE, 2 * PAGE_SIZE), (4 * PAGE, PAGE_SIZE)]);
        assert_eq!(
            pages.keys().copied().collect::<Vec<_>>(),
            [4 * PAGE, 6 * PAGE]
        );
        unmap_pages(&mut pages, range, |_, _| Ok(())).unwrap();
        assert_eq!(pages.keys().copied().collect::<Vec<_>>(), [6 * PAGE]);
    }

    struct TestLease {
        revision: ObjectVersion,
        pages: RegionPages,
    }
    impl RegionLease for TestLease {
        fn revision(&self) -> &ObjectVersion {
            &self.revision
        }
        fn view(&self) -> &RegionPages {
            &self.pages
        }
        fn commit(
            &mut self,
            writes: &BTreeMap<usize, Arc<RegionPage>>,
        ) -> Result<u64, ObjectError> {
            if !writes.is_empty() {
                self.pages = self.pages.replacing(writes)?;
                self.revision.version += 1;
            }
            Ok(self.revision.version)
        }
    }
    #[test]
    fn file_overlap_uses_backing_offsets_across_page_boundaries() {
        let split = PageWindow { file_offset: PAGE - 2, guest_offset: 1, len: 4 };
        let bytes = split.pieces().map(|p| (p.index, p.guest, p.source)).collect::<Vec<_>>();
        assert_eq!(bytes, [(0, 1..3, PAGE_SIZE - 2..PAGE_SIZE), (1, 3..5, 0..2)]);
        let second = PageWindow { file_offset: PAGE + 1, guest_offset: 30, len: 1 };
        assert!(split.overlaps(second) && second.overlaps(split));
        assert!(!split.overlaps(PageWindow { file_offset: PAGE + 2, ..second }));
        assert!(!split.overlaps(PageWindow { len: 0, ..second }));
        assert_eq!(split.full_page(), None);
        assert_eq!(PageWindow { file_offset: PAGE, guest_offset: 0, len: PAGE_SIZE as u16 }.full_page(), Some(1));
    }

    #[test]
    fn harvested_shared_write_survives_failed_partial_page_merge() {
        use core::sync::atomic::AtomicBool;
        struct Pages(AtomicBool);
        impl RegionPageAllocator for Pages {
            fn zeroed(&self) -> Arc<RegionPage> {
                Arc::default()
            }
            fn page_with_prefix(&self, bytes: &[u8]) -> Result<Arc<RegionPage>, iface_domain::Error> {
                assert!(bytes.is_empty());
                if self.0.swap(false, Relaxed) {
                    Err(iface_domain::Error::Exhausted)
                } else {
                    Ok(self.zeroed())
                }
            }
        }
        for later in [None, Some(b'b')] {
            let object = ObjectId { kind: REGION.into(), random: 1 };
            let mut held = Held {
                lease: Box::new(TestLease {
                    revision: ObjectVersion { id: object.clone(), version: 1 },
                    pages: RegionPages::try_from_bytes(b"1234").unwrap(),
                }),
                dirty: BTreeMap::new(),
                lengths: BTreeMap::new(),
                modified: BTreeMap::new(),
            };
            let mut leaf = Leaf {
                region: Arc::new(Region { object, offset: 2, length: 1 }),
                mode: Mode::SharedWrite,
                window: PageWindow { file_offset: 2, guest_offset: 0, len: 1 },
                initial: FilePage::Frozen(held.lease.view().pages()[0].clone()),
                tracking: Tracking::Domain,
            };
            let allocator = Pages(AtomicBool::new(true));
            let first = RegionPages::page_from_bytes(b"a").unwrap();
            let error = leaf.write_back(Some(first), Some(&mut held), &allocator).unwrap_err();
            assert!(held.dirty.is_empty());
            // take_written has rearmed the hardware dirty bit. A retry may
            // see no page or a newer write to the same mapped byte.
            let next = later.map(|b| RegionPages::page_from_bytes(&[b]).unwrap());
            leaf.write_back(next, Some(&mut held), &allocator).unwrap();
            let mut actual = [0; 4];
            held.page(0).unwrap().read(&allocator, 0, &mut actual).unwrap();
            assert_eq!(actual, [b'1', b'2', later.unwrap_or(b'a'), b'4']);
            assert_eq!(error, ObjectError::OutOfMemory);
            held.dirty.clear();
            leaf.write_back(None, Some(&mut held), &allocator).unwrap();
            assert!(held.dirty.is_empty());
        }
    }
    #[test]
    fn pending_file_bytes_and_length_publish_once_and_discard_together() {
        let object = ObjectId {
            kind: REGION.into(),
            random: 1,
        };
        let file = Arc::new(vfs::RegionFile::new(Region {
            object: object.clone(),
            offset: 0,
            length: 4,
        }));
        let mut h = Held {
            lease: Box::new(TestLease {
                revision: ObjectVersion {
                    id: object,
                    version: 1,
                },
                pages: RegionPages::from_bytes(b"read"),
            }),
            dirty: BTreeMap::new(),
            lengths: BTreeMap::new(),
            modified: BTreeMap::new(),
        };
        fn publish(h: &mut Held) {
            let write = h.frozen_write();
            write.lease.commit(write.pages).unwrap();
            h.published();
        }
        for bytes in [b"one", b"two"] {
            h.dirty
                .insert(0, RegionPages::page_from_bytes(bytes).unwrap());
            h.lengths.insert((0, 4), (file.clone(), 3));
        }
        assert!(
            matches!(h.page(0).unwrap(), FilePage::Working(page) if page.0[0].load(Relaxed) == b't')
        );
        assert_eq!(h.lease.view().pages()[0].byte(0), b'r');
        assert_eq!(file.committed.load(Relaxed), 4);
        publish(&mut h);
        publish(&mut h);
        assert_eq!(h.lease.revision().version, 2);
        assert_eq!(h.lease.view().pages()[0].byte(0), b't');
        h.dirty
            .insert(0, RegionPages::page_from_bytes(b"two").unwrap());
        h.lengths.insert((0, 4), (file.clone(), 3));
        publish(&mut h);
        assert_eq!(h.lease.revision().version, 2);
        h.dirty
            .insert(0, RegionPages::page_from_bytes(b"two").unwrap());
        h.lengths.insert((0, 4), (file.clone(), 4));
        publish(&mut h);
        assert_eq!(h.lease.revision().version, 3);
        assert_eq!(file.committed.load(Relaxed), 4);
        h.lengths.insert((0, 4), (file.clone(), 0));
        let latest = h.lease.view().clone();
        h.dirty
            .insert(0, RegionPages::page_from_bytes(b"?").unwrap());
        drop(h);
        assert_eq!(latest.pages()[0].byte(0), b't');
        assert_eq!(file.committed.load(Relaxed), 4);
    }
    #[test]
    fn cloned_areas_share_descriptors_and_can_invalidate_separately() {
        let id = ObjectId { kind: "region".into(), random: 7 };
        let revision = ObjectVersion { id: id.clone(), version: 1 };
        let source = VersionHandle::new(revision, || Err(ObjectError::Unsupported));
        let parent = Area {
            end: BASE + PAGE,
            data: BASE,
            region: Arc::new(Region { object: id, offset: 0, length: PAGE }),
            file: None,
            mode: Mode::Read,
            snapshot: Some(Arc::new(FileSnapshot {
                source,
                pages: FilePages::Object(RegionPages::from_bytes(b"pinned")),
            })),
            touched: true,
            inaccessible: false,
        };
        let mut child = parent.clone();
        assert!(Arc::ptr_eq(&parent.region, &child.region));
        assert!(Arc::ptr_eq(parent.snapshot.as_ref().unwrap(), child.snapshot.as_ref().unwrap()));
        child.snapshot = None;
        child.touched = false;
        child.inaccessible = true;
        assert!(child.snapshot.is_none() && !child.touched && child.inaccessible);
        assert!(parent.snapshot.is_some() && parent.touched && !parent.inaccessible);
    }

    #[test]
    fn full_pages_keep_identity_and_file_windows_can_span_two_backing_pages() {
        let backing = RegionPages::from_bytes(
            &[alloc::vec![11; PAGE_SIZE], alloc::vec![22; PAGE_SIZE]].concat(),
        );
        let mut area = Area {
            file: None,
            end: BASE + 2 * PAGE,
            data: BASE,
            region: Arc::new(Region {
                object: ObjectId {
                    kind: "region".into(),
                    random: 1,
                },
                offset: 0,
                length: PAGE,
            }),
            mode: Mode::Read,
            snapshot: None,
            touched: false,
                inaccessible: false,
        };
        struct Pages;
        impl RegionPageAllocator for Pages {
            fn zeroed(&self) -> Arc<RegionPage> {
                Arc::new(RegionPage::default())
            }
        }
        let get = |i: usize| Ok(FilePage::Frozen(backing.pages()[i].clone()));
        let full = project(&Pages, area.window(BASE), get).unwrap();
        assert!(matches!(full, FilePage::Frozen(page) if Arc::ptr_eq(&page, &backing.pages()[0])));
        let binding = Arc::get_mut(&mut area.region).unwrap();
        binding.offset = PAGE - 2;
        binding.length = 4;
        let window = project(&Pages, area.window(BASE), get).unwrap();
        assert!(matches!(&window, FilePage::Frozen(pin) if backing.pages().iter().all(|page| !Arc::ptr_eq(pin, page))));
        assert_eq!(
            {
                let mut bytes = [0; 5];
                window.read(&Pages, 0, &mut bytes).unwrap();
                bytes
            },
            [11, 11, 22, 22, 0]
        );
        area.data = BASE + 3;
        let shifted = project(&Pages, area.window(BASE), get).unwrap();
        assert_eq!(
            {
                let mut bytes = [0; 8];
                shifted.read(&Pages, 0, &mut bytes).unwrap();
                bytes
            },
            [0, 0, 0, 11, 11, 22, 22, 0]
        );
    }
}

fn chunks(start: u64, len: usize) -> impl Iterator<Item = (usize, Range<usize>)> {
    let mut done = 0;
    core::iter::from_fn(move || {
        if done == len {
            return None;
        }
        let pos = start + done as u64;
        let n = (PAGE_SIZE - (pos % PAGE) as usize).min(len - done);
        let from = done;
        done += n;
        Some(((pos / PAGE) as usize, from..done))
    })
}
