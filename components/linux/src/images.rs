use super::*;
use alloc::collections::VecDeque;

pub(super) enum ImageError {
    Object(ObjectError),
    Environment(iface_environment::EnvironmentError),
    Elf(elf::Error),
    Call(CallError),
}

impl From<ObjectError> for ImageError {
    fn from(error: ObjectError) -> Self {
        Self::Object(error)
    }
}

impl From<iface_environment::EnvironmentError> for ImageError {
    fn from(error: iface_environment::EnvironmentError) -> Self {
        Self::Environment(error)
    }
}

impl From<CallError> for ImageError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

impl ImageError {
    pub(super) fn out_of_memory(&self) -> bool {
        matches!(self, Self::Object(ObjectError::OutOfMemory)
            | Self::Environment(iface_environment::EnvironmentError::OutOfMemory)
            | Self::Elf(elf::PAGE_ALLOCATION))
    }

    pub(super) fn errno(self, otherwise: i32) -> i32 {
        if self.out_of_memory() { 12 } else { otherwise }
    }

    fn elf_error(self, otherwise: elf::Error) -> elf::Error {
        if self.out_of_memory() { elf::PAGE_ALLOCATION } else { otherwise }
    }
}

impl From<ImageError> for CallError {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Object(error) => failed(error),
            ImageError::Environment(error) => failed(error),
            ImageError::Elf(error) => failed(error),
            ImageError::Call(error) => error,
        }
    }
}

// Eviction releases only the cache's pin. Mapped pages and running images own theirs.
pub(super) struct Cache<K, V>(ThreadLock<VecDeque<(K, V)>>);
impl<K: Eq, V: Clone> Cache<K, V> {
    pub fn new() -> Self {
        Self(ThreadLock::new(VecDeque::new()))
    }
    pub fn get(&self, key: &K) -> Option<V> {
        self.0.with(|entries| {
            entries
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        })
    }
    pub(super) fn discard(&self) {
        // Pins can run provider destructors. Release them after unlocking the cache.
        drop(self.0.with(core::mem::take));
    }

    pub fn insert(&self, key: K, value: V) {
        let old = self.0.with(|entries| {
            let replaced = if let Some(i) = entries.iter().position(|(k, _)| *k == key) {
                entries.remove(i)
            } else if entries.len() >= 32 {
                entries.pop_front()
            } else {
                None
            };
            entries.push_back((key, value));
            replaced
        });
        drop(old);
    }
}

impl<K> Cache<K, Arc<elf::Prepared>> {
    pub(super) fn discard_unmapped(&self) {
        let limit = self.0.with(|entries| entries.len());
        for _ in 0..limit {
            let removed = self.0.with(|entries| {
                let index = entries.iter().position(|(_, image)| Arc::strong_count(image) == 1 && !image.mapped())?;
                entries.remove(index)
            });
            if removed.is_none() {
                break;
            }
            drop(removed);
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileImage {
    source: VersionHandle,
    offset: u64,
    length: u64,
}

pub(super) enum ExecutablePrefix {
    Cached(ObjectVersion),
    Bytes(Option<FileImage>),
}

// A cold image can be tens of MiB. Let callers of one revision share its load.
// Disk I/O and ELF preparation may sleep, and loads of other revisions can proceed.
struct ImageCache<K, V> {
    ready: Cache<K, V>,
    loading: ThreadLock<Vec<(K, Arc<ServiceState<()>>)>>,
}

impl<K: Eq + Clone, V: Clone> ImageCache<K, V> {
    fn new() -> Self {
        Self { ready: Cache::new(), loading: ThreadLock::new(Vec::new()) }
    }

    fn get_or_load<E>(
        &self, key: &K, valid: impl Fn(&V) -> Result<bool, E>,
        load: impl FnOnce() -> Result<V, E>,
    ) -> Result<V, E> {
        let cached = || -> Result<Option<V>, E> {
            if let Some(value) = self.ready.get(key) && valid(&value)? {
                Ok(Some(value))
            } else {
                Ok(None)
            }
        };
        if let Some(value) = cached()? {
            return Ok(value);
        }
        let gate = self.loading.with(|pending| {
            if let Some((_, gate)) = pending.iter().find(|(k, _)| k == key) {
                return gate.clone();
            }
            let gate = Arc::new(ServiceState::new(()));
            pending.push((key.clone(), gate.clone()));
            gate
        });
        let result = gate.with(|_| {
            if let Some(value) = cached()? {
                return Ok(value);
            }
            let value = load()?;
            self.ready.insert(key.clone(), value.clone());
            Ok(value)
        });
        self.loading.with(|pending| {
            // The index and this caller own the last two pins after all waiters leave.
            if Arc::strong_count(&gate) == 2
                && let Some(i) = pending.iter().position(|(_, slot)| Arc::ptr_eq(slot, &gate))
            {
                pending.swap_remove(i);
            }
            drop(gate);
        });
        result
    }
}

pub(super) struct Images {
    reclaiming: ServiceState<()>,
    programs: ImageCache<ObjectVersion, Arc<elf::Prepared>>,
    paths: ImageCache<FileImage, ObjectVersion>,
    interpreters: ImageCache<(FileImage, u64), Arc<elf::Prepared>>,
}
impl Images {
    pub fn new() -> Self {
        Self {
            reclaiming: ServiceState::new(()),
            programs: ImageCache::new(),
            paths: ImageCache::new(),
            interpreters: ImageCache::new(),
        }
    }
}
/// Retry a demand fault once after releasing rebuildable file data.
pub(super) fn retry_page_allocation<T, E>(
    mut attempt: impl FnMut() -> Result<T, E>,
    exhausted: impl FnOnce(&E) -> bool,
    reclaim: impl FnOnce(),
) -> Result<T, E> {
    match attempt() {
        Err(error) if exhausted(&error) => {
            reclaim();
            attempt()
        }
        result => result,
    }
}

impl Linux {
    pub(super) fn reclaim_file_pages(&self) {
        // Concurrent faults must see the dropped pins before retrying. Live
        // mappings keep their own references and in-flight loads keep their gates.
        self.images.reclaiming.with(|_| {
            // Even if the Prepared wrapper is cache-only, a process may still
            // map its segment tables. Keep their identity for the next exec.
            self.images.programs.ready.discard_unmapped();
            self.images.interpreters.ready.discard_unmapped();
            // The bounded path index maps a file revision to its program ID.
            // Dropping it would reimport an executable which is already running.
            self.mapper.discard_file_caches();
            self.toolbox.discard_unused_pages();
        });
    }

    pub(super) fn import(&self, bytes: &[u8]) -> Result<ObjectVersion, CallError> {
        self.import_image(Cow::Borrowed(bytes)).map_err(CallError::from)
    }

    fn import_image(&self, bytes: Cow<'_, [u8]>) -> Result<ObjectVersion, ImageError> {
        let _span = self.profile.span("linux.profile.phase.elf.import");
        let prepared = self
            .profile
            .timed("linux.profile.phase.elf.validate", || {
                elf::Prepared::parse(&bytes, elf::PIE_BASE)
            })
            .map_err(ImageError::Elf)?;
        let hash = self
            .profile
            .timed("linux.profile.phase.elf.hash", || ContentHash(Sha256::digest(&bytes).into()));
        let stored = match bytes {
            Cow::Borrowed(data) => self.store.put_block(data),
            Cow::Owned(data) => self.store.put_owned_block(data),
        }?;
        if stored != hash {
            return Err(CallError::InvalidArguments.into());
        }
        let program = self
            .programs
            .register(Program {
                entry: Entry::Elf {
                    image: hash,
                    entry: prepared.entry,
                },
                interfaces: vec![],
                origin: None,
                previous: None,
            })?;
        self.images
            .programs.ready
            .insert(program.clone(), Arc::new(prepared));
        Ok(program)
    }

    pub(super) fn prepared(
        &self,
        program: &ObjectVersion,
    ) -> Result<Arc<elf::Prepared>, ObjectError> {
        let program_pin = self.objects.retain_version(program)?;
        let Entry::Elf { image, .. } = self.programs.read(program_pin.revision())?.entry else {
            return Err(ObjectError::InvalidData);
        };
        self.images.programs.get_or_load(program, |_| Ok(true), || {
            let parse = |bytes: &[u8]| {
                self.profile.timed("linux.profile.phase.elf.validate", || elf::Prepared::parse(bytes, elf::PIE_BASE))
                    .map(Arc::new).map_err(elf::object_error)
            };
            match self.store.shared_block(image) {
                Ok(block) => parse(&block),
                Err(ObjectError::Unsupported) => parse(&self.store.get_block(image)?),
                Err(error) => Err(error),
            }
        })
    }

    fn file_key(&self, env: &ObjectId, path: &str) -> Result<FileImage, ImageError> {
        let _span = self.profile.span("linux.profile.phase.file.resolve_image");
        let iface_environment::FileEntry::File(binding) =
            self.env.lookup_file(env, path)?
        else {
            return Err(CallError::UnknownInterface.into());
        };
        let Target::Region(region) = binding.target else {
            return Err(CallError::InvalidArguments.into());
        };
        self.region_key(&region)
    }
    fn region_key(&self, region: &iface_environment::Region) -> Result<FileImage, ImageError> {
        Ok(FileImage {
            source: self.mapper.read_source(&region.object)?,
            offset: region.offset,
            length: region.length,
        })
    }
    // A trial can still point into the boot pack, or have its own committed
    // pages after a write. Keep the resolved revision for the ELF load too.
    pub(super) fn executable_prefix(
        &self,
        region: &iface_environment::Region,
        dst: &mut [u8],
    ) -> Sys<ExecutablePrefix> {
        if dst.len() as u64 > region.length {
            return Err(5);
        }
        let key = match self.region_key(region) {
            Ok(key) => key,
            Err(error) if error.out_of_memory() => return Err(12),
            Err(_) => {
                // Some environments can supply a script by region reads alone.
                self.env.read_resolved_region(region, 0, dst)
                    .map_err(|error| ImageError::from(error).errno(5))?;
                return Ok(ExecutablePrefix::Bytes(None));
            }
        };
        // Only non-script images imported from these exact pinned bytes enter
        // the path cache. Path traversal and execute permissions were checked
        // for this invocation, including any private file view.
        if let Some(program) = self.images.paths.ready.get(&key)
            && self.program_exists(&program).map_err(|error| error.errno(8))?
        {
            return Ok(ExecutablePrefix::Cached(program));
        }
        let prefix = FileImage {
            length: dst.len() as u64,
            ..key.clone()
        };
        let bytes = self.image_bytes(&prefix).map_err(|error| error.errno(5))?;
        dst.copy_from_slice(&bytes);
        Ok(ExecutablePrefix::Bytes(Some(key)))
    }

    fn image_bytes(&self, key: &FileImage) -> Result<Cow<'_, [u8]>, ImageError> {
        let _span = self.profile.span("linux.profile.phase.file.image");
        let start = usize::try_from(key.offset).map_err(failed)?;
        let end = usize::try_from(
            key.offset
                .checked_add(key.length)
                .ok_or(CallError::InvalidArguments)?,
        )
        .map_err(failed)?;
        let revision = key.source.revision();
        let buffer = || {
            user_memory::zeroed_bytes(end - start).map_err(|_| ObjectError::OutOfMemory)
        };
        if revision.id.kind == toolbox::volume::KIND {
            let file = self
                .toolbox
                .volume
                .as_ref()
                .ok_or(CallError::UnknownInterface)?
                .file(&revision.id)?;
            if end > file.len {
                return Err(CallError::InvalidArguments.into());
            }
            let mut bytes = buffer()?;
            file.read(start, &mut bytes)?;
            return Ok(Cow::Owned(bytes));
        }
        if let Some(bytes) = self.toolbox.boot_bytes(revision) {
            return bytes
                .get(start..end)
                .map(Cow::Borrowed)
                .ok_or(ImageError::Call(CallError::InvalidArguments));
        }
        let pages = match revision.id.kind.as_str() {
            readonly::KIND => self.mapper.snapshot(&key.source),
            REGION => self.objects.region_pages(revision),
            _ => Err(ObjectError::Unsupported),
        };
        match pages {
            Ok(view) => {
                if end > view.len() {
                    return Err(CallError::InvalidArguments.into());
                }
                let mut bytes = buffer()?;
                view.read_range(start, &mut bytes)?;
                return Ok(Cow::Owned(bytes));
            }
            Err(ObjectError::Unsupported | ObjectError::NotFound) => {}
            Err(error) => return Err(error.into()),
        }
        let mut bytes = key.source.read()?.data.bytes;
        if start > end || end > bytes.len() {
            return Err(CallError::InvalidArguments.into());
        }
        bytes.truncate(end);
        bytes.drain(..start);
        Ok(Cow::Owned(bytes))
    }
    fn program_exists(&self, program: &ObjectVersion) -> Result<bool, ImageError> {
        match self.objects.retain_version(program) {
            Ok(_) => Ok(true),
            Err(ObjectError::NotFound) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn executable_image(&self, key: FileImage) -> Result<ObjectVersion, ImageError> {
        self.images.paths.get_or_load(
            &key,
            |program| self.program_exists(program),
            || self.import_image(self.image_bytes(&key)?),
        )
    }
    pub(super) fn interpreter(
        &self,
        env: &ObjectId,
        path: &str,
        bias: u64,
    ) -> Result<Arc<elf::Prepared>, elf::Error> {
        let key = (
            self.file_key(env, path)
                .map_err(|error| error.elf_error("interpreter missing from file view"))?,
            bias,
        );
        self.images.interpreters.get_or_load(&key, |_| Ok(true), || {
            let bytes = self.image_bytes(&key.0).map_err(|error| error.elf_error("interpreter read"))?;
            self.profile.timed("linux.profile.phase.interpreter.validate", || elf::Prepared::parse(&bytes, bias)).map(Arc::new)
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn page_retry_drops_cache_only_pins_and_respects_other_faults() {
        use iface_domain::Error;
        let cache = Cache::new();
        let active = Arc::new([19; 4096]);
        let closed = Arc::new([21; 4096]);
        let unused = Arc::downgrade(&closed);
        cache.insert(1, active.clone());
        cache.insert(2, closed);
        let limited = || if unused.upgrade().is_some() { Err(Error::Exhausted) } else { Ok(()) };
        let oom = |error: &Error| *error == Error::Exhausted;
        assert_eq!(retry_page_allocation(limited, oom, || cache.discard()), Ok(()));
        assert_eq!(active[4095], 19);
        assert!(cache.get(&2).is_none());

        let mut attempts = 0;
        let fail = || {
            attempts += 1;
            Err::<(), _>(Error::Exhausted)
        };
        assert_eq!(retry_page_allocation(fail, oom, || cache.discard()), Err(Error::Exhausted));
        assert_eq!(attempts, 2);
        assert_eq!(retry_page_allocation(|| Err::<(), _>(Error::Permission), oom,
            || panic!("permission failure must preserve caches")), Err(Error::Permission));
    }

    #[test]
    fn overlapping_loads_share_one_result_and_other_images_can_open() {
        let cache = ImageCache::<u64, Arc<u8>>::new();
        let (started, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        thread::scope(|scope| {
            let shared_cache = &cache;
            let first = scope.spawn(move || shared_cache.get_or_load(&1, |_| Ok(true), || {
                started.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok::<_, ()>(Arc::new(7))
            }));
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let same = scope.spawn(|| cache.get_or_load(&1, |_| Ok::<_, ()>(true), || panic!("duplicate load")));
            let other = cache.get_or_load(&2, |_| Ok(true), || Ok::<_, ()>(Arc::new(9))).unwrap();
            assert_eq!(*other, 9);
            release.send(()).unwrap();
            assert!(Arc::ptr_eq(&first.join().unwrap().unwrap(), &same.join().unwrap().unwrap()));
        });
        assert!(cache.loading.with(|gates| gates.is_empty()));
    }

    #[test]
    fn cold_image_errors_keep_allocation_distinct_from_invalid_programs() {
        let cache = ImageCache::<u64, u64>::new();
        let out = cache.get_or_load(&9, |_| Ok(true), || Err(ObjectError::OutOfMemory.into()));
        assert_eq!(out.map_err(|e: ImageError| e.errno(8)), Err(12));
        assert_eq!(cache.get_or_load(&9, |_| Ok(true), || Ok::<_, ()>(42)), Ok(42));
        assert_eq!(ImageError::Elf(elf::PAGE_ALLOCATION).errno(8), 12);
        assert_eq!(ImageError::from(ObjectError::OutOfMemory).errno(5), 12);
        assert_eq!(ImageError::from(ObjectError::Storage).errno(5), 5);
        let format = elf::Prepared::parse(b"not an ELF", elf::PIE_BASE).err().unwrap();
        assert_eq!(ImageError::Elf(format).errno(8), 8);
        assert_eq!(CallError::from(ImageError::Elf(format)), failed(format));
        let pin_error = iface_environment::EnvironmentError::OutOfMemory;
        assert!(matches!(mapping::Fault::from(ImageError::from(pin_error)), mapping::Fault::Exhausted));
        assert!(matches!(mapping::Fault::from(ImageError::from(ObjectError::Storage)), mapping::Fault::Invalid));
    }

    #[test]
    fn failed_and_expired_image_entries_can_be_loaded_again() {
        let cache = ImageCache::<u64, u64>::new();
        assert_eq!(cache.get_or_load(&1, |_| Ok(true), || Err("read")), Err("read"));
        assert_eq!(cache.get_or_load(&1, |_| Ok(true), || Ok::<_, &str>(7)), Ok(7));
        assert_eq!(cache.get_or_load(&1, |v| Ok(*v != 7), || Ok::<_, &str>(8)), Ok(8));
        assert!(cache.loading.with(|gates| gates.is_empty()));
    }
}
