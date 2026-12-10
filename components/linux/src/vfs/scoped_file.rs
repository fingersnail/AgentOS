//! One open identity for all descriptions of a local file in an environment.
use super::*;
use alloc::sync::Weak;
use iface_domain::AddressSpace;
use spin::Once;
use iface_environment::{Environments, LocalFileId, LocalFileUpdate, OpenLocalFile, Region, Slot};

type Backings = ThreadLock<FixedBackings>;
type OpenKey = (ObjectId, LocalFileId);
pub(super) type OpenFiles = ThreadLock<BTreeMap<OpenKey, OpenEntry>>;

pub(super) struct OpenEntry {
    file: Weak<RegionFile>,
    state: Weak<FileState>,
}

pub(super) struct FileState {
    pub(super) shared: Once<super::shared_file::SharedFile>,
    participant: ServiceState<Option<Participant>>,
    backing: ThreadLock<Region>,
}

type RegionsRef = Weak<ServiceState<Box<mapping::Regions>>>;

struct Participant {
    regions: RegionsRef,
    space: Weak<dyn AddressSpace>,
    opens: Vec<Weak<()>>,
}

impl RegionFile {
    /// Only enlist writable opens and shared mappings. The first competing image
    /// collects the previous image's dirty pages before either gets live pages.
    pub(super) fn engage(self: &Arc<Self>, image: &elf::Image, handle: &Arc<()>) -> Sys<()> {
        let Some(local) = &self.local else { return Ok(()) };
        if self.shared().is_some() { return Ok(()) }
        let state = &local.state;
        let regions = Arc::downgrade(&image.regions);
        state.participant.with(|previous| {
            if state.shared.get().is_some() { return Ok(()) }
            if let Some(old) = previous {
                old.opens.retain(|open| open.strong_count() != 0);
                if old.regions.ptr_eq(&regions) {
                    old.opens.push(Arc::downgrade(handle));
                    return Ok(());
                }
                if let (Some(map), Some(space)) = (old.regions.upgrade(), old.space.upgrade()) {
                    let promoted = map.with(|map| -> Sys<bool> {
                        if old.opens.is_empty() && !map.uses_local(self) { return Ok(false) }
                        map.promote_local(&*space, self)?;
                        Ok(true)
                    })?;
                    if promoted {
                        *previous = None;
                        return Ok(());
                    }
                }
            }
            *previous = Some(Participant {
                regions, space: Arc::downgrade(&image.space), opens: vec![Arc::downgrade(handle)],
            });
            Ok(())
        })
    }

    pub(crate) fn activate_shared(&self, mapper: Arc<mapping::Mapper>) -> Sys<()> {
        let local = self.local.as_ref().ok_or(5)?;
        local.state.shared.call_once(|| super::shared_file::SharedFile::new(
            mapper, self.committed.load(Ordering::Acquire), local.backing().length,
        ));
        Ok(())
    }
}

pub(crate) struct LocalFile {
    pub api: Arc<dyn Environments>,
    pub env: ObjectId,
    pub id: LocalFileId,
    pub(super) state: Arc<FileState>,
    fixed: Weak<Backings>,
    open: Weak<OpenFiles>,
}

impl LocalFile {
    pub(crate) fn key(&self) -> OpenKey {
        (self.env.clone(), self.id)
    }

    pub(crate) fn backing(&self) -> Region {
        self.state.backing.with(|r| r.clone())
    }

    pub(crate) fn published(&self, next: &Region, eof: u64) {
        self.state.backing.with(|r| *r = next.clone());
        if let Some(fixed) = self.fixed.upgrade() {
            remember(&fixed, next, eof);
        }
    }
}

impl Drop for LocalFile {
    fn drop(&mut self) {
        if let Some(shared) = self.state.shared.get() {
            let _ = shared.sync(self);
        }
        if let Some(open) = self.open.upgrade() {
            open.with(|files| {
                let key = self.key();
                if files.get(&key).is_some_and(|entry| entry.file.strong_count() == 0) {
                    files.remove(&key);
                }
            });
        }
        self.api.close_local_file(&self.env, self.id);
    }
}

fn remember(fixed: &Backings, r: &Region, eof: u64) {
    let key = (r.object.clone(), r.offset, r.length);
    fixed.with(|backings| {
        if eof != r.length {
            backings.file(r).committed.store(eof, Ordering::Release);
        } else if let Some(file) = backings.files.get(&key) {
            file.committed.store(eof, Ordering::Release);
        }
    });
}

impl FileView {
    pub(super) fn bound(
        &self,
        svc: &Linux,
        env: &ObjectId,
        path: &str,
        slot: Slot,
        r: &Region,
    ) -> Sys<Arc<RegionFile>> {
        if readonly::is(&r.object.kind) {
            return Ok(self.file(r));
        }
        let Some((OpenLocalFile { id, backing, eof }, shared_view)) = svc
            .env
            .open_local_file_with_sharing(env, slot, r)
            .map_err(path::path_errno)?
        else {
            return Ok(self.file(r));
        };
        let key = (env.clone(), id);
        let (file, shared) = self.open.with(|files| {
            let existing = files.get(&key);
            if let Some(file) = existing.and_then(|entry| entry.file.upgrade()) {
                return (file, true);
            }
            // The last RegionFile can be in its destructor flushing mapped
            // bytes while a concurrent open acquires the same environment ID.
            let state = existing.and_then(|entry| entry.state.upgrade()).unwrap_or_else(|| {
                let shared = Once::new();
                if shared_view || path.starts_with("/dev/shm/") {
                    shared.call_once(|| super::shared_file::SharedFile::new(svc.mapper.clone(), eof, backing.length));
                }
                Arc::new(FileState {
                    shared, participant: ServiceState::new(None),
                    backing: ThreadLock::new(backing.clone()),
                })
            });
            let mut file = RegionFile::new(backing.clone());
            file.committed.store(eof, Ordering::Relaxed);
            file.local = Some(LocalFile {
                api: svc.env.clone(),
                env: env.clone(),
                id,
                state: state.clone(),
                fixed: Arc::downgrade(&self.fixed),
                open: Arc::downgrade(&self.open),
            });
            let file = Arc::new(file);
            files.insert(key, OpenEntry { file: Arc::downgrade(&file), state: Arc::downgrade(&state) });
            (file, false)
        });
        if shared {
            // The existing Arc already owns one reference to the environment file.
            svc.env.close_local_file(env, id);
        } else {
            remember(&self.fixed, r, eof);
        }
        Ok(file)
    }
}

impl iface_environment::SharedFileSnapshots for Linux {
    fn capture(
        &self, env: &ObjectId,
    ) -> Result<Vec<iface_environment::SharedFileSnapshot>, iface_environment::EnvironmentError> {
        use iface_environment::EnvironmentError;
        // Last-close writeback also enters this registry. Finish borrowing
        // and drop any strong file references outside its lock.
        let (files, closing) = self.file_view.open.with(|open| {
            let mut files = Vec::new();
            let mut closing = false;
            for (_, entry) in open.range((env.clone(), LocalFileId(0))..=(env.clone(), LocalFileId(u64::MAX))) {
                if entry.state.upgrade().is_some_and(|state| state.shared.get().is_some()) {
                    match entry.file.upgrade() {
                        Some(file) => files.push(file),
                        None => closing = true,
                    }
                }
            }
            (files, closing)
        });
        if closing {
            return Err(EnvironmentError::Busy);
        }
        files.iter().map(|file| {
            let local = file.local.as_ref().ok_or(EnvironmentError::Unknown)?;
            local.state.shared.get().ok_or(EnvironmentError::Unknown)?.snapshot(local)
                .map_err(|errno| match errno {
                    12 => EnvironmentError::OutOfMemory,
                    16 => EnvironmentError::Busy,
                    _ => EnvironmentError::Exhausted,
                })
        }).collect()
    }
}

pub(crate) struct PendingFile {
    pub file: Arc<RegionFile>,
    pub update: LocalFileUpdate,
    pub modified: Option<iface_environment::FileTime>,
    writer: ObjectId,
    completed: bool,
}
impl PendingFile {
    pub fn new(
        file: Arc<RegionFile>,
        writer: ObjectId,
        update: LocalFileUpdate,
        modified: Option<iface_environment::FileTime>,
    ) -> Self {
        Self {
            file,
            writer,
            update,
            modified,
            completed: false,
        }
    }
    pub fn published(&mut self) {
        self.completed = true;
        self.file
            .local
            .as_ref()
            .unwrap()
            .published(&self.update.backing, self.update.eof);
        self.file
            .committed
            .store(self.update.eof, Ordering::Release);
    }
}
impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.completed {
            let local = self.file.local.as_ref().unwrap();
            local
                .api
                .cancel_local_eof(&local.env, local.id, &self.writer);
        }
    }
}
