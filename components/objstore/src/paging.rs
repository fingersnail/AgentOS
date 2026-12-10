//! Read-only Agent working sets. The object store owns all versions and sealed
//! blocks; paging holds only the two mutable records needed by an activation.

use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use iface_measure::{Measurements, Record};
use iface_object::{
    AgentImage, AgentPaging, CommitProbe, CommitSpan, ObjectData, ObjectError, ObjectId,
    ObjectRecord, ObjectStore, ObjectVersion, Reference, SwapStore,
};
use iface_platform::{Clock, CpuId, Locked};

#[derive(Default)]
pub struct WorkingSet {
    // A sibling Agent may refer to the same context. Borrow a live immutable
    // revision in this shard without retaining its working set after page-out.
    recent_owner: Option<ObjectId>,
    images: BTreeMap<ObjectId, Resident>,
    cold: BTreeSet<ObjectId>,
}

struct Resident {
    image: Arc<AgentImage>,
    readers: Weak<AgentImage>,
    pins: Arc<ImagePins>,
    waiters: Vec<ImageWaiter>,
    bytes: usize,
    generation: iface_object::ImageGeneration,
}

// Even units count reader groups. The low bit arms a callback when an
// incompatible install finds a reader. Both operations use the same word so
// the last reader and the installer cannot miss each other.
#[derive(Default)]
struct ImagePins(AtomicUsize);

impl ImagePins {
    const GROUP: usize = 2;
    const PENDING: usize = 1;

    fn idle(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }

    fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire) & Self::PENDING != 0
    }

    fn defer_replacement(&self) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state != 0).then_some(state | Self::PENDING)
            })
            .is_ok()
    }
}

struct ImageWaiter {
    activity: ObjectId,
    wake: Arc<dyn Fn() + Send + Sync>,
}

fn wake_readers(waiters: Vec<ImageWaiter>) {
    for waiter in waiters {
        (waiter.wake)();
    }
}

pub struct Pager<L> {
    caches: Vec<Arc<L>>,
    counters: Vec<PagingCounters>,
    bytes: AtomicUsize,
    store: Arc<dyn ObjectStore>,
    swap: Option<Arc<dyn SwapStore>>,
    clock: Arc<dyn Clock>,
    measurements: Arc<dyn Measurements>,
}

use iface_object::PagingTotals;

// Counters belong to the measuring CPU. A hit must not take the working
// image's lock again solely to update telemetry.
#[derive(Default)]
#[repr(align(64))]
struct PagingCounters {
    loads: AtomicU64,
    load_ns: AtomicU64,
    hits: AtomicU64,
    evictions: AtomicU64,
    eviction_ns: AtomicU64,
}

impl<L: Locked<WorkingSet> + Send + Sync + 'static> Pager<L> {
    pub fn new(
        store: Arc<dyn ObjectStore>,
        clock: Arc<dyn Clock>,
        measurements: Arc<dyn Measurements>,
        lock: impl FnOnce(WorkingSet) -> L,
    ) -> Self {
        Self {
            caches: vec![Arc::new(lock(WorkingSet::default()))],
            counters: vec![PagingCounters::default()],
            bytes: AtomicUsize::new(0),
            store,
            swap: None,
            clock,
            measurements,
        }
    }

    pub fn with_swap_store(mut self, swap: Arc<dyn SwapStore>) -> Self {
        self.swap = Some(swap);
        self
    }

    /// Independent owners can check a resident image during another owner's
    /// disk transfer. Pins, replacement and eviction still share one owner lock.
    pub fn new_sharded(
        store: Arc<dyn ObjectStore>,
        clock: Arc<dyn Clock>,
        measurements: Arc<dyn Measurements>,
        shards: usize,
        mut lock: impl FnMut(WorkingSet) -> L,
    ) -> Self {
        let mut pager = Self::new(store, clock, measurements, &mut lock);
        pager
            .caches
            .extend((1..shards).map(|_| Arc::new(lock(WorkingSet::default()))));
        pager
            .counters
            .resize_with(shards.max(1), PagingCounters::default);
        pager
    }

    fn remove_swapped_resident(
        &self,
        shard: &L,
        agent: &ObjectId,
        image: &Arc<AgentImage>,
    ) -> Result<(usize, Vec<ImageWaiter>), ObjectError> {
        shard.with(|cache| {
            let Some(row) = cache.images.get(agent) else {
                return Ok((0, Vec::new()));
            };
            if row.pins.0.load(Ordering::Acquire) / ImagePins::GROUP != 1
                || row.readers.as_ptr() != Arc::as_ptr(image)
                || Arc::strong_count(image) != 1
            {
                return Err(ObjectError::Conflict);
            }
            let bytes = row.bytes;
            cache.cold.insert(agent.clone());
            let evicted = cache.images.remove(agent).expect("selected image");
            if cache.recent_owner.as_ref() == Some(agent) {
                cache.recent_owner = None;
            }
            self.bytes.fetch_sub(bytes, Ordering::Relaxed);
            Ok((bytes, evicted.waiters))
        })
    }

    fn cache(&self, agent: &ObjectId) -> &Arc<L> {
        let hash = (agent.random ^ (agent.random >> 64)) as usize;
        &self.caches[hash % self.caches.len()]
    }

    fn pin(shard: &Arc<L>, row: &mut Resident) -> Arc<AgentImage> {
        if let Some(view) = row.readers.upgrade() {
            return view;
        }
        let shard = shard.clone();
        let backing = row.image.clone();
        let pins = row.pins.clone();
        pins.0.fetch_add(ImagePins::GROUP, Ordering::Relaxed);
        let view = Arc::new(row.image.pinned(move || {
            if pins.0.fetch_sub(ImagePins::GROUP, Ordering::AcqRel)
                != (ImagePins::GROUP | ImagePins::PENDING)
            {
                return;
            }
            let waiters = shard.with(|cache| {
                // An eviction may have removed this revision and delivered its waiters.
                let row = cache.images.get_mut(&backing.agent.revision.id)?;
                if !Arc::ptr_eq(&row.pins, &pins) {
                    return None;
                }
                // A newer group can appear between the decrement and this lock.
                // Its last reader will collect the waiters if it is still live.
                pins.0
                    .compare_exchange(ImagePins::PENDING, 0, Ordering::AcqRel, Ordering::Acquire)
                    .ok()?;
                Some(core::mem::take(&mut row.waiters))
            });
            if let Some(waiters) = waiters {
                wake_readers(waiters);
            }
        }));
        row.readers = Arc::downgrade(&view);
        view
    }

    fn measure(&self, agent: &ObjectId, cpu: CpuId, kind: &'static str, start: u64) {
        let c = &self.counters[cpu as usize % self.counters.len()];
        let (count, duration) = match kind {
            "agent.page.in" => (&c.loads, Some(&c.load_ns)),
            "agent.page.out" => (&c.evictions, Some(&c.eviction_ns)),
            _ => (&c.hits, None),
        };
        count.fetch_add(1, Ordering::Relaxed);
        let enabled = self.measurements.enabled();
        if duration.is_none() && !enabled {
            return;
        }
        let now = self.clock.now_ns();
        let elapsed = now.saturating_sub(start);
        if let Some(duration) = duration {
            duration.update(Ordering::Relaxed, Ordering::Relaxed, |d| {
                d.saturating_add(elapsed)
            });
        }
        if !enabled {
            return;
        }
        self.measurements.record(Record {
            time_ns: now,
            cpu,
            kind: kind.into(),
            object: Some(agent.clone()),
            activity: None,
            cause: None,
            value: elapsed,
        });
    }
    fn totals(&self) -> PagingTotals {
        let mut all = PagingTotals::default();
        for c in &self.counters {
            all.loads += c.loads.load(Ordering::Relaxed);
            all.evictions += c.evictions.load(Ordering::Relaxed);
            all.hits += c.hits.load(Ordering::Relaxed);
            all.load_ns = all
                .load_ns
                .saturating_add(c.load_ns.load(Ordering::Relaxed));
            all.eviction_ns = all
                .eviction_ns
                .saturating_add(c.eviction_ns.load(Ordering::Relaxed));
        }
        all
    }

    fn revision_error(&self, error: ObjectError, revision: &ObjectVersion) -> ObjectError {
        if error == ObjectError::NotFound
            && self
                .store
                .latest_version(&revision.id)
                .is_ok_and(|current| current != revision.version)
        {
            ObjectError::Conflict
        } else {
            error
        }
    }

    fn current_record<'a>(
        &self,
        id: &ObjectId,
        cached: Option<&'a ObjectRecord>,
        locate_phase: &'static str,
        read_phase: &'static str,
    ) -> Result<(Cow<'a, ObjectRecord>, Option<iface_object::VersionHandle>), ObjectError> {
        let probe = self.store.commit_probe();
        let locate = CommitSpan::new(probe, locate_phase, 1);
        let known = if let Some(record) = cached {
            let latest = self.store.latest_version(id)?;
            if record.revision.version == latest {
                return Ok((Cow::Borrowed(record), None));
            }
            Some(ObjectVersion {
                id: id.clone(),
                version: latest,
            })
        } else {
            None
        };
        drop(locate);
        let _load = CommitSpan::new(probe, read_phase, 1);
        let (record, pin) = match known {
            Some(revision) => self
                .store
                .read_for_paging_pinned(&revision)
                .map_err(|error| self.revision_error(error, &revision))?,
            None => self.store.read_latest_for_paging_pinned(id)?,
        };
        Ok((Cow::Owned(record), Some(pin)))
    }

    fn load(
        &self,
        agent: &ObjectId,
        cpu: CpuId,
        resolve: &dyn Fn(&ObjectData) -> Result<ObjectId, ObjectError>,
    ) -> Result<Arc<AgentImage>, ObjectError> {
        let start = self.clock.now_ns();
        let probe = self.store.commit_probe();
        let shard = CommitSpan::new(probe, "shard_wait", 1);
        let partition = self.cache(agent);
        let (cached, swapped) = partition.with(|cache| {
            drop(shard);
            match cache.images.get_mut(agent) {
                Some(e) => (
                    Some((Self::pin(partition, e), e.generation.clone())),
                    false,
                ),
                None => (None, cache.cold.contains(agent)),
            }
        });
        if swapped && let Some(swap) = &self.swap {
            let image = swap.read_image(agent)?.ok_or(ObjectError::NotFound)?;
            let context = resolve(&image.agent.data).ok();
            let current = context.as_ref() == Some(&image.context.revision.id)
                && self.store.latest_version(&image.agent.revision.id).ok()
                    == Some(image.agent.revision.version)
                && self.store.latest_version(&image.context.revision.id).ok()
                    == Some(image.context.revision.version);
            if current {
                self.store.restore_page_in_image(&image)?;
                let image = self.install_image(
                    agent,
                    cpu,
                    start,
                    Arc::new(image.with_blocks(Vec::new())),
                )?;
                swap.remove_image(agent)?;
                return Ok(image);
            }
            drop(image);
            swap.remove_image(agent)?;
        }
        let validated = cached.as_ref().filter(|(_, generation)| generation.is_current());
        let (record, agent_pin) = match validated {
            Some((image, ..)) => (Cow::Borrowed(&image.agent), None),
            None => self.current_record(
                agent,
                cached.as_ref().map(|(i, ..)| &i.agent),
                "locate_agent",
                "read_agent",
            )?,
        };
        let mut read_pins = Vec::new();
        if let Some(pin) = agent_pin {
            read_pins.push(pin);
        }
        let decode = CommitSpan::new(probe, "decode_context_ref", 1);
        let context = resolve(&record.data)?;
        drop(decode);
        if let Some((image, generation)) = validated
            && image.context.revision.id == context
            && generation.is_current()
        {
            self.measure(agent, cpu, "agent.page.hit", start);
            return Ok(image.clone());
        }
        let old_context = cached
            .as_ref()
            .map(|(i, ..)| &i.context)
            .filter(|r| r.revision.id == context);
        // Copy only the matching record. A slow read for this Agent must not
        // prevent another CPU from evicting an unrelated working image.
        let sibling = if cached.is_none() {
            self.cache(agent)
                .with(|cache| {
                    let row = cache.images.get(cache.recent_owner.as_ref()?)?;
                    (row.generation.is_current() && row.image.context.revision.id == context)
                        .then(|| row.image.clone())
                })
                .map(|image| image.context.clone())
        } else {
            None
        };
        let (context_record, context_pin) = match sibling {
            Some(record) => (Cow::Owned(record), None),
            None => self.current_record(&context, old_context, "locate_context", "read_context")?,
        };
        if let Some(pin) = context_pin {
            read_pins.push(pin);
        }
        let candidate = if let Some((image, _)) = &cached
            && image.agent.revision == record.revision
            && image.context.revision == context_record.revision
        {
            image.clone()
        } else {
            Arc::new(AgentImage::new(
                record.into_owned(),
                context_record.into_owned(),
            ))
        };
        let candidate = if read_pins.is_empty() {
            candidate
        } else {
            Arc::new(candidate.with_version_leases(read_pins))
        };
        drop(cached);
        self.install_image(agent, cpu, start, candidate)
    }

    fn install_image(
        &self,
        agent: &ObjectId,
        cpu: CpuId,
        start: u64,
        candidate: Arc<AgentImage>,
    ) -> Result<Arc<AgentImage>, ObjectError> {
        let probe = self.store.commit_probe();
        let version = candidate.agent.revision.version;
        let generation = self.store.paging_generation(&candidate).ok_or(ObjectError::Conflict)?;
        let shard = self.cache(agent);
        // A resident entry already owns both store leases. Only a miss needs
        // fresh leases; another installer can still win while we acquire them.
        let hit = shard.with(|cache| {
            let existing = cache.images.get_mut(agent)?;
            if existing.image.agent.revision != candidate.agent.revision
                || existing.image.context.revision != candidate.context.revision
            {
                return None;
            }
            if !generation.is_current() {
                return None;
            }
            existing.generation = generation.clone();
            Some(Self::pin(shard, existing))
        });
        if let Some(image) = hit {
            self.measure(agent, cpu, "agent.page.hit", start);
            return Ok(image);
        }
        let candidate = Arc::new(self.store.pin_paging_image(&candidate).map_err(|error| {
            self.revision_error(
                self.revision_error(error, &candidate.agent.revision),
                &candidate.context.revision,
            )
        })?);
        let install = CommitSpan::new(probe, "install_image", 1);
        let (image, kind) = shard.with(|cache| {
            if !generation.is_current() {
                return Err(ObjectError::Conflict);
            }
            if let Some(existing) = cache.images.get_mut(agent) {
                if existing.image.agent.revision == candidate.agent.revision
                    && existing.image.context.revision == candidate.context.revision
                {
                    existing.generation = generation;
                    return Ok((Self::pin(shard, existing), "agent.page.hit"));
                }
                if existing.image.agent.revision.version > version
                    || (existing.image.context.revision.id == candidate.context.revision.id
                        && existing.image.context.revision.version
                            > candidate.context.revision.version)
                {
                    return Err(ObjectError::Conflict);
                }
                if existing.pins.defer_replacement() {
                    return Err(ObjectError::Conflict);
                }
            }
            let bytes = image_bytes(&candidate);
            let mut resident = Resident {
                image: candidate,
                readers: Weak::new(),
                pins: Arc::new(ImagePins::default()),
                waiters: Vec::new(),
                bytes,
                generation,
            };
            let view = Self::pin(shard, &mut resident);
            cache.recent_owner = Some(agent.clone());
            cache.cold.remove(agent);
            let old = cache
                .images
                .insert(agent.clone(), resident)
                .map_or(0, |e| e.bytes);
            if bytes >= old {
                self.bytes.fetch_add(bytes - old, Ordering::Relaxed);
            } else {
                self.bytes.fetch_sub(old - bytes, Ordering::Relaxed);
            }
            Ok((view, "agent.page.in"))
        })?;
        drop(install);
        if kind == "agent.page.in"
            && let Some(probe) = probe
        {
            probe.record("cold_page", start, 1);
        }
        self.measure(agent, cpu, kind, start);
        Ok(image)
    }
}

impl<L: Locked<WorkingSet> + Send + Sync + 'static> AgentPaging for Pager<L> {
    fn park_identity(&self, agent: &ObjectId) -> Result<usize, ObjectError> {
        if self.swap.is_none() {
            return Ok(0);
        }
        self.store.park_versions(agent)
    }

    fn try_with_resident(
        &self,
        owner: &ObjectId,
        visit: &mut dyn FnMut(&AgentImage) -> bool,
    ) -> bool {
        self.cache(owner)
            .try_with(|cache| {
                let Some(row) = cache.images.get(owner) else {
                    return false;
                };
                if row.pins.pending() || !row.generation.is_current() {
                    return false;
                }
                visit(&row.image)
            })
            .unwrap_or(false)
    }

    fn wait_for_image(
        &self,
        agent: &ObjectId,
        activity: &ObjectId,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<bool, ObjectError> {
        Ok(self.cache(agent).with(|cache| {
            let Some(row) = cache.images.get_mut(agent) else {
                return false;
            };
            // Registration and the last unpin use the same lock. A validation
            // race without a pinned obsolete revision needs a fresh read.
            if !row.pins.pending() {
                return false;
            }
            if let Some(entry) = row.waiters.iter_mut().find(|w| &w.activity == activity) {
                entry.wake = wake;
            } else {
                row.waiters.push(ImageWaiter {
                    activity: activity.clone(),
                    wake,
                });
            }
            true
        }))
    }

    fn resident_image(
        &self,
        owner: &ObjectId,
        cpu: CpuId,
        context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<Arc<AgentImage>> {
        let start = self.measurements.enabled().then(|| self.clock.now_ns());
        let shard = self.cache(owner);
        let (image, generation) = shard.with(|cache| {
            let row = cache.images.get_mut(owner)?;
            if row.pins.pending() {
                return None;
            }
            Some((Self::pin(shard, row), row.generation.clone()))
        })?;
        if context(&image.agent.data).ok() != Some(&image.context.revision.id)
            || !generation.is_current()
        {
            return None;
        }
        if let Some(start) = start {
            self.measure(owner, cpu, "agent.page.hit", start);
        } else {
            self.counters[cpu as usize % self.counters.len()]
                .hits
                .fetch_add(1, Ordering::Relaxed);
        }
        Some(image)
    }

    fn page_in_cached(
        &self,
        owner: &ObjectId,
        cpu: CpuId,
        context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<Arc<AgentImage>> {
        if let Some(image) = self.resident_image(owner, cpu, context) {
            return Some(image);
        }
        let start = self.clock.now_ns();
        if self.cache(owner).with(|cache| cache.cold.contains(owner)) {
            return None;
        }
        let image = self.store.cached_paging_image(owner, context)?;
        self.install_image(owner, cpu, start, Arc::new(image))
            .ok()
    }

    fn paging_probe(&self) -> Option<&dyn CommitProbe> {
        self.store.commit_probe()
    }

    fn page_in(
        &self,
        agent: &ObjectId,
        context: &ObjectId,
        cpu: CpuId,
    ) -> Result<Arc<AgentImage>, ObjectError> {
        self.load(agent, cpu, &|_| Ok(context.clone()))
    }

    fn page_in_resolved(
        &self,
        agent: &ObjectId,
        cpu: CpuId,
        resolve: &dyn Fn(&ObjectData) -> Result<ObjectId, ObjectError>,
    ) -> Result<Arc<AgentImage>, ObjectError> {
        self.load(agent, cpu, resolve)
    }

    fn page_in_batch(
        &self,
        owners: &[ObjectId],
        cpu: CpuId,
        resolve: &dyn Fn(&ObjectData) -> Result<ObjectId, ObjectError>,
        installed: &mut dyn FnMut(&ObjectId, Arc<AgentImage>),
    ) -> Result<(), ObjectError> {
        for group in owners.chunks(8) {
            let start = self.clock.now_ns();
            let mut regular = Vec::new();
            // Owners may have different references to the same immutable body.
            // Fetch it once per delivery batch, restoring each owner's own row.
            for owner in group {
                let swapped = self.cache(owner).with(|s| s.cold.contains(owner));
                if swapped {
                    if let Some(swap) = &self.swap {
                        {
                            let image = swap.read_image(owner)?.ok_or(ObjectError::NotFound)?;
                            let context_id = resolve(&image.agent.data).ok();
                            let current = context_id.as_ref() == Some(&image.context.revision.id)
                                && self.store.latest_version(&image.agent.revision.id).ok()
                                    == Some(image.agent.revision.version)
                                && self.store.latest_version(&image.context.revision.id).ok()
                                    == Some(image.context.revision.version);
                            if current {
                                self.store.restore_page_in_image(&image)?;
                                let image = self.install_image(
                                    owner,
                                    cpu,
                                    start,
                                    Arc::new(image.with_blocks(Vec::new())),
                                )?;
                                swap.remove_image(owner)?;
                                installed(owner, image);
                                continue;
                            }
                        }
                        swap.remove_image(owner)?;
                    }
                    regular.push(owner.clone());
                    continue;
                }
                regular.push(owner.clone());
            }
            if regular.is_empty() {
                continue;
            }
            let agents = self.store.read_paging_batch(&regular)?;
            let ids = agents
                .iter()
                .map(|a| resolve(&a.data))
                .collect::<Result<Vec<_>, _>>()?;
            let contexts = self.store.read_paging_batch(&ids)?;
            for (agent, context) in agents.into_iter().zip(contexts) {
                let owner = agent.revision.id.clone();
                let image = self.install_image(
                    &owner,
                    cpu,
                    start,
                    Arc::new(AgentImage::new(agent, context)),
                )?;
                installed(&owner, image);
            }
        }
        Ok(())
    }

    fn page_out(&self, agent: &ObjectId, cpu: CpuId) -> Result<(), ObjectError> {
        self.page_out_bytes(agent, cpu).map(drop)
    }

    fn page_out_bytes(&self, agent: &ObjectId, cpu: CpuId) -> Result<usize, ObjectError> {
        let Some(swap) = self.swap.as_ref() else {
            // Without a block device, keep the working image resident.
            return Ok(0);
        };
        let start = self.clock.now_ns();
        let shard = self.cache(agent);
        let selected = shard.with(|cache| {
            let Some(row) = cache.images.get_mut(agent) else {
                return Ok(None);
            };
            if !row.pins.idle() {
                return Err(ObjectError::Conflict);
            }
            Ok(Some(Self::pin(shard, row)))
        })?;
        let Some(image) = selected else {
            return Ok(0);
        };
        let swap_image = self.store.prepare_page_out_image(&image)?;
        if let Err(error) = swap.write_image(&swap_image) {
            return Err(error);
        }
        if let Err(error) = self.store.page_out_image(&image) {
            swap.remove_image(agent)?;
            return Err(error);
        }
        let result = self.remove_swapped_resident(shard, agent, &image);
        let (bytes, waiters) = match result {
            Ok(result) => result,
            Err(error) => {
                let restore = self.store.restore_page_in_image(&image);
                let remove = swap.remove_image(agent);
                restore?;
                remove?;
                return Err(error);
            }
        };
        drop(image);
        wake_readers(waiters);
        let store_released = self.store.collect_evicted_blocks(&swap_image);
        if bytes != 0 {
            self.measure(agent, cpu, "agent.page.out", start);
        }
        Ok(bytes.saturating_add(store_released))
    }

    fn page_out_batch(&self, agents: &[ObjectId], cpu: CpuId) -> Vec<Result<usize, ObjectError>> {
        let mut results: Vec<Option<Result<usize, ObjectError>>> =
            (0..agents.len()).map(|_| None).collect();
        let Some(swap) = self.swap.as_ref() else {
            return (0..agents.len()).map(|_| Ok(0)).collect();
        };
        let started = self.clock.now_ns();
        let mut selected = Vec::with_capacity(agents.len());
        for (index, agent) in agents.iter().enumerate() {
            let shard = self.cache(agent);
            let selection = shard.with(|cache| {
                let Some(row) = cache.images.get_mut(agent) else {
                    return Ok(None);
                };
                if !row.pins.idle() {
                    return Err(ObjectError::Conflict);
                }
                Ok(Some(Self::pin(shard, row)))
            });
            match selection {
                Ok(Some(image)) => selected.push((index, image)),
                Ok(None) => results[index] = Some(Ok(0)),
                Err(error) => results[index] = Some(Err(error)),
            }
        }
        if selected.is_empty() {
            return results
                .into_iter()
                .map(|result| result.unwrap_or(Ok(0)))
                .collect();
        }

        let mut outbound = Vec::with_capacity(selected.len());
        for (index, image) in selected {
            match self.store.prepare_page_out_image(&image) {
                Ok(swapped) => outbound.push((index, image, swapped)),
                Err(error) => results[index] = Some(Err(error)),
            }
        }
        if outbound.is_empty() {
            return results
                .into_iter()
                .map(|result| result.unwrap_or(Ok(0)))
                .collect();
        }
        let images: Vec<&AgentImage> = outbound.iter().map(|(_, _, image)| image).collect();
        let sizes = match swap.write_images(&images) {
            Ok(sizes) if sizes.len() == outbound.len() => sizes,
            Ok(_) => {
                for (index, _image, _) in &outbound {
                    let _ = swap.remove_image(&agents[*index]);
                    results[*index] = Some(Err(ObjectError::InvalidData));
                }
                return results
                    .into_iter()
                    .map(|result| result.unwrap_or(Ok(0)))
                    .collect();
            }
            Err(error) => {
                for (index, _, _) in &outbound {
                    let _ = swap.remove_image(&agents[*index]);
                    results[*index] = Some(Err(error));
                }
                return results
                    .into_iter()
                    .map(|result| result.unwrap_or(Ok(0)))
                    .collect();
            }
        };

        for ((index, image, swap_image), _) in outbound.into_iter().zip(sizes) {
            let agent = &agents[index];
            if let Err(error) = self.store.page_out_image(&image) {
                let _ = swap.remove_image(agent);
                results[index] = Some(Err(error));
                continue;
            }
            let shard = self.cache(agent);
            let result = self.remove_swapped_resident(shard, agent, &image);
            match result {
                Ok((bytes, waiters)) => {
                    drop(image);
                    wake_readers(waiters);
                    let store_released = self.store.collect_evicted_blocks(&swap_image);
                    if bytes != 0 {
                        self.measure(agent, cpu, "agent.page.out", started);
                    }
                    results[index] = Some(Ok(bytes.saturating_add(store_released)));
                }
                Err(error) => {
                    if let Err(restore_error) = self.store.restore_page_in_image(&image) {
                        let _ = swap.remove_image(agent);
                        results[index] = Some(Err(restore_error));
                        continue;
                    }
                    let error = swap.remove_image(agent).err().unwrap_or(error);
                    results[index] = Some(Err(error));
                }
            }
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or(Ok(0)))
            .collect()
    }

    fn discard(&self, agent: &ObjectId, _cpu: CpuId) -> Result<(), ObjectError> {
        if let Some(swap) = &self.swap {
            swap.remove_image(agent)?;
        }
        self.cache(agent).with(|cache| {
            if cache.images.get(agent).is_some_and(|e| !e.pins.idle()) {
                return Err(ObjectError::Conflict);
            }
            if let Some(image) = cache.images.remove(agent) {
                self.bytes.fetch_sub(image.bytes, Ordering::Relaxed);
            }
            cache.cold.remove(agent);
            if cache.recent_owner.as_ref() == Some(agent) {
                cache.recent_owner = None;
            }
            Ok(())
        })
    }

    fn resident_bytes(&self, agent: &ObjectId) -> usize {
        self.cache(agent)
            .with(|cache| cache.images.get(agent).map_or(0, |e| e.bytes))
    }
    fn paging_totals(&self) -> Option<PagingTotals> {
        Some(self.totals())
    }

    fn total_resident_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    fn cold_metadata_bytes(&self, agent: &ObjectId) -> usize {
        self.cache(agent).with(|s| {
            s.cold
                .get(agent)
                .map_or(0, |key| size_of::<ObjectId>() + key.kind.capacity())
        })
    }
}

fn image_bytes(image: &AgentImage) -> usize {
    fn payload(record: &ObjectRecord) -> usize {
        record.revision.id.kind.capacity()
            + record.data.bytes.capacity()
            + record.data.references.capacity() * size_of::<Reference>()
            + record
                .data
                .references
                .iter()
                .map(|r| r.target.kind.capacity())
                .sum::<usize>()
    }
    size_of::<AgentImage>()
        + size_of::<iface_object::AgentImageRecords>()
        + size_of::<ImagePins>()
        + 6 * size_of::<usize>()
        + payload(&image.agent)
        + payload(&image.context)
}
