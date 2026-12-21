//! A package may surrender closed files to the object store. Only the view
//! holds the batch alive. Readers and producers expire before publication.
use super::*;
use alloc::rc::{Rc, Weak as LocalWeak};
use wagent_native_core::{FileOutput, MAX_ARGS, NativeFile, Pages, PendingFiles, valid_path};

#[cfg(test)]
mod tests;

pub(super) struct Batch {
    #[cfg(feature = "native-observation")]
    observer: Option<wagent_native_core::Observation>,
    cli: Arc<CommandLine>,
    start: Start,
    writer: ObjectId,
    activity: ObjectId,
    stop: Arc<AtomicBool>,
    deadline: u64,
    files: BTreeMap<String, (u16, Region)>,
    used: bool,
    failed: bool,
}

struct Sink(LocalWeak<RefCell<Batch>>);
struct PrivateFile {
    #[cfg(feature = "native-observation")]
    observer: Option<wagent_native_core::Observation>,
    owner: LocalWeak<RefCell<Batch>>,
    path: String,
    revision: ObjectVersion,
    len: u64,
}

impl View<'_> {
    pub(super) fn output_limit(&self) -> Option<usize> {
        if self.signal.is_some()
            || self.cancelled()
            || !self.cli.s.workspaces.owns_view(self.start).ok()?
        {
            return None;
        }
        let limit = self
            .cli
            .s
            .env
            .local_directory(self.env(), "/")
            .ok()??
            .quota_bytes?;
        Some(limit.min(wagent_native_core::WORKSPACE_BYTES as u64) as usize)
    }

    pub(super) fn output_sink(&self) -> Option<Rc<dyn FileOutput>> {
        let mut slot = self.output.borrow_mut();
        if slot.is_none() {
            *slot = Some(Rc::new(RefCell::new(self.begin_output()?)));
        }
        Some(Rc::new(Sink(Rc::downgrade(slot.as_ref()?))))
    }

    pub(super) fn begin_output(&self) -> Option<Batch> {
        self.output_limit()?;
        Some(Batch {
            #[cfg(feature = "native-observation")]
            observer: self.observation(),
            cli: self.cli.this.upgrade()?,
            start: self.start.clone(),
            writer: self.group.job.clone(),
            activity: self.caller.activity.clone(),
            stop: self.interrupted.clone(),
            deadline: self.deadline,
            files: BTreeMap::new(),
            used: false,
            failed: false,
        })
    }

    pub(super) fn detach_output(&mut self) -> CmdResult<Option<Box<dyn PendingFiles>>> {
        let Some(owner) = self.output.get_mut().take() else {
            return Ok(None);
        };
        let batch = Rc::try_unwrap(owner)
            .map_err(|_| "output in use")?
            .into_inner();
        Ok(batch.used.then(|| Box::new(batch) as Box<dyn PendingFiles>))
    }
}

impl Batch {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cli.s.clock.now_ns() >= self.deadline
    }

    fn check(&self) -> CmdResult<()> {
        if self.failed {
            return Err("aborted file output".into());
        }
        if self.stopped()
            || !self
                .cli
                .s
                .activities
                .get_shared(&self.activity)
                .is_ok_and(|a| !matches!(a.state, State::Ended(_)))
        {
            return Err("cancelled".into());
        }
        if !self
            .cli
            .s
            .workspaces
            .owns_view(&self.start)
            .map_err(reason)?
        {
            return Err("not a private workspace".into());
        }
        Ok(())
    }

    fn insert(&mut self, path: &str, mode: u16, bytes: Vec<u8>) -> CmdResult<ObjectVersion> {
        #[cfg(feature = "native-observation")]
        let fingerprint = self
            .observer
            .as_ref()
            .map(|_| (bytes.len(), wagent_native_core::Observation::digest(&bytes)));
        let result = self.reserve(path, mode, bytes);
        #[cfg(feature = "native-observation")]
        if let (Some(log), Some((len, hash))) = (&self.observer, fingerprint) {
            log.record(
                "stage",
                json!({"path":path,"mode":mode,"bytes":len,"sha256":hash,
                "status":u8::from(result.is_err()),"error":result.as_ref().err(),
                "file":self.files.get(path).map(|(_,region)|observation::backing(region))}),
            );
        }
        result
    }

    fn reserve(&mut self, path: &str, mode: u16, bytes: Vec<u8>) -> CmdResult<ObjectVersion> {
        self.check()?;
        if !valid_path(path) || path == "/" || mode > 0o777 || self.files.contains_key(path) {
            return Err("invalid or duplicate output".into());
        }
        if bytes.len() > 2 * MAX_BYTES || self.files.len() >= MAX_ARGS {
            return Err("file output limit".into());
        }
        let length = bytes.len() as u64;
        self.cli
            .s
            .env
            .reserve_local_output(&self.start.environment, &self.writer, path, length)
            .map_err(reason)?;
        // Until the namespace transaction succeeds, the only reference to
        // this dedicated backing is in this batch. Drop also releases any
        // reservation made immediately before an allocation failure.
        let revision = self
            .cli
            .s
            .objects
            .create(
                "environment-region",
                ObjectData {
                    bytes,
                    references: Vec::new(),
                },
            )
            .map_err(reason)?;
        self.files.insert(
            path.into(),
            (
                mode,
                Region {
                    object: revision.id.clone(),
                    offset: 0,
                    length,
                },
            ),
        );
        Ok(revision)
    }

    fn withdraw(&mut self, path: &str) -> CmdResult<()> {
        self.check()?;
        let (_, file) = self.files.get(path).ok_or("unknown output")?;
        self.cli.s.objects.delete(&file.object).map_err(reason)?;
        self.files.remove(path);
        self.cli
            .s
            .env
            .cancel_local_outputs(&self.start.environment, &self.writer, Some(path));
        Ok(())
    }
}

impl FileOutput for Sink {
    fn stage(&self, path: &str, mode: u16, data: Vec<u8>) -> CmdResult<Rc<dyn Pages>> {
        let owner = self.0.upgrade().ok_or("file output expired")?;
        let mut batch = owner.borrow_mut();
        batch.used = true;
        let len = data.len() as u64;
        let revision = batch
            .insert(path, mode, data)
            .inspect_err(|_| batch.failed = true)?;
        Ok(Rc::new(PrivateFile {
            #[cfg(feature = "native-observation")]
            observer: batch.observer.clone(),
            owner: self.0.clone(),
            path: path.into(),
            revision,
            len,
        }))
    }

    fn discard(&self, path: &str) -> CmdResult<()> {
        let owner = self.0.upgrade().ok_or("file output expired")?;
        let mut batch = owner.borrow_mut();
        batch.used = true;
        let result = batch.withdraw(path).inspect_err(|_| batch.failed = true);
        #[cfg(feature = "native-observation")]
        if let Some(log) = &batch.observer {
            log.record(
                "discard",
                json!({"path":path,"status":u8::from(result.is_err())}),
            );
        }
        result
    }
}

impl Pages for PrivateFile {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> CmdResult<()> {
        let result = self.read_private(offset, dst);
        #[cfg(feature = "native-observation")]
        observation::read(self.observer.as_ref(), &self.path, offset, dst, &result);
        result
    }
}
impl PrivateFile {
    fn read_private(&self, offset: u64, dst: &mut [u8]) -> CmdResult<()> {
        let owner = self.owner.upgrade().ok_or("file output expired")?;
        let batch = owner.borrow();
        batch.check()?;
        let (mode, region) = batch.files.get(&self.path).ok_or("file withdrawn")?;
        if region.object != self.revision.id || mode & 0o400 == 0 {
            return Err("file inaccessible".into());
        }
        if offset
            .checked_add(dst.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err("read past logical end".into());
        }
        batch
            .cli
            .s
            .store
            .read_pages(&self.revision)
            .map_err(reason)?
            .pages
            .read_range(offset as usize, dst)
            .map_err(reason)
    }
}

impl PendingFiles for Batch {
    fn publish(mut self: Box<Self>, resident: BTreeMap<String, NativeFile>) -> CmdResult<()> {
        self.used = true;
        for (path, file) in resident {
            self.insert(&path, file.mode, file.data)?;
        }
        self.check()?;
        if !self.files.is_empty() {
            let publish = self
                .cli
                .s
                .env
                .publish_local_outputs(&self.start.environment, &self.writer, &self.files, &|| {
                    self.stopped()
                })
                .map_err(reason);
            #[cfg(feature = "native-observation")]
            if let Some(log) = &self.observer {
                for (path, (mode, region)) in &self.files {
                    log.record(
                        "publish",
                        json!({"path":path,"mode":mode,
                        "file":observation::backing(region),"status":u8::from(publish.is_err()),
                        "error":publish.as_ref().err()}),
                    );
                }
            }
            publish?;
            self.files.clear();
        }
        self.used = false;
        Ok(())
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if self.used {
            #[cfg(feature = "native-observation")]
            if let Some(log) = &self.observer {
                log.record("abort", json!({"remaining":self.files.len()}));
            }
            self.cli
                .s
                .env
                .cancel_local_outputs(&self.start.environment, &self.writer, None);
            for (_, region) in self.files.values() {
                let _ = self.cli.s.objects.delete(&region.object);
            }
        }
    }
}
