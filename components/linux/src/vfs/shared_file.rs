//! A local shared-memory file has one set of writable pages per environment.
//! Mappings pin these same pages even after unlink or close of the opening fd.
use super::*;
use iface_domain::{PAGE_SIZE, RegionPage};
use iface_environment::LocalFileUpdate;

pub(crate) struct SharedFile {
    mapper: Arc<mapping::Mapper>,
    data: ServiceState<Data>,
    pub size: AtomicU64,
    pub capacity: AtomicU64,
}

struct Data {
    base: Option<iface_object::RegionPages>,
    pages: BTreeMap<usize, Arc<RegionPage>>,
    dirty: BTreeSet<usize>,
    mapped_writable: BTreeSet<usize>,
    gates: Vec<Weak<gate::Gate>>,
    published_size: u64,
    changed_size: bool,
    modified: Option<iface_environment::FileTime>,
}

impl SharedFile {
    pub fn new(mapper: Arc<mapping::Mapper>, size: u64, capacity: u64) -> Self {
        Self {
            mapper,
            data: ServiceState::new(Data {
                base: None,
                pages: BTreeMap::new(),
                dirty: BTreeSet::new(),
                mapped_writable: BTreeSet::new(),
                gates: Vec::new(),
                published_size: size,
                changed_size: false,
                modified: None,
            }),
            size: AtomicU64::new(size),
            capacity: AtomicU64::new(capacity),
        }
    }

    fn page(&self, data: &mut Data, region: &Region, index: usize) -> Sys<Arc<RegionPage>> {
        if let Some(page) = data.pages.get(&index) {
            return Ok(page.clone());
        }
        let start = (index as u64).checked_mul(PAGE_SIZE as u64).ok_or(27)?;
        let available = region.length.saturating_sub(start).min(PAGE_SIZE as u64) as usize;
        let mut bytes = Vec::new();
        if available != 0 {
            if data.base.is_none() {
                let pin = self.mapper.read_source(&region.object).map_err(|error| error.errno(5))?;
                data.base = Some(self.mapper.snapshot(&pin).map_err(mapping::read_errno)?);
            }
            let offset =
                usize::try_from(region.offset.checked_add(start).ok_or(27)?).map_err(|_| 27)?;
            bytes.try_reserve_exact(available).map_err(|_| 12)?;
            bytes.resize(available, 0);
            data.base
                .as_ref()
                .unwrap()
                .read_range(offset, &mut bytes)
                .map_err(mapping::read_errno)?;
        }
        let page = self.mapper.pages.page_with_prefix(&bytes).map_err(|_| 12)?;
        data.pages.insert(index, page.clone());
        Ok(page)
    }

    fn edit(
        &self,
        data: &mut Data,
        region: &Region,
        mut offset: u64,
        mut len: usize,
        mut src: Option<&[u8]>,
    ) -> Sys<()> {
        while len != 0 {
            let index = offset as usize / PAGE_SIZE;
            let within = offset as usize % PAGE_SIZE;
            let n = len.min(PAGE_SIZE - within);
            // Holes beyond the published backing already read as zero.
            if src.is_some() || offset < region.length || data.pages.contains_key(&index) {
                let page = self.page(data, region, index)?;
                if let Some(bytes) = src {
                    self.mapper
                        .pages
                        .write_range(&page, within, &bytes[..n])
                        .map_err(|_| 5)?;
                    src = Some(&bytes[n..]);
                } else {
                    for byte in &page.0[within..within + n] {
                        byte.store(0, Ordering::Relaxed);
                    }
                }
                data.dirty.insert(index);
            }
            offset += n as u64;
            len -= n;
        }
        Ok(())
    }

    pub fn read(&self, local: &LocalFile, offset: u64, out: &mut [u8]) -> Sys<usize> {
        self.data.with(|data| {
            let n = self
                .size
                .load(Ordering::Relaxed)
                .saturating_sub(offset)
                .min(out.len() as u64) as usize;
            let region = local.backing();
            let mut done = 0;
            while done < n {
                let pos = offset as usize + done;
                let within = pos % PAGE_SIZE;
                let amount = (PAGE_SIZE - within).min(n - done);
                let page = self.page(data, &region, pos / PAGE_SIZE)?;
                self.mapper
                    .pages
                    .read_range(&page, within, &mut out[done..done + amount])
                    .map_err(|_| 5)?;
                done += amount;
            }
            Ok(n)
        })
    }

    fn resize(&self, data: &mut Data, local: &LocalFile, region: &Region, size: u64) -> Sys<()> {
        let old = self.size.load(Ordering::Relaxed);
        if size == old {
            return Ok(());
        }
        if size > i64::MAX as u64 {
            return Err(27);
        }
        // The logical file is the shared writer for all cooperating processes.
        local
            .api
            .reserve_local_eof(&local.env, local.id, &region.object, size)
            .map_err(path::path_errno)?;
        let start = old.min(size);
        if let Err(err) = self.edit(data, region, start, old.abs_diff(size) as usize, None) {
            local
                .api
                .reserve_local_eof(&local.env, local.id, &region.object, old)
                .map_err(path::path_errno)?;
            return Err(err);
        }
        let cap = self.capacity.load(Ordering::Relaxed);
        if size > cap {
            self.capacity.store(
                size.max(cap.saturating_mul(2)).max(PAGE_SIZE as u64),
                Ordering::Release,
            );
        }
        self.size.store(size, Ordering::Release);
        data.changed_size = true;
        Ok(())
    }

    pub fn modified(&self) -> Option<iface_environment::FileTime> {
        self.data.with(|data| data.modified)
    }

    pub fn truncate(&self, local: &LocalFile, size: u64) -> Sys<()> {
        self.data.with(|data| {
            if size != self.size.load(Ordering::Relaxed) {
                self.resize(data, local, &local.backing(), size)?;
                data.modified = self.mapper.file_now();
            }
            Ok(())
        })
    }

    pub fn write(
        &self,
        local: &LocalFile,
        offset: &mut u64,
        append: bool,
        bytes: &[u8],
    ) -> Sys<usize> {
        self.data.with(|data| {
            let size = self.size.load(Ordering::Relaxed);
            let start = if append { size } else { *offset };
            let end = start
                .checked_add(bytes.len() as u64)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or(27)?;
            let region = local.backing();
            self.resize(data, local, &region, end.max(size))?;
            self.edit(data, &region, start, bytes.len(), Some(bytes))?;
            data.modified = self.mapper.file_now();
            *offset = end;
            Ok(bytes.len())
        })
    }

    pub fn map_page(
        &self,
        local: &LocalFile,
        index: usize,
        writable: bool,
        gate: &Arc<gate::Gate>,
    ) -> Sys<Arc<RegionPage>> {
        self.data.with(|data| {
            if index >= (self.size.load(Ordering::Relaxed) as usize).div_ceil(PAGE_SIZE) {
                return Err(14);
            }
            let page = self.page(data, &local.backing(), index)?;
            if writable {
                data.mapped_writable.insert(index);
                let gate = Arc::downgrade(gate);
                data.gates.retain(|g| g.strong_count() != 0);
                if !data.gates.iter().any(|g| g.ptr_eq(&gate)) {
                    data.gates.push(gate);
                }
            }
            Ok(page)
        })
    }

    pub fn sync(&self, local: &LocalFile) -> Sys<()> {
        self.with_published(local, |_, _| Ok(()))
    }

    /// Logical page boundaries need not line up with a bounded file's
    /// backing. Preserve bytes belonging to adjacent windows in both edges.
    fn freeze_page(
        &self,
        view: &iface_object::RegionPages,
        offset: usize,
        page: &RegionPage,
        length: usize,
        frozen: &mut BTreeMap<usize, Arc<RegionPage>>,
    ) -> Sys<()> {
        let mut copied = 0;
        while copied < length {
            let pos = offset.checked_add(copied).ok_or(27)?;
            let index = pos / PAGE_SIZE;
            let within = pos % PAGE_SIZE;
            let n = (PAGE_SIZE - within).min(length - copied);
            let old = view.page(index).ok_or(5)?;
            if (0..n).any(|i| page.0[copied + i].load(Ordering::Relaxed) != old.byte(within + i)) {
                if within == 0 && copied == 0 && (n == PAGE_SIZE || pos + n == view.len()) {
                    let copy = self.mapper.pages.try_duplicate(iface_domain::PageSource::Working(page)).map_err(|_| 12)?;
                    frozen.insert(index, copy);
                } else {
                    use alloc::collections::btree_map::Entry;
                    let target = match frozen.entry(index) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(
                            self.mapper.pages.try_duplicate(iface_domain::PageSource::Frozen(old)).map_err(|_| 12)?
                        ),
                    };
                    for i in 0..n {
                        target.0[within + i].store(page.0[copied + i].load(Ordering::Relaxed), Ordering::Relaxed);
                    }
                }
            }
            copied += n;
        }
        Ok(())
    }

    pub fn snapshot(&self, local: &LocalFile) -> Sys<iface_environment::SharedFileSnapshot> {
        self.with_published(local, |region, published| {
            let source = match published {
                Some(revision) => self.mapper.pin_published(&revision)?,
                None => self.mapper.read_source(&region.object).map_err(|error| error.errno(5))?,
            };
            Ok(iface_environment::SharedFileSnapshot {
                file: local.id,
                source,
                source_offset: region.offset,
                backing: region.clone(),
                eof: self.size.load(Ordering::Relaxed),
            })
        })
    }

    fn with_published<T>(
        &self, local: &LocalFile, finish: impl FnOnce(&Region, Option<ObjectVersion>) -> Sys<T>,
    ) -> Sys<T> {
        self.data.with(|data| {
            if data.dirty.is_empty() && data.mapped_writable.is_empty() && !data.changed_size {
                return finish(&local.backing(), None);
            }
            let previous = local.backing();
            let mut lease = self.mapper.shared_file_lease(&previous.object)?;
            let capacity = self.capacity.load(Ordering::Relaxed);
            let object_size = lease.view().len() as u64;
            if previous.offset.checked_add(previous.length).is_none_or(|end| end > object_size) {
                return Err(22);
            }
            if capacity > previous.length && (previous.offset != 0 || previous.length != object_size) {
                let source = lease.view().clone();
                drop(lease);
                let (next, published) = self.mapper.copy_file_window(
                    &source, &previous, data.published_size, capacity, |next, lease| {
                        let published = self.publish_pages(local, data, &previous, next, lease)?;
                        Ok((next.clone(), published))
                    },
                )?;
                // Publication transferred the backing to the environment.
                return finish(&next, published);
            }
            if capacity > object_size {
                lease.grow(usize::try_from(capacity).map_err(|_| 27)?).map_err(mapping::capacity_errno)?;
            }
            let next = Region { length: capacity, ..previous.clone() };
            let published = self.publish_pages(local, data, &previous, &next, lease.as_mut())?;
            drop(lease);
            finish(&next, published)
        })
    }

    fn publish_pages(
        &self,
        local: &LocalFile,
        data: &mut Data,
        previous: &Region,
        next: &Region,
        lease: &mut dyn iface_object::RegionLease,
    ) -> Sys<Option<ObjectVersion>> {
        let capacity = next.length;
        let mut frozen = BTreeMap::new();
        {
            // Stop users of the mapped writable pages only for the copy.
            // Storage I/O happens after native execution can resume.
            let gates: Vec<_> = data.gates.iter().filter_map(Weak::upgrade).collect();
            let _pauses: Vec<_> = gates.iter().map(|g| g.pause()).collect();
            for &index in data.dirty.union(&data.mapped_writable) {
                let page = &data.pages[&index];
                let start = index.checked_mul(PAGE_SIZE).ok_or(27)?;
                let length = (capacity as usize).saturating_sub(start).min(PAGE_SIZE);
                let offset = (next.offset as usize).checked_add(start).ok_or(27)?;
                self.freeze_page(lease.view(), offset, page, length, &mut frozen)?;
            }
        }
        let modified = data.modified.or_else(|| (!frozen.is_empty()).then(|| self.mapper.file_now()).flatten());
        let published = if !frozen.is_empty() || data.changed_size {
            let previous_version = lease.revision().version;
            let version = lease.commit(&frozen).map_err(mapping::read_errno)?;
            // Only an actual commit materializes a trial descriptor. An EOF-only
            // publication can still refer to the descriptor's original source.
            (version != previous_version).then(|| lease.revision().clone())
        } else {
            None
        };
        if data.changed_size || modified.is_some() {
            let eof = self.size.load(Ordering::Relaxed);
            if !data.changed_size {
                local.api.reserve_local_eof(&local.env, local.id, &previous.object, eof).map_err(path::path_errno)?;
            }
            local
                .api
                .publish_local_files_at(
                    &local.env,
                    &previous.object,
                    &[LocalFileUpdate {
                        file: local.id,
                        expected: previous.clone(),
                        backing: next.clone(),
                        eof,
                    }],
                    &[modified],
                )
                .map_err(path::path_errno)?;
            local.published(next, eof);
            data.published_size = eof;
        }
        data.dirty.clear();
        data.changed_size = false;
        data.modified = None;
        data.base = Some(lease.view().clone());
        Ok(published)
    }
}
