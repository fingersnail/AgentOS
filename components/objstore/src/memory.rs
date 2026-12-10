//! Volatile object versions used by the running system. The block device is
//! reserved for the pager's swap area; this store has no mount or recovery path.
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use agent_base::sync::ThreadLock;
use iface_object::ResidentBlock;
use iface_object::{
    AgentImage, AtomicWrites, CommitProbe, ContentHash, ImmutableRegionBytes, ObjectData,
    ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion, PAGE_SIZE, PageInHandler, PageRecord,
    PageReplacement, RegionPage, RegionPages, StoreKindUsage, StoreUsage, Version, VersionHandle,
    WeakRegionPages,
};
use iface_platform::Locked;

mod archived;
use archived::{ParkedRecord, RecentIdentity, RowFault};
mod histories;
use histories::{Histories, Mask};
mod reclamation;
use reclamation::{DeletedHistory, Release, Releases, Retirement};

#[derive(Clone, Copy)]
enum RowScope {
    Versions,
    // Collection also inspects deleted versions and roots from earlier writes.
    Collection,
}

#[doc(hidden)]
#[derive(Default)]
pub struct MemoryState {
    histories: Histories,
    blocks: BTreeMap<ContentHash, Arc<ResidentBlock>>,
    links: BTreeMap<ContentHash, Arc<[ContentHash]>>,
    release_edges: Option<(Arc<[ContentHash]>, usize)>,
    // A payload has one logical place in the graph whether resident or on swap.
    // Extents are shared across owners by content hash and freed on fault or collection.
    block_swap: Option<Arc<dyn crate::BlockSwap>>,
    #[cfg(test)]
    blocks_only: bool,
    // Identical immutable identity descriptions can reuse one durable record;
    // the weak hint owns neither a disk extent nor an object version.
    recent_identity: Option<RecentIdentity>,
    // Weak entries let independent file revisions share their immutable bytes
    // without keeping deleted or evicted versions resident.
    recent_regions: VecDeque<(usize, ContentHash, Weak<SharedData>)>,
    extents: BTreeMap<ContentHash, Arc<dyn crate::SwapBlock>>,
    cold_blocks: BTreeMap<ContentHash, BTreeSet<ObjectVersion>>,
    permanent_blocks: BTreeSet<ContentHash>,
    active_blocks: BTreeMap<ContentHash, usize>,
    // Only hashes whose last reference may have disappeared need inspection.
    candidates: BTreeSet<ContentHash>,
    // Zero-reference candidates created by a last pin, separate from staged
    // unrooted blocks which only an explicit collection or commit may collect.
    released: BTreeSet<ContentHash>,
    // Number of references from current resident agent revisions. On eviction
    // the paging owner's own references are subtracted before retaining a context.
    resident_references: BTreeMap<ObjectId, usize>,
    root_counts: BTreeMap<ContentHash, usize>,
    releases: Arc<Releases>,
    page_in_handler: Option<PageInHandler>,
    faulting_owners: BTreeSet<ObjectId>,
    gc_enabled: bool,
}

impl MemoryState {
    fn has_block(&self, hash: &ContentHash) -> bool {
        self.blocks.contains_key(hash) || self.extents.contains_key(hash)
    }
}

#[derive(Default)]
struct MemoryHistory {
    versions: Vec<MemoryVersionRow>,
    next_version: Version,
    deleted: bool,
    generation: RowGeneration,
}

#[derive(Default)]
struct RowGeneration(Option<Arc<AtomicBool>>);

impl RowGeneration {
    fn capture(&mut self) -> Arc<AtomicBool> {
        self.0
            .get_or_insert_with(|| Arc::new(AtomicBool::new(true)))
            .clone()
    }

    fn invalidate(&mut self) {
        if let Some(old) = self.0.take() {
            old.store(false, Ordering::Release);
        }
    }
}

impl Drop for RowGeneration {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl MemoryHistory {
    fn resident_head(&self) -> Option<&Arc<MemoryVersion>> {
        let row = self.versions.last()?;
        if self.deleted || row.cold.is_some() {
            return None;
        }
        row.resident.as_ref()
    }

    fn row(&self, version: Option<Version>) -> Option<&MemoryVersionRow> {
        match version {
            None => self.versions.last(),
            Some(v) if v == self.next_version => self.versions.last(),
            Some(v) => self
                .versions
                .binary_search_by_key(&v, |row| row.version)
                .ok()
                .map(|i| &self.versions[i]),
        }
    }
}

struct MemoryVersionRow {
    version: Version,
    data: Weak<MemoryVersion>,
    // The store strongly retains only its newest two revisions when GC is
    // enabled. Older rows survive while a VersionHandle owns their payload.
    resident: Option<Arc<MemoryVersion>>,
    cold: Option<Box<ColdVersion>>,
    parked: Option<ParkedRecord>,
}

// Only paged versions need backing owners and the block closure. A shared
// context can still have both a resident handle and cold owners.
#[derive(Default)]
struct ColdVersion {
    owners: Vec<ObjectId>,
    blocks: Vec<ContentHash>,
    direct: Option<Vec<ContentHash>>,
}

impl MemoryVersionRow {
    fn restore_resident(
        &mut self,
        record: &ObjectRecord,
        gc: bool,
        root_counts: &mut BTreeMap<ContentHash, usize>,
    ) {
        if self.resident.is_some() {
            return;
        }
        let cold = self.cold.as_ref().expect("restoring a cold revision");
        let value = self.data.upgrade().unwrap_or_else(|| {
            Arc::new(MemoryVersion {
                retirement: Default::default(),
                payload: MemoryPayload::Bytes(record.data.clone()),
                reclaimable_blocks: cold.direct.as_ref().unwrap_or(&cold.blocks).clone(),
            })
        });
        if gc {
            for hash in &value.reclaimable_blocks {
                *root_counts.entry(*hash).or_default() += 1;
            }
        }
        self.data = Arc::downgrade(&value);
        self.resident = Some(value);
    }

    fn cold_owners(&self) -> &[ObjectId] {
        self.cold
            .as_ref()
            .map_or(&[], |cold| cold.owners.as_slice())
    }
}

struct MemoryVersion {
    retirement: once_cell::race::OnceBox<Retirement>,
    payload: MemoryPayload,
    reclaimable_blocks: Vec<ContentHash>,
}

enum MemoryPayload {
    Bytes(ObjectData),
    SharedBytes(Arc<SharedData>),
    Immutable {
        source: Arc<dyn ImmutableRegionBytes>,
        references: ImmutableReferences,
    },
    Pages(PageRecord),
}

struct SharedData {
    body: ObjectData,
    pages: ThreadLock<Option<WeakRegionPages>>,
}

impl SharedData {
    fn new(body: ObjectData) -> Self {
        Self { body, pages: ThreadLock::new(None) }
    }

    fn read_pages(&self) -> Result<RegionPages, ObjectError> {
        // Serialize first faults on this immutable body only. File identities
        // and version histories remain independent; the last mapping frees the pages.
        self.pages.with(|hint| {
            if let Some(pages) = hint.as_ref().and_then(WeakRegionPages::upgrade) {
                return Ok(pages);
            }
            let pages = RegionPages::try_from_bytes(&self.body.bytes)?;
            *hint = Some(pages.downgrade());
            Ok(pages)
        })
    }
}

enum ImmutableReferences {
    Owned(Vec<iface_object::Reference>),
    Shared(Arc<Vec<iface_object::Reference>>),
}

impl core::ops::Deref for ImmutableReferences {
    type Target = Vec<iface_object::Reference>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(links) => links,
            Self::Shared(links) => links,
        }
    }
}

impl MemoryPayload {
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(data) => Some(&data.bytes),
            Self::SharedBytes(shared) => Some(&shared.body.bytes),
            Self::Immutable { source, .. } => Some(source.as_bytes()),
            Self::Pages(_) => None,
        }
    }
}

type ReferenceParts<'a> = [&'a [iface_object::Reference]; 2];
const NO_REFERENCES: ReferenceParts<'static> = [&[], &[]];

impl MemoryVersion {
    fn reference_parts(&self) -> ReferenceParts<'_> {
        match &self.payload {
            MemoryPayload::Bytes(data) => [&[], &data.references],
            MemoryPayload::SharedBytes(shared) => [&[], &shared.body.references],
            MemoryPayload::Immutable { source, references } => [source.reference_prefix(), references],
            MemoryPayload::Pages(record) => [&[], &record.references],
        }
    }

    fn try_to_data(&self) -> Result<ObjectData, ObjectError> {
        if let Some(bytes) = self.payload.bytes() {
            let [prefix, suffix] = self.reference_parts();
            return ObjectData::try_copy_parts(bytes, prefix, suffix);
        }
        let MemoryPayload::Pages(record) = &self.payload else {
            return Err(ObjectError::InvalidData);
        };
        let mut bytes = Vec::new();
        let size = record.pages.len();
        bytes.try_reserve_exact(size).map_err(|_| ObjectError::OutOfMemory)?;
        bytes.resize(size, 0);
        record.pages.read_range(0, &mut bytes)?;
        Ok(ObjectData { bytes, references: ObjectData::try_copy_references(&record.references)? })
    }

    fn page_record(&self) -> Result<PageRecord, ObjectError> {
        let pages = match &self.payload {
            MemoryPayload::Bytes(data) => RegionPages::try_from_bytes(&data.bytes)?,
            MemoryPayload::SharedBytes(shared) => shared.read_pages()?,
            MemoryPayload::Immutable { source, .. } => RegionPages::try_from_bytes(source.as_bytes())?,
            MemoryPayload::Pages(record) => return record.try_clone(),
        };
        let [prefix, suffix] = self.reference_parts();
        Ok(PageRecord { pages, references: ObjectData::try_copy_reference_parts(prefix, suffix)? })
    }

    fn store_bytes(&self, seen_pages: &mut BTreeSet<usize>) -> usize {
        fn reference_bytes(references: &[iface_object::Reference], capacity: usize) -> usize {
            capacity
                .saturating_mul(core::mem::size_of::<iface_object::Reference>())
                .saturating_add(
                    references
                        .iter()
                        .map(|reference| reference.target.kind.capacity())
                        .fold(0usize, usize::saturating_add),
                )
        }

        let roots = self
            .reclaimable_blocks
            .capacity()
            .saturating_mul(core::mem::size_of::<ContentHash>());
        let data_bytes = |data: &ObjectData| {
            data.bytes.capacity().saturating_add(reference_bytes(
                &data.references,
                data.references.capacity(),
            ))
        };
        roots.saturating_add(match &self.payload {
            MemoryPayload::Bytes(data) => data_bytes(data),
            MemoryPayload::Immutable { source, references } => {
                let pointer = Arc::as_ptr(source) as *const () as usize;
                let bytes = if seen_pages.insert(pointer) {
                    let prefix = source.reference_prefix();
                    source.as_bytes().len().saturating_add(reference_bytes(prefix, prefix.len()))
                } else {
                    0
                };
                if let ImmutableReferences::Shared(links) = references
                    && !seen_pages.insert(Arc::as_ptr(links) as usize)
                {
                    bytes
                } else {
                    bytes.saturating_add(reference_bytes(references, references.capacity()))
                }
            }
            MemoryPayload::SharedBytes(shared) => {
                if seen_pages.insert(Arc::as_ptr(shared) as usize) {
                    data_bytes(&shared.body)
                } else {
                    0
                }
            }
            MemoryPayload::Pages(record) => {
                let references = reference_bytes(&record.references, record.references.capacity());
                let page_bytes = (0..record.pages.len().div_ceil(PAGE_SIZE))
                    .filter_map(|index| record.pages.page(index))
                    .filter(|page| seen_pages.insert(Arc::as_ptr(page) as usize))
                    .count()
                    .saturating_mul(core::mem::size_of::<RegionPage>());
                references.saturating_add(page_bytes)
            }
        })
    }
}

#[repr(align(64))]
#[derive(Default)]
struct CommitCount(AtomicU64);

pub struct MemoryStore<L> {
    releases: Arc<Releases>,
    state: L,
    shards: Vec<L>,
    commits: [CommitCount; histories::SHARDS],
    probe: Option<Arc<dyn CommitProbe>>,
}

impl<L: Locked<MemoryState> + Send + Sync> MemoryStore<L> {
    pub fn new(lock: impl FnOnce(MemoryState) -> L) -> Self {
        let state = MemoryState::default();
        Self {
            releases: state.releases.clone(),
            state: lock(state),
            shards: Vec::new(),
            commits: core::array::from_fn(|_| CommitCount::default()),
            probe: None,
        }
    }

    /// Object versions live in independent ID shards. Block reachability,
    /// agent ownership and atomic multi-object changes use the coordinator.
    pub fn partitioned(mut lock: impl FnMut(MemoryState) -> L) -> Self {
        let mut store = Self::new(&mut lock);
        let releases = &store.releases;
        store.shards = (0..histories::SHARDS)
            .map(|_| lock(MemoryState { releases: releases.clone(), ..Default::default() }))
            .collect();
        store
    }

    fn row(&self, id: &ObjectId) -> &L {
        self.shards.get(histories::index(id)).unwrap_or(&self.state)
    }

    // Image validation reads only version metadata. Take the same ascending
    // shard order as graph transactions, including a single lock for aliases.
    fn with_image_rows<R>(
        &self,
        owner: &ObjectId,
        context: &ObjectId,
        read: impl FnOnce(&MemoryState, &MemoryState) -> R,
    ) -> R {
        let agent = histories::index(owner);
        let ctx = histories::index(context);
        if self.shards.is_empty() || agent == ctx {
            return self.row(owner).with(|s| read(s, s));
        }
        if agent < ctx {
            self.shards[agent].with(|a| self.shards[ctx].with(|c| read(a, c)))
        } else {
            self.shards[ctx].with(|c| self.shards[agent].with(|a| read(a, c)))
        }
    }

    fn with_graph<T>(&self, mask: Mask, op: impl FnOnce(&mut MemoryState) -> T) -> T {
        self.state
            .with(|state| histories::transaction(&self.shards, state, mask, op))
    }

    // Last-pin destructors name only histories whose final version has gone.
    // Take a stable batch before choosing its shard mask. A concurrent last
    // pin belongs to the next batch and cannot be mistaken for a missing row.
    fn with_release_batch<T>(
        &self,
        rows: Mask,
        limit: usize,
        op: impl FnOnce(&mut MemoryState, usize) -> T,
    ) -> T {
        let mut extents = Vec::new();
        let result = self.state.with(|state| {
            let batch = self.releases.take(limit);
            let mask = batch.iter().fold(rows, |mask, next| match next {
                Release::Deleted(id) => mask | histories::bit(id),
                _ => mask,
            });
            histories::transaction(&self.shards, state, mask, |state| {
                let processed = batch.len();
                for next in batch {
                    match next {
                        Release::Root(hash, n) => {
                            let count = state.root_counts.get_mut(&hash).expect("pinned root");
                            *count = count.checked_sub(n).expect("balanced pin release");
                            if *count == 0 {
                                state.root_counts.remove(&hash);
                                state.released.insert(hash);
                            }
                        }
                        Release::Deleted(id) => {
                            if state.histories.hot(&id).is_some_and(|h| {
                                h.deleted
                                    && h.versions.iter().all(|row| row.data.strong_count() == 0)
                            }) {
                                state.histories.remove(&id);
                            }
                        }
                        Release::Parked(record) => extents.push(record),
                    }
                }
                op(state, processed)
            })
        });
        drop(extents);
        result
    }

    fn with_collection<T>(&self, rows: Mask, op: impl FnOnce(&mut MemoryState) -> T) -> T {
        let result = self.with_release_batch(rows, usize::MAX, |state, _| {
            let result = op(state);
            Self::collect_released(state, usize::MAX);
            result
        });
        // Eviction and deletion may themselves destroy the last handle while
        // holding a row lock. Publish those releases before returning.
        self.finish_pin_releases();
        result
    }

    fn finish_pin_releases(&self) {
        if self.releases.pending() {
            self.with_release_batch(0, usize::MAX, |state, _| {
                Self::collect_released(state, usize::MAX)
            });
        }
    }

    pub fn with_native_swap<A: Locked<crate::SwapAllocator> + Send + Sync + 'static>(
        self,
        swap: Arc<crate::SwapArea<A>>,
    ) -> Self {
        self.state.with(|state| {
            state.block_swap = Some(swap);
            #[cfg(test)]
            {
                state.blocks_only = false;
            }
        });
        self
    }

    #[cfg(test)]
    pub(crate) fn with_block_swap(self, swap: Arc<dyn crate::BlockSwap>) -> Self {
        self.state.with(|state| {
            state.block_swap = Some(swap);
            state.blocks_only = true;
        });
        self
    }

    pub fn with_commit_probe(mut self, probe: Arc<dyn CommitProbe>) -> Self {
        self.probe = Some(probe);
        self
    }

    /// Enable version pruning and reclaimable-block collection. The default
    /// remains disabled until all readers retain version handles.
    pub fn with_gc_enabled(self, enabled: bool) -> Self {
        self.state.with(|state| state.gc_enabled = enabled);
        for shard in &self.shards {
            shard.with(|state| state.gc_enabled = enabled);
        }
        self
    }

    fn blocks_to_save(
        &self,
        image: &AgentImage,
    ) -> Result<Vec<(ContentHash, Arc<ResidentBlock>)>, ObjectError> {
        let mask =
            histories::bit(&image.agent.revision.id) | histories::bit(&image.context.revision.id);
        self.with_graph(mask, |state| {
            let mut roots = BTreeSet::new();
            for record in [&image.agent, &image.context] {
                let row = Self::image_row(state, &record.revision)?;
                if row.parked.is_some() {
                    continue;
                }
                let data = row.data.upgrade().ok_or(ObjectError::NotFound)?;
                roots.extend(Self::reachable(&state.links, &data.reclaimable_blocks));
            }
            roots
                .into_iter()
                .filter(|hash| !state.extents.contains_key(hash))
                .map(|hash| {
                    state
                        .blocks
                        .get(&hash)
                        .cloned()
                        .map(|bytes| (hash, bytes))
                        .ok_or(ObjectError::NotFound)
                })
                .collect()
        })
    }

    fn resident_or_copy_block(
        &self, hash: &ContentHash, bytes: &[u8],
    ) -> Result<Arc<ResidentBlock>, ObjectError> {
        let cached = self.state.with(|state| state.blocks.get(hash).cloned());
        if let Some(block) = cached {
            if &block[..] != bytes {
                return Err(ObjectError::Storage);
            }
            return Ok(block);
        }
        ResidentBlock::try_copy(bytes)
    }

    fn publish_permanent(&self, hash: ContentHash, data: Arc<ResidentBlock>) -> Result<ContentHash, ObjectError> {
        self.state.with(|state| {
            Self::insert_block(state, hash, data)?;
            state.permanent_blocks.insert(hash);
            Ok(hash)
        })
    }

    fn insert_block(
        state: &mut MemoryState,
        hash: ContentHash,
        bytes: Arc<ResidentBlock>,
    ) -> Result<(), ObjectError> {
        use alloc::collections::btree_map::Entry;
        match state.blocks.entry(hash) {
            Entry::Occupied(old) if !Arc::ptr_eq(old.get(), &bytes) && old.get()[..] != bytes[..] => Err(ObjectError::Storage),
            Entry::Occupied(_) => Ok(()),
            Entry::Vacant(slot) => {
                slot.insert(bytes);
                let was_cold = state.extents.contains_key(&hash);
                // One reader must not detach the canonical backing of a block
                // still shared by other versions. They can fault the same bytes
                // after this reader goes back to sleep.
                if was_cold
                    && state.root_counts.get(&hash).copied().unwrap_or(0) <= 1
                    && !state.permanent_blocks.contains(&hash)
                {
                    state.extents.remove(&hash);
                }
                if !was_cold
                    && state.gc_enabled
                    && let Some(children) = state.links.get(&hash)
                {
                    for child in children.iter() {
                        *state.root_counts.entry(*child).or_default() += 1;
                    }
                }
                Ok(())
            }
        }
    }

    fn reachable(
        links: &BTreeMap<ContentHash, Arc<[ContentHash]>>,
        roots: &[ContentHash],
    ) -> BTreeSet<ContentHash> {
        let mut seen = BTreeSet::new();
        let mut pending = roots.to_vec();
        while let Some(hash) = pending.pop() {
            if seen.insert(hash)
                && let Some(children) = links.get(&hash)
            {
                pending.extend_from_slice(children);
            }
        }
        seen
    }

    fn release_root(
        counts: &mut BTreeMap<ContentHash, usize>,
        candidates: &mut BTreeSet<ContentHash>,
        hash: ContentHash,
    ) {
        let count = counts.get_mut(&hash).expect("live block reference");
        *count -= 1;
        if *count == 0 {
            counts.remove(&hash);
            candidates.insert(hash);
        }
    }

    fn forget_cold_blocks(
        index: &mut BTreeMap<ContentHash, BTreeSet<ObjectVersion>>,
        links: &mut BTreeMap<ContentHash, Arc<[ContentHash]>>,
        blocks: &BTreeMap<ContentHash, Arc<ResidentBlock>>,
        roots: &[ContentHash],
        revision: &ObjectVersion,
    ) {
        for hash in roots {
            if let Some(rows) = index.get_mut(hash) {
                rows.remove(revision);
                if rows.is_empty() {
                    index.remove(hash);
                    if !blocks.contains_key(hash) {
                        links.remove(hash);
                    }
                }
            }
        }
    }

    fn stage_block(
        &self,
        bytes: &[u8],
        children: &[ContentHash],
    ) -> Result<(ContentHash, Arc<dyn core::any::Any + Send + Sync>), ObjectError> {
        let hash = ContentHash::of(bytes);
        let data = self.resident_or_copy_block(&hash, bytes)?;
        let mut children = children.to_vec();
        children.sort_unstable();
        children.dedup();
        self.state.with(|state| {
            if children.iter().any(|child| !state.has_block(child)) {
                return Err(ObjectError::NotFound);
            }
            let new_links = !children.is_empty() && !state.links.contains_key(&hash);
            if !children.is_empty()
                && state
                    .links
                    .get(&hash)
                    .is_some_and(|known| known.as_ref() != children.as_slice())
            {
                return Err(ObjectError::InvalidData);
            }
            // A pre-existing ordinary block may be upgraded after its format
            // is recognized. Check for cycles only on that migration path.
            if new_links
                && (children.contains(&hash)
                    || ((state.has_block(&hash) || state.cold_blocks.contains_key(&hash))
                        && Self::reachable(&state.links, &children).contains(&hash)))
            {
                return Err(ObjectError::InvalidData);
            }
            Self::insert_block(state, hash, data)?;
            if new_links {
                if state.gc_enabled {
                    for child in &children {
                        *state.root_counts.entry(*child).or_default() += 1;
                    }
                }
                state.links.insert(hash, children.into());
            }
            if state.gc_enabled {
                state.candidates.insert(hash);
            }
            let lease = state.block_pin(hash);
            Ok((hash, lease))
        })
    }

    pub fn usage_with_block_count(&self, kind: &str) -> (StoreUsage, usize) {
        self.with_collection(histories::ALL, |state| {
            Self::collect_reclaimable_blocks(state);
            Self::usage(state, Some(kind))
        })
    }

    fn usage(state: &MemoryState, selected: Option<&str>) -> (StoreUsage, usize) {
        let mut selected_blocks = 0;
        let block_bytes = state
            .blocks
            .values()
            .map(|block| block.len())
            .fold(0usize, usize::saturating_add);
        let mut usage = StoreUsage {
            versions: 0,
            blocks: state.blocks.len(),
            block_bytes,
            bytes: block_bytes,
            by_kind: Vec::new(),
        };
        let mut seen_pages = BTreeSet::new();
        let mut seen_blocks = BTreeSet::new();
        let mut by_kind = BTreeMap::<alloc::string::String, (usize, usize, usize)>::new();
        let (shared_versions, shared_bytes) = state.histories.shared_agents_usage();
        if shared_versions != 0 {
            by_kind.insert("agent".into(), (shared_versions, shared_bytes, 0));
            usage.versions += shared_versions;
            usage.bytes += shared_bytes;
        }
        for (kind, stored, shared_bytes) in state.histories.iter() {
            let (kind_versions, kind_bytes, kind_block_bytes) =
                by_kind.entry(kind.into()).or_default();
            let (history_bytes, archived) = stored.usage();
            let bytes = shared_bytes + history_bytes;
            usage.bytes += bytes;
            *kind_bytes += bytes;
            usage.versions += archived;
            *kind_versions += archived;
            let histories::StoredHistory::Full(history) = stored else {
                continue;
            };
            for row in &history.versions {
                if let Some(version) = row.data.upgrade() {
                    usage.versions = usage.versions.saturating_add(1);
                    *kind_versions = kind_versions.saturating_add(1);
                    let bytes = version.store_bytes(&mut seen_pages);
                    usage.bytes = usage.bytes.saturating_add(bytes);
                    *kind_bytes = kind_bytes.saturating_add(bytes);
                    for hash in Self::reachable(&state.links, &version.reclaimable_blocks) {
                        if seen_blocks.insert(hash) {
                            if let Some(block) = state.blocks.get(&hash) {
                                let bytes = block.len();
                                selected_blocks += usize::from(selected == Some(kind));
                                *kind_block_bytes = kind_block_bytes.saturating_add(bytes);
                            }
                        }
                    }
                } else if row.cold.is_some() || row.parked.is_some() {
                    usage.versions = usage.versions.saturating_add(1);
                    *kind_versions = kind_versions.saturating_add(1);
                }
            }
        }
        usage.by_kind = by_kind
            .into_iter()
            .map(|(kind, (versions, bytes, block_bytes))| StoreKindUsage {
                kind,
                versions,
                bytes,
                block_bytes,
            })
            .collect();
        (usage, selected_blocks)
    }

    /// Restore a cold row before serving an object read or mutation. The
    /// callback runs outside the store lock because page-in reads this store.
    // An owner can refer to a context whose last resident sibling has just
    // slept. Reading that context does not activate the sleeping sibling.
    fn restore_context_row(
        &self,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<bool, ObjectError> {
        let latest = version.is_none();
        let snapshot = self.with_graph(histories::bit(id), |s| {
            #[cfg(test)]
            if s.blocks_only {
                return None;
            }
            let swap = s.block_swap.clone()?;
            let row = s.histories.hot(id).filter(|h| !h.deleted)?.row(version)?;
            if row.resident.is_some() {
                return None;
            }
            Some((
                swap,
                row.version,
                row.data.clone(),
                row.cold_owners().first()?.clone(),
            ))
        });
        let Some((swap, version, generation, owner)) = snapshot else {
            return Ok(false);
        };
        let Some((owner_version, owner_generation)) = self.row(&owner).with(|s| {
            let row = s.histories.hot(&owner).filter(|h| !h.deleted)?.row(None)?;
            row.cold_owners()
                .contains(&owner)
                .then(|| (row.version, row.data.clone()))
        }) else {
            return Ok(false);
        };
        let source = ObjectVersion {
            id: owner.clone(),
            version: owner_version,
        };
        let target = ObjectVersion {
            id: id.clone(),
            version,
        };
        let record = match swap.read_context(&source, &target) {
            Ok(Some(record)) => record,
            Ok(None) => return Ok(false),
            Err(error) => {
                // Another cold owner can still have a readable copy.
                return if self.state.with(|s| s.page_in_handler.is_some()) {
                    Ok(false)
                } else {
                    Err(error)
                };
            }
        };
        // Device I/O ran unlocked. The weak identity distinguishes a delete
        // followed by recreation of the same numeric revision. Cold owners
        // keep their own image heads and their block roots.
        Ok(
            self.with_graph(histories::bit(id) | histories::bit(&owner), |s| {
                let same_owner = s
                    .histories
                    .hot(&owner)
                    .filter(|h| !h.deleted)
                    .and_then(|h| h.row(None))
                    .is_some_and(|r| {
                        r.version == owner_version
                            && Weak::ptr_eq(&owner_generation, &r.data)
                            && r.cold_owners().contains(&owner)
                    });
                if !same_owner {
                    return false;
                }
                let Some(h) = s.histories.get_mut(id).filter(|h| !h.deleted) else {
                    return false;
                };
                if latest && h.next_version != version {
                    return false;
                }
                let Some(row) = h.versions.iter_mut().find(|r| r.version == version) else {
                    return false;
                };
                if !Weak::ptr_eq(&generation, &row.data) || !row.cold_owners().contains(&owner) {
                    return false;
                }
                row.restore_resident(&record, s.gc_enabled, &mut s.root_counts);
                true
            }),
        )
    }

    fn page_in_if_swapped(
        &self,
        id: &ObjectId,
        version: Option<Version>,
        all_owners: bool,
    ) -> Result<(), ObjectError> {
        if !all_owners && id.kind == "context" && self.restore_context_row(id, version)? {
            return Ok(());
        }
        loop {
            let pending = self.with_graph(histories::bit(id), |state| {
                let Some(history) = state.histories.hot(id) else {
                    return Ok(None);
                };
                if history.deleted {
                    return Ok(None);
                }
                let requested = version.unwrap_or(history.next_version);
                let Some(row) = history.versions.iter().find(|row| row.version == requested) else {
                    return Ok(None);
                };
                if row.cold.is_none()
                    || (!all_owners && row.resident.is_some())
                    || (all_owners && row.resident.is_some() && row.cold_owners().is_empty())
                {
                    return Ok(None);
                }
                if row.cold_owners().is_empty() {
                    return Err(ObjectError::NotFound);
                }
                let handler = state.page_in_handler.clone().ok_or(ObjectError::NotFound)?;
                Ok(Some((handler, row.cold_owners().to_vec())))
            })?;
            let Some((handler, owners)) = pending else {
                return Ok(());
            };
            let initial_owners = owners.len();
            let mut last_error = ObjectError::NotFound;
            for owner in owners {
                // A cold read may itself need this owner. Report contention
                // to the pager instead of entering the same fault recursively.
                if !self
                    .state
                    .with(|state| state.faulting_owners.insert(owner.clone()))
                {
                    last_error = ObjectError::Conflict;
                    continue;
                }
                let result = handler(&owner);
                self.state
                    .with(|state| state.faulting_owners.remove(&owner));
                let still_needed = self.row(id).with(|state| {
                    let Some(history) = state.histories.hot(id) else {
                        return false;
                    };
                    if history.deleted {
                        return false;
                    }
                    let requested = version.unwrap_or(history.next_version);
                    history
                        .versions
                        .iter()
                        .find(|row| row.version == requested)
                        .is_some_and(|row| {
                            row.cold.is_some()
                                && (row.resident.is_none()
                                    || (all_owners && !row.cold_owners().is_empty()))
                        })
                });
                if !still_needed {
                    return Ok(());
                }
                match result {
                    Ok(()) => {}
                    Err(error @ (ObjectError::NotFound | ObjectError::Conflict)) => {
                        last_error = error;
                    }
                    Err(error) => return Err(error),
                }
            }
            let remaining_owners = self.row(id).with(|state| {
                state
                    .histories
                    .hot(id)
                    .and_then(|history| {
                        history
                            .versions
                            .iter()
                            .find(|row| row.version == version.unwrap_or(history.next_version))
                    })
                    .filter(|row| row.cold.is_some())
                    .map_or(0, |row| row.cold_owners().len())
            });
            if remaining_owners < initial_owners {
                continue;
            }
            return Err(last_error);
        }
    }

    /// Keep the row check and operation under one store lock. If an eviction
    /// races with page-in, retry after releasing the lock and restoring it.
    fn with_resident_rows<T>(
        &self,
        rows: &[(&ObjectId, Option<Version>, bool)],
        scope: RowScope,
        operation: impl FnOnce(&mut MemoryState) -> Result<T, ObjectError>,
    ) -> Result<T, ObjectError> {
        let mask = rows
            .iter()
            .fold(0, |mask, (id, _, _)| mask | histories::bit(id));
        // Updating an agent also changes the shared owner index.
        let local = matches!(scope, RowScope::Versions)
            && mask.count_ones() == 1
            && rows.iter().all(|(id, _, _)| id.kind != "agent");
        let mut pending = Some(operation);
        loop {
            let access = |state: &mut MemoryState| {
                for &(id, version, all_owners) in rows {
                    if let Some(row) = state.histories.row(id, version) {
                        if row.cold.is_some() && (row.resident.is_none() || all_owners) {
                            return Err((id, RowFault::Image(version, all_owners)));
                        }
                        if row.resident.is_none()
                            && let Some(record) = &row.parked
                        {
                            return Err((id, RowFault::Record(row.version, record.clone())));
                        }
                    }
                }
                Ok(pending.take().expect("resident operation runs once")(state))
            };
            let outcome = if local {
                self.row(rows[0].0).with(access)
            } else if matches!(scope, RowScope::Collection) {
                self.with_collection(mask, access)
            } else {
                self.with_graph(mask, access)
            };
            match outcome {
                Ok(result) => return result,
                Err((id, fault)) => self.resolve_row_fault(id, fault)?,
            }
        }
    }

    fn resident_entry(
        &self,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<(Version, Arc<MemoryVersion>), ObjectError> {
        loop {
            let found = self.row(id).with(|state| {
                let row = state
                    .histories
                    .row(id, version)
                    .ok_or(ObjectError::NotFound)?;
                if row.cold.is_some() && row.resident.is_none() {
                    return Ok(Err(RowFault::Image(version, false)));
                }
                if let Some(data) = row.data.upgrade() {
                    return Ok(Ok((row.version, data)));
                }
                let record = row.parked.clone().ok_or(ObjectError::NotFound)?;
                Ok(Err(RowFault::Record(row.version, record)))
            })?;
            match found {
                Ok(entry) => return Ok(entry),
                Err(RowFault::Record(v, record)) => {
                    if let Some(data) = self.restore_parked(id, v, &record, version.is_none())? {
                        return Ok((v, data));
                    }
                }
                Err(RowFault::Image(v, writers)) => self.page_in_if_swapped(id, v, writers)?,
            }
        }
    }

    fn page_in_block_if_swapped(
        &self,
        hash: ContentHash,
    ) -> Result<Arc<ResidentBlock>, ObjectError> {
        self.finish_pin_releases();
        loop {
            let (bytes, extent, candidates) = self.state.with(|state| {
                let bytes = state.blocks.get(&hash).cloned();
                let extent = state.extents.get(&hash).cloned();
                let candidates = if bytes.is_some() || extent.is_some() {
                    Vec::new()
                } else {
                    state
                        .cold_blocks
                        .get(&hash)
                        .into_iter()
                        .flatten()
                        .cloned()
                        .collect()
                };
                (bytes, extent, candidates)
            });
            if let Some(bytes) = bytes {
                return Ok(bytes);
            }
            if let Some(extent) = extent {
                // The extent lease pins exactly these sectors across concurrent delete/reuse.
                let block = extent.read()?;
                if ContentHash::of(&block) != hash {
                    return Err(ObjectError::Storage);
                }
                return self.state.with(|state| {
                    if let Some(cached) = state.blocks.get(&hash) {
                        return Ok(cached.clone());
                    }
                    if state
                        .extents
                        .get(&hash)
                        .is_some_and(|e| Arc::ptr_eq(e, &extent))
                    {
                        Self::insert_block(state, hash, block.clone())?;
                    }
                    Ok(block)
                });
            }
            if candidates.is_empty() {
                return Err(ObjectError::NotFound);
            }
            let mut restored = false;
            let mut last_error = ObjectError::NotFound;
            for revision in candidates {
                match self.page_in_if_swapped(&revision.id, Some(revision.version), false) {
                    Ok(()) => restored = true,
                    Err(error @ (ObjectError::NotFound | ObjectError::Conflict)) => {
                        last_error = error;
                    }
                    Err(error) => return Err(error),
                }
                if self.state.with(|state| state.blocks.contains_key(&hash)) {
                    restored = true;
                    break;
                }
            }
            if !restored {
                return Err(last_error);
            }
        }
    }

    fn bump(&self, id: &ObjectId) {
        self.commits[histories::index(id)]
            .0
            .fetch_add(1, Ordering::Release);
    }

    fn pin_revision(revision: ObjectVersion, data: Arc<MemoryVersion>) -> VersionHandle {
        VersionHandle::new(revision.clone(), move || {
            Ok(ObjectRecord {
                revision: revision.clone(),
                data: data.try_to_data()?,
            })
        })
    }

    fn record(
        state: &MemoryState,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<ObjectRecord, ObjectError> {
        let (version, data) = Self::entry(state, id, version)?;
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data: data.try_to_data()?,
        })
    }

    fn entry<'a>(
        state: &MemoryState,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<(Version, Arc<MemoryVersion>), ObjectError> {
        let history = state.histories.hot(id).ok_or(ObjectError::NotFound)?;
        if history.deleted {
            return Err(ObjectError::NotFound);
        }
        let row = history.row(version).ok_or(ObjectError::NotFound)?;
        let version = row.version;
        let data = row.data.upgrade().ok_or(ObjectError::NotFound)?;
        Ok((version, data))
    }

    fn resident_row<'a>(
        state: &'a MemoryState,
        owner: &ObjectId,
        id: &ObjectId,
    ) -> Option<histories::Row<'a>> {
        let row = state.histories.row(id, None)?;
        (row.cold.is_none() || (row.resident.is_some() && !row.cold_owners().contains(owner)))
            .then_some(row)
    }

    fn latest_version(state: &MemoryState, id: &ObjectId) -> Result<Version, ObjectError> {
        state
            .histories
            .stored(id)
            .and_then(|history| history.head())
            .ok_or(ObjectError::NotFound)
    }

    fn change_references(
        counts: &mut BTreeMap<ObjectId, usize>,
        before: ReferenceParts<'_>,
        after: ReferenceParts<'_>,
    ) {
        if before == after {
            return;
        }
        for reference in before.into_iter().flatten() {
            let count = counts
                .get_mut(&reference.target)
                .expect("resident agent reference");
            *count -= 1;
            if *count == 0 {
                counts.remove(&reference.target);
            }
        }
        for reference in after.into_iter().flatten() {
            if let Some(count) = counts.get_mut(&reference.target) {
                *count += 1;
            } else {
                counts.insert(reference.target.clone(), 1);
            }
        }
    }

    fn resident_agent(state: &MemoryState, id: &ObjectId) -> Option<Arc<MemoryVersion>> {
        if id.kind != "agent" {
            return None;
        }
        state.histories.hot(id)?.resident_head().cloned()
    }

    fn refresh_paged_agent(state: &mut MemoryState, owner: &ObjectId, old: Option<&MemoryVersion>) {
        let new = Self::resident_agent(state, owner);
        Self::change_references(
            &mut state.resident_references,
            old.map_or(NO_REFERENCES, MemoryVersion::reference_parts),
            new.as_deref().map_or(NO_REFERENCES, MemoryVersion::reference_parts),
        );
    }

    fn matches_latest(state: &MemoryState, target: &ObjectVersion) -> Result<(), ObjectError> {
        if Self::latest_version(state, &target.id)? != target.version {
            return Err(ObjectError::Conflict);
        }
        Ok(())
    }

    fn image_row<'a>(
        state: &'a MemoryState,
        target: &ObjectVersion,
    ) -> Result<histories::Row<'a>, ObjectError> {
        Self::matches_latest(state, target)?;
        state
            .histories
            .row(&target.id, Some(target.version))
            .ok_or(ObjectError::NotFound)
    }

    fn write_payload(&self, id: &ObjectId, payload: MemoryPayload) -> Result<Version, ObjectError> {
        let result = self.with_resident_rows(&[(id, None, true)], RowScope::Versions, |state| {
            Self::append_payload(state, id, payload)
        });
        if result.is_ok() {
            self.bump(id);
        }
        result
    }

    fn append_payload(
        state: &mut MemoryState,
        id: &ObjectId,
        payload: MemoryPayload,
    ) -> Result<Version, ObjectError> {
        let gc_enabled = state.gc_enabled;
        let history = state.histories.get_or_create(id);
        Self::append_version(
            &state.releases,
            history,
            id,
            &mut state.resident_references,
            MemoryVersion {
                retirement: Default::default(),
                payload,
                reclaimable_blocks: Vec::new(),
            },
            gc_enabled,
        )
    }

    fn append_with_reclaimable_blocks(
        state: &mut MemoryState,
        id: &ObjectId,
        data: ObjectData,
        roots: &[ContentHash],
    ) -> Result<Version, ObjectError> {
        if roots.iter().any(|hash| !state.has_block(hash)) {
            return Err(ObjectError::NotFound);
        }

        let unique: BTreeSet<_> = roots.iter().copied().collect();
        Self::append_rooted_bytes(state, id, data, unique.into_iter().collect())
    }

    // Roots come either from a live revision or from the validated set above.
    fn append_rooted_bytes(
        state: &mut MemoryState,
        id: &ObjectId,
        data: ObjectData,
        roots: Vec<ContentHash>,
    ) -> Result<Version, ObjectError> {
        let gc_enabled = state.gc_enabled;
        let history = state.histories.get_or_create(id);
        let version = Self::append_version(
            &state.releases,
            history,
            id,
            &mut state.resident_references,
            MemoryVersion {
                retirement: Default::default(),
                payload: MemoryPayload::Bytes(data),
                reclaimable_blocks: roots,
            },
            gc_enabled,
        )?;
        if gc_enabled {
            for hash in &history
                .versions
                .last()
                .unwrap()
                .resident
                .as_ref()
                .unwrap()
                .reclaimable_blocks
            {
                *state.root_counts.entry(*hash).or_default() += 1;
            }
        }
        Self::collect_reclaimable_blocks(state);
        Ok(version)
    }

    fn collect_reclaimable_blocks(state: &mut MemoryState) {
        Self::collect_blocks(state, |_| false);
    }

    fn collect_blocks(state: &mut MemoryState, counted: impl Fn(&ContentHash) -> bool) -> usize {
        if !state.gc_enabled {
            return 0;
        }
        let mut candidates = core::mem::take(&mut state.candidates);
        candidates.append(&mut state.released);
        let bytes = Self::collect_candidates(state, &mut candidates, usize::MAX, counted);
        state.candidates = candidates;
        bytes
    }

    fn collect_released(state: &mut MemoryState, limit: usize) {
        if !state.released.is_empty()
            || state.release_edges.is_some()
            || state.releases.candidates_left.load(Ordering::Relaxed)
        {
            let mut candidates = core::mem::take(&mut state.released);
            Self::collect_candidates(state, &mut candidates, limit, |_| false);
            state
                .releases
                .candidates_left
                .store(!candidates.is_empty() || state.release_edges.is_some(), Ordering::Release);
            state.released = candidates;
        }
    }

    fn collect_candidates(
        state: &mut MemoryState,
        candidates: &mut BTreeSet<ContentHash>,
        limit: usize,
        counted: impl Fn(&ContentHash) -> bool,
    ) -> usize {
        let mut released = 0usize;
        for _ in 0..limit {
            if let Some((children, next)) = &mut state.release_edges {
                Self::release_root(&mut state.root_counts, candidates, children[*next]);
                *next += 1;
                if *next == children.len() { state.release_edges = None; }
                continue;
            }
            let Some(hash) = candidates.pop_first() else {
                break;
            };
            if !state.root_counts.contains_key(&hash)
                && !state.permanent_blocks.contains(&hash)
            {
                let bytes = state.blocks.remove(&hash);
                let extent = state.extents.remove(&hash);
                if counted(&hash) {
                    released = released.saturating_add(bytes.as_ref().map_or(0, |b| b.len()));
                }
                if bytes.is_some() || extent.is_some() {
                    // The remaining edges retain their references until visited.
                    // Detach a lease on this exact link set even if the hash
                    // is re-created between two maintenance turns.
                    let children = if state.cold_blocks.contains_key(&hash) {
                        state.links.get(&hash).cloned()
                    } else {
                        state.links.remove(&hash)
                    };
                    state.release_edges = children.map(|edges| (edges, 0));
                }
            }
        }
        released
    }

    fn release_row(releases: &Arc<Releases>, row: &mut MemoryVersionRow, gc: bool) {
        if let Some(data) = row.resident.take()
            && gc
        {
            MemoryVersion::release_resident(data, releases);
        }
    }

    fn append_version(
        releases: &Arc<Releases>,
        history: &mut MemoryHistory,
        id: &ObjectId,
        counts: &mut BTreeMap<ObjectId, usize>,
        data: MemoryVersion,
        gc_enabled: bool,
    ) -> Result<Version, ObjectError> {
        if history.deleted {
            return Err(ObjectError::Conflict);
        }
        let next = history
            .next_version
            .checked_add(1)
            .ok_or(ObjectError::Exhausted)?;
        history.generation.invalidate();
        if id.kind == "agent" {
            let old = history
                .resident_head()
                .map_or(NO_REFERENCES, |head| head.reference_parts());
            Self::change_references(counts, old, data.reference_parts());
        }
        let data = Arc::new(data);
        // Most durable objects have only one revision. Grow the first two
        // slots individually before using the normal geometric growth policy.
        if history.versions.len() < 2 && matches!(id.kind.as_str(), "agent" | "subscription") {
            history.versions.reserve_exact(1);
        }
        history.versions.push(MemoryVersionRow {
            version: next,
            data: Arc::downgrade(&data),
            resident: Some(data),
            cold: None,
            parked: None,
        });
        history.next_version = next;
        if gc_enabled {
            let first_resident = next.saturating_sub(1);
            for row in &mut history.versions {
                if row.cold.is_some() {
                    continue;
                }
                if row.version >= first_resident {
                    if row.resident.is_none() && row.parked.is_none() {
                        row.resident = row.data.upgrade();
                    }
                } else {
                    Self::release_row(releases, row, gc_enabled);
                    if let Some(record) = row.parked.take() && let Some(pin) = row.data.upgrade() {
                        pin.hold_record(releases, record);
                    }
                }
            }
            history.versions.retain(|row| {
                row.cold.is_some()
                    || row.resident.is_some()
                    || row.data.strong_count() != 0
                    || (row.parked.is_some() && row.version >= first_resident)
            });
            // Keep one insertion slot for the next revision; compact only after
            // a large set of pinned historical versions has actually retired.
            if history.versions.capacity() > 4 * history.versions.len().max(4) {
                history.versions.shrink_to(history.versions.len() + 1);
            }
        }
        Ok(next)
    }

    fn delete_history(state: &mut MemoryState, id: &ObjectId) {
        let history = state.histories.get_mut(id).expect("validated object");
        if id.kind == "agent"
            && let Some(head) = history.resident_head()
        {
            Self::change_references(&mut state.resident_references, head.reference_parts(), NO_REFERENCES);
        }
        history.generation.invalidate();
        history.deleted = true;
        for row in &mut history.versions {
            if let Some(cold) = &row.cold {
                if state.block_swap.is_some() {
                    if state.gc_enabled {
                        for root in &cold.blocks {
                            Self::release_root(
                                &mut state.root_counts,
                                &mut state.candidates,
                                *root,
                            );
                        }
                    }
                } else {
                    Self::forget_cold_blocks(
                        &mut state.cold_blocks,
                        &mut state.links,
                        &state.blocks,
                        &cold.blocks,
                        &ObjectVersion {
                            id: id.clone(),
                            version: row.version,
                        },
                    );
                }
            }
            Self::release_row(&state.releases, row, state.gc_enabled);
        }
        let mut deleted = None;
        history.versions.retain(|row| {
            let Some(pin) = row.data.upgrade() else {
                return false;
            };
            let token = deleted.get_or_insert_with(|| {
                Arc::new(DeletedHistory {
                    id: id.clone(),
                    releases: state.releases.clone(),
                })
            });
            pin.hold_deleted(token);
            true
        });
        if history.versions.is_empty() {
            state.histories.remove(id);
        }
    }
}

#[cfg(test)]
impl<L: Locked<MemoryState> + Send + Sync> MemoryStore<L> {
    pub(crate) fn swapped_owners_for_test(
        &self,
        revision: &ObjectVersion,
    ) -> Result<Vec<ObjectId>, ObjectError> {
        self.row(&revision.id).with(|state| {
            let row = state
                .histories
                .stored(&revision.id)
                .and_then(|h| h.row(Some(revision.version)))
                .ok_or(ObjectError::NotFound)?;
            Ok(row.cold_owners().to_vec())
        })
    }
}

struct ActiveBlock<L: Locked<MemoryState> + Send + Sync> {
    store: Arc<MemoryStore<L>>,
    hash: ContentHash,
}

impl<L: Locked<MemoryState> + Send + Sync> Drop for ActiveBlock<L> {
    fn drop(&mut self) {
        self.store.state.with(|state| {
            let count = state.active_blocks.get_mut(&self.hash).expect("registered block");
            *count -= 1;
            if *count == 0 {
                state.active_blocks.remove(&self.hash);
                if state.gc_enabled {
                    MemoryStore::<L>::release_root(&mut state.root_counts, &mut state.candidates, self.hash);
                }
            }
        });
    }
}

impl<L: Locked<MemoryState> + Send + Sync> ObjectStore for MemoryStore<L> {
    fn activate_block_root(self: Arc<Self>, hash: ContentHash) -> Result<Arc<dyn core::any::Any + Send + Sync>, ObjectError>
    where
        Self: 'static,
    {
        self.state.with(|state| {
            if !state.has_block(&hash) && !state.cold_blocks.contains_key(&hash) {
                return Err(ObjectError::NotFound);
            }
            let count = state.active_blocks.entry(hash).or_default();
            *count = count.checked_add(1).ok_or(ObjectError::Exhausted)?;
            if *count == 1 && state.gc_enabled {
                *state.root_counts.entry(hash).or_default() += 1;
            }
            Ok(())
        })?;
        Ok(Arc::new(ActiveBlock { store: self, hash }))
    }

    fn pin_active_block(
        &self,
        hash: ContentHash,
    ) -> Result<Arc<dyn core::any::Any + Send + Sync>, ObjectError> {
        self.state.with(|state| {
            if !state.active_blocks.contains_key(&hash) {
                return Err(ObjectError::NotFound);
            }
            Ok(state.block_pin(hash))
        })
    }

    fn park_versions(&self, id: &ObjectId) -> Result<usize, ObjectError> {
        self.park_records(id, false)
    }

    fn store_usage(&self) -> Option<StoreUsage> {
        Some(self.with_collection(histories::ALL, |state| {
            Self::collect_reclaimable_blocks(state);
            Self::usage(state, None).0
        }))
    }

    fn atomic_writes(&self) -> Option<&dyn AtomicWrites> {
        Some(self)
    }

    fn commit_probe(&self) -> Option<&dyn CommitProbe> {
        self.probe.as_deref()
    }

    fn revision_epoch(&self) -> Option<u64> {
        // A transaction advances one lane even when it commits several rows.
        Some(self.commits.iter().fold(0u64, |sum, lane| {
            sum.wrapping_add(lane.0.load(Ordering::Acquire))
        }))
    }

    fn paging_generation(&self, image: &AgentImage) -> Option<iface_object::ImageGeneration> {
        let owner = &image.agent.revision.id;
        let capture = |revision: &ObjectVersion| {
            self.row(&revision.id).with(|state| {
                let row = Self::resident_row(state, owner, &revision.id)?;
                if row.version != revision.version || row.data.strong_count() == 0 {
                    return None;
                }
                Some(state.histories.get_mut(&revision.id)?.generation.capture())
            })
        };
        let generation = iface_object::ImageGeneration::new(
            capture(&image.agent.revision)?,
            capture(&image.context.revision)?,
        );
        generation.is_current().then_some(generation)
    }

    fn cached_paging_image(
        &self,
        owner: &ObjectId,
        context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<AgentImage> {
        let resident = |state: &MemoryState, id: &ObjectId| {
            let row = Self::resident_row(state, owner, id)?;
            let value = row.data.upgrade().or_else(|| {
                if id.kind != "agent" || row.cold.is_some() {
                    return None;
                }
                state.recent_identity.as_ref()?.cached(row.parked.as_ref()?)
            })?;
            Some((row.version, value))
        };
        // A parked identity can be backed by the graph's verified description
        // cache. Fully resident pairs need only their own history locks.
        let (version, payload) = self
            .row(owner)
            .with(|s| resident(s, owner))
            .or_else(|| self.with_graph(histories::bit(owner), |s| resident(s, owner)))?;
        let agent = ObjectRecord {
            revision: ObjectVersion {
                id: owner.clone(),
                version,
            },
            data: payload.try_to_data().ok()?,
        };
        let context_id = context(&agent.data).ok()?.clone();
        // The agent may have switched contexts or been swapped after decoding.
        // Validate its actual payload while both version tables are locked.
        let checked_pair = |a: &MemoryState, c: &MemoryState| {
            let (current, observed) = resident(a, owner)?;
            if current != version || !Arc::ptr_eq(&observed, &payload) {
                return None;
            }
            resident(c, &context_id)
        };
        let (version, context_payload) = self
            .with_image_rows(owner, &context_id, checked_pair)
            .or_else(|| {
                self.with_graph(histories::bit(owner) | histories::bit(&context_id), |s| {
                    checked_pair(s, s)
                })
            })?;
        Some(AgentImage::new(
            agent,
            ObjectRecord {
                revision: ObjectVersion {
                    id: context_id,
                    version,
                },
                data: context_payload.try_to_data().ok()?,
            },
        ))
    }

    fn revision_byte_len(&self, revision: &ObjectVersion) -> Result<usize, ObjectError> {
        let (_, data) = self.resident_entry(&revision.id, Some(revision.version))?;
        Ok(match &data.payload {
            MemoryPayload::Bytes(body) => body.bytes.len(),
            MemoryPayload::SharedBytes(shared) => shared.body.bytes.len(),
            MemoryPayload::Immutable { source, .. } => source.as_bytes().len(),
            MemoryPayload::Pages(record) => record.pages.len(),
        })
    }

    fn region_source(&self, revision: &ObjectVersion) -> Result<Option<ObjectVersion>, ObjectError> {
        let (_, data) = self.resident_entry(&revision.id, Some(revision.version))?;
        let mut references = data.reference_parts().into_iter().flatten();
        let reference = match (references.next(), references.next()) {
            (None, _) => return Ok(None),
            (Some(reference), None) if reference.kind == iface_object::ReferenceKind::Ordinary => reference,
            _ => return Err(ObjectError::InvalidData),
        };
        let bytes: [u8; 8] = match &data.payload {
            MemoryPayload::Pages(row) if row.pages.len() == 8 => {
                let mut bytes = [0; 8];
                row.pages.read_range(0, &mut bytes)?;
                bytes
            }
            payload => payload.bytes().and_then(|bytes| bytes.try_into().ok())
                .ok_or(ObjectError::InvalidData)?,
        };
        Ok(Some(ObjectVersion {
            id: reference.target.clone(),
            version: u64::from_le_bytes(bytes),
        }))
    }
    fn read_pages(&self, revision: &ObjectVersion) -> Result<PageRecord, ObjectError> {
        if let Some(probe) = &self.probe {
            probe.count("object_payload_read", 1);
        }
        let (_, stored) = self.resident_entry(&revision.id, Some(revision.version))?;
        stored.page_record()
    }

    fn replace_pages(
        &self,
        target: &ObjectVersion,
        source: &ObjectVersion,
        data: &PageRecord,
    ) -> Result<Version, ObjectError> {
        let rows = [
            (&source.id, Some(source.version), false),
            (&target.id, Some(target.version), true),
        ];
        let result = self.with_resident_rows(&rows, RowScope::Versions, |state| {
            // The object manager supplies a fully materialized page record.
            // Its source may be owned by a separate volatile type provider,
            // so this store can validate only the target's expected revision.
            // Keep the immutable page table in memory rather than flattening it
            // into a byte vector proportional to the whole region.
            Self::matches_latest(state, target)?;
            let version =
                Self::append_payload(state, &target.id, MemoryPayload::Pages(data.clone()))?;
            Ok(version)
        });
        if result.is_ok() {
            self.bump(&target.id);
        }
        result
    }

    fn replace_page_group(&self, updates: &[PageReplacement<'_>]) -> Result<(), ObjectError> {
        if updates.is_empty() {
            return Ok(());
        }
        let rows: Vec<_> = updates
            .iter()
            .map(|update| (&update.target.id, Some(update.target.version), true))
            .collect();
        let result = self.with_resident_rows(&rows, RowScope::Versions, |state| {
            let mut ids = BTreeSet::new();
            let mut pending = Vec::with_capacity(updates.len());
            for update in updates {
                if !ids.insert(update.target.id.clone()) {
                    return Err(ObjectError::InvalidData);
                }
                Self::matches_latest(state, update.target)?;
                let next = update
                    .target
                    .version
                    .checked_add(1)
                    .ok_or(ObjectError::Exhausted)?;
                pending.push((update.target.id.clone(), next, update.data.clone()));
            }
            for (id, next, data) in pending {
                let gc_enabled = state.gc_enabled;
                let history = state.histories.get_mut(&id).expect("validated target");
                debug_assert_eq!(history.next_version.checked_add(1), Some(next));
                Self::append_version(
                    &state.releases,
                    history,
                    &id,
                    &mut state.resident_references,
                    MemoryVersion {
                        retirement: Default::default(),
                        payload: MemoryPayload::Pages(data),
                        reclaimable_blocks: Vec::new(),
                    },
                    gc_enabled,
                )
                .expect("validated version sequence");
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump(&updates[0].target.id);
        }
        result
    }

    fn delete_many(&self, ids: &[ObjectId]) -> Result<(), ObjectError> {
        if ids.is_empty() {
            return Ok(());
        }
        let rows: Vec<_> = ids.iter().map(|id| (id, None, true)).collect();
        let result = self.with_resident_rows(&rows, RowScope::Collection, |state| {
            let mut unique = BTreeSet::new();
            for id in ids {
                if !unique.insert(id) {
                    return Err(ObjectError::InvalidData);
                }
                if Self::record(state, id, None).is_err() {
                    return Err(ObjectError::NotFound);
                }
            }
            for id in ids {
                Self::delete_history(state, id);
            }
            Self::collect_reclaimable_blocks(state);
            Ok(())
        });
        if result.is_ok() {
            self.bump(&ids[0]);
        }
        result
    }

    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.write_payload(id, MemoryPayload::Bytes(data))
    }

    fn write_region(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        const MIN_SHARED_BYTES: usize = 64 * 1024;
        const RECENT_REGIONS: usize = 32;
        let len = data.bytes.len();
        if len < MIN_SHARED_BYTES
            || !data.references.is_empty()
            || self.row(id).with(|s| s.histories.stored(id).is_some())
        {
            return self.write(id, data);
        }
        // Repeated uploads often have the same large file as the preceding
        // trial. Compare outside all locks before spending CPU on a digest.
        let recent = self.state.with(|s| {
            s.recent_regions
                .iter()
                .rev()
                .filter(|(size, _, _)| *size == len)
                .find_map(|(_, _, weak)| weak.upgrade())
        });
        if let Some(body) = recent.filter(|shared| shared.body.bytes == data.bytes) {
            return self.write_payload(id, MemoryPayload::SharedBytes(body));
        }
        let hash = ContentHash::of(&data.bytes);
        let incoming = Arc::new(SharedData::new(data));
        let existing = self.state.with(|s| {
            let hints = &mut s.recent_regions;
            if let Some(i) = hints.iter().position(|(_, key, _)| *key == hash) {
                let (_, _, weak) = hints.remove(i).expect("located region digest");
                if let Some(body) = weak.upgrade() {
                    hints.push_back((len, hash, weak));
                    return Some(body);
                }
            } else if hints.len() == RECENT_REGIONS {
                hints.pop_front();
            }
            hints.push_back((len, hash, Arc::downgrade(&incoming)));
            None
        });
        // The digest only selects a candidate. Check the full contents outside
        // the store lock before sharing. Later writes publish a new revision.
        let body = existing
            .filter(|shared| shared.body.bytes == incoming.body.bytes)
            .unwrap_or(incoming);
        self.write_payload(id, MemoryPayload::SharedBytes(body))
    }

    fn write_immutable_region(
        &self,
        id: &ObjectId,
        source: Arc<dyn ImmutableRegionBytes>,
        references: Vec<iface_object::Reference>,
    ) -> Result<Version, ObjectError> {
        self.write_payload(id, MemoryPayload::Immutable { source, references: ImmutableReferences::Owned(references) })
    }

    fn write_immutable_region_shared(
        &self,
        id: &ObjectId,
        source: Arc<dyn ImmutableRegionBytes>,
        references: Arc<Vec<iface_object::Reference>>,
    ) -> Result<Version, ObjectError> {
        self.write_payload(id, MemoryPayload::Immutable { source, references: ImmutableReferences::Shared(references) })
    }

    fn write_with_reclaimable_blocks(
        &self,
        id: &ObjectId,
        data: ObjectData,
        roots: &[ContentHash],
    ) -> Result<Version, ObjectError> {
        let result = self.with_resident_rows(&[(id, None, true)], RowScope::Collection, |state| {
            let version = Self::append_with_reclaimable_blocks(state, id, data, roots)?;
            Ok(version)
        });
        if result.is_ok() {
            self.bump(id);
        }
        result
    }

    fn try_revise_bytes(
        &self,
        id: &ObjectId,
        revise: &mut dyn FnMut(&ObjectData) -> Result<Option<Vec<u8>>, ObjectError>,
    ) -> Result<Option<Version>, ObjectError> {
        let result = self.with_resident_rows(&[(id, None, true)], RowScope::Collection, |state| {
            let (_, latest) = Self::entry(state, id, None)?;
            let owned;
            let previous = match &latest.payload {
                MemoryPayload::Bytes(data) => data,
                MemoryPayload::SharedBytes(shared) => &shared.body,
                MemoryPayload::Immutable { .. } => {
                    owned = latest.try_to_data()?;
                    &owned
                }
                MemoryPayload::Pages(_) => return Ok(None),
            };
            let Some(bytes) = revise(previous)? else {
                return Ok(None);
            };
            let data = ObjectData {
                bytes,
                references: ObjectData::try_copy_references(&previous.references)?,
            };
            let roots = latest.reclaimable_blocks.clone();
            let version = Self::append_rooted_bytes(state, id, data, roots)?;
            Ok(Some(version))
        });
        if matches!(result, Ok(Some(_))) {
            self.bump(id);
        }
        result
    }

    fn reclaimable_blocks(
        &self,
        revision: &ObjectVersion,
    ) -> Result<Vec<ContentHash>, ObjectError> {
        self.row(&revision.id).with(|state| {
            let row = state
                .histories
                .stored(&revision.id)
                .and_then(|h| h.row(Some(revision.version)))
                .ok_or(ObjectError::NotFound)?;
            if let Some(cold) = &row.cold {
                return Ok(cold.direct.as_ref().unwrap_or(&cold.blocks).clone());
            }
            if row.parked.is_some() {
                return Ok(Vec::new());
            }
            let data = row.data.upgrade().ok_or(ObjectError::NotFound)?;
            Ok(data.reclaimable_blocks.clone())
        })
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        if let Some(probe) = &self.probe {
            probe.count("object_payload_read", 1);
        }
        let (version, data) = self.resident_entry(id, version)?;
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.try_clone()?,
                version,
            },
            data: data.try_to_data()?,
        })
    }

    fn read_for_paging_pinned(
        &self,
        revision: &ObjectVersion,
    ) -> Result<(ObjectRecord, VersionHandle), ObjectError> {
        if let Some(probe) = &self.probe {
            probe.count("object_payload_read", 1);
        }
        let pin = self.retain_version(revision)?;
        Ok((pin.read()?, pin))
    }

    fn read_latest_for_paging_pinned(
        &self,
        id: &ObjectId,
    ) -> Result<(ObjectRecord, VersionHandle), ObjectError> {
        if let Some(probe) = &self.probe {
            probe.count("object_payload_read", 1);
        }
        let (version, data) = self.resident_entry(id, None)?;
        let pin = Self::pin_revision(
            ObjectVersion {
                id: id.clone(),
                version,
            },
            data,
        );
        Ok((pin.read()?, pin))
    }

    fn visit_latest_for_paging_pinned(
        &self,
        id: &ObjectId,
        visit: &mut dyn FnMut(&ObjectData) -> Result<(), ObjectError>,
    ) -> Result<VersionHandle, ObjectError> {
        if let Some(probe) = &self.probe {
            probe.count("object_payload_read", 1);
        }
        let (version, data) = self.resident_entry(id, None)?;
        // The immutable version owns the data throughout decoding, including
        // concurrent replacement or eviction. The row lock is already released.
        match &data.payload {
            MemoryPayload::Bytes(body) => visit(body)?,
            MemoryPayload::SharedBytes(shared) => visit(&shared.body)?,
            _ => visit(&data.try_to_data()?)?,
        }
        Ok(Self::pin_revision(
            ObjectVersion { id: id.clone(), version },
            data,
        ))
    }

    fn set_page_in_handler(&self, handler: PageInHandler) {
        self.state
            .with(|state| state.page_in_handler = Some(handler));
    }

    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let (_, data) = self.resident_entry(&revision.id, Some(revision.version))?;
        Ok(Self::pin_revision(revision.clone(), data))
    }

    fn pin_paging_image(&self, image: &AgentImage) -> Result<AgentImage, ObjectError> {
        let agent = <Self as ObjectStore>::retain_version(self, &image.agent.revision)?;
        let context = <Self as ObjectStore>::retain_version(self, &image.context.revision)?;
        Ok(image.with_version_leases(alloc::vec![agent, context]))
    }

    fn prepare_page_out_image(&self, image: &AgentImage) -> Result<AgentImage, ObjectError> {
        if self.state.with(|state| state.block_swap.is_some()) {
            // The pager writes the head first. Commit independent block backing
            // during eviction, so a failed head write leaves no reserved payloads.
            return Ok(image.with_blocks(Vec::new()));
        }
        Ok(image.with_blocks(
            self.blocks_to_save(image)?
                .into_iter()
                .map(|(hash, bytes)| (hash, bytes.to_vec()))
                .collect(),
        ))
    }

    fn page_out_image(&self, image: &AgentImage) -> Result<(), ObjectError> {
        // Preserve the owner's other readable revisions before releasing the working image.
        self.park_records(&image.agent.revision.id, true)?;
        let backing = self.state.with(|state| state.block_swap.clone());
        let mut saved = Vec::new();
        if let Some(backend) = backing {
            let (hashes, blocks): (Vec<_>, Vec<_>) =
                self.blocks_to_save(image)?.into_iter().unzip();
            let extents = backend.save_blocks(&blocks)?;
            if extents.len() != hashes.len() {
                return Err(ObjectError::Storage);
            }
            saved.extend(hashes.into_iter().zip(extents));
        }
        let mask =
            histories::bit(&image.agent.revision.id) | histories::bit(&image.context.revision.id);
        let result = self.with_collection(mask, |state| {
            for record in [&image.agent, &image.context] {
                let row = Self::image_row(state, &record.revision)?;
                // Initial hibernation already stored this rootless identity.
                // The image can take over its revision without faulting the bytes.
                if row.cold.is_none()
                    && !(record.revision == image.agent.revision && row.parked.is_some())
                {
                    row.data.upgrade().ok_or(ObjectError::NotFound)?;
                }
            }
            // Both exact revisions survived the unlocked writes. Competing
            // saves of the same immutable content may discard their duplicate backing.
            for (hash, extent) in saved {
                state.extents.entry(hash).or_insert(extent);
            }
            let old_agent = Self::resident_agent(state, &image.agent.revision.id);
            let target = &image.context.revision.id;
            let own = old_agent.as_ref().map_or(0, |head| {
                head.reference_parts().into_iter().flatten()
                    .filter(|r| &r.target == target)
                    .count()
            });
            let shared = state.resident_references.get(target).copied().unwrap_or(0) > own;
            for record in [&image.agent, &image.context] {
                let keep_resident = &record.revision.id == target && shared;
                let history = state
                    .histories
                    .get_mut(&record.revision.id)
                    .ok_or(ObjectError::NotFound)?;
                // The evicted Agent's own row revokes its pair. Other owners
                // which still hold this shared context can keep using it.
                if !keep_resident {
                    history.generation.invalidate();
                }
                if state.gc_enabled && !keep_resident {
                    // The swap image preserves the current revision. Historical
                    // revisions can survive eviction through external pins.
                    for older in history
                        .versions
                        .iter_mut()
                        .filter(|r| r.version != record.revision.version)
                    {
                        Self::release_row(&state.releases, older, true);
                    }
                    history.versions.retain(|r| {
                        r.version == record.revision.version
                            || r.cold.is_some()
                            || r.parked.is_some()
                            || r.data.strong_count() > 0
                    });
                }
                let row = history
                    .versions
                    .iter_mut()
                    .find(|row| row.version == record.revision.version)
                    .ok_or(ObjectError::NotFound)?;
                if row.cold.is_none() {
                    let data = row.data.upgrade();
                    let roots = data
                        .as_ref()
                        .map_or(&[][..], |d| d.reclaimable_blocks.as_slice());
                    let mut cold = ColdVersion::default();
                    if state.block_swap.is_some() {
                        // Transfer root ownership to the cold row, independently of which
                        // immutable payloads a sibling has already faulted back into RAM.
                        cold.blocks = roots.to_vec();
                        if state.gc_enabled {
                            for root in roots {
                                *state.root_counts.entry(*root).or_default() += 1;
                            }
                        }
                    } else {
                        let closure = Self::reachable(&state.links, roots);
                        cold.direct = (closure.len() != roots.len()).then(|| roots.to_vec());
                        cold.blocks = closure.into_iter().collect();
                    }
                    row.cold = Some(Box::new(cold));
                }
                let cold = row.cold.as_mut().expect("paged revision");
                if !cold.owners.contains(&image.agent.revision.id) {
                    cold.owners.push(image.agent.revision.id.clone());
                }
                if keep_resident {
                    if state.block_swap.is_none() {
                        Self::forget_cold_blocks(
                            &mut state.cold_blocks,
                            &mut state.links,
                            &state.blocks,
                            &cold.blocks,
                            &record.revision,
                        );
                    }
                    row.resident = Some(row.data.upgrade().ok_or(ObjectError::NotFound)?);
                } else {
                    if state.block_swap.is_none() {
                        for hash in &cold.blocks {
                            state
                                .cold_blocks
                                .entry(*hash)
                                .or_default()
                                .insert(record.revision.clone());
                        }
                    }
                    Self::release_row(&state.releases, row, state.gc_enabled);
                }
            }
            Self::refresh_paged_agent(state, &image.agent.revision.id, old_agent.as_deref());
            drop(old_agent);
            Self::collect_reclaimable_blocks(state);
            Ok(())
        });
        if result.is_ok() {
            self.bump(&image.agent.revision.id);
        }
        result
    }

    fn restore_page_in_image(&self, image: &AgentImage) -> Result<(), ObjectError> {
        let mut blocks = Vec::with_capacity(image.blocks.len());
        for (hash, bytes) in &image.blocks {
            if ContentHash::of(bytes) != *hash {
                return Err(ObjectError::Storage);
            }
            blocks.push((*hash, self.resident_or_copy_block(hash, bytes)?));
        }
        let mask =
            histories::bit(&image.agent.revision.id) | histories::bit(&image.context.revision.id);
        let result = self.with_collection(mask, |state| {
            for record in [&image.agent, &image.context] {
                let row = Self::image_row(state, &record.revision)?;
                let Some(cold) = &row.cold else { continue };
                if cold.blocks.iter().any(|hash| {
                    !image.blocks.iter().any(|(block, _)| block == hash) && !state.has_block(hash)
                }) {
                    return Err(ObjectError::NotFound);
                }
            }
            let old_agent = Self::resident_agent(state, &image.agent.revision.id);
            for (hash, bytes) in blocks {
                Self::insert_block(state, hash, bytes)?;
                if state.gc_enabled {
                    state.candidates.insert(hash);
                }
            }
            for record in [&image.agent, &image.context] {
                let history = state
                    .histories
                    .get_mut(&record.revision.id)
                    .ok_or(ObjectError::NotFound)?;
                let row = history
                    .versions
                    .iter_mut()
                    .find(|row| row.version == record.revision.version)
                    .ok_or(ObjectError::NotFound)?;
                let Some(cold) = &mut row.cold else { continue };
                if state.block_swap.is_none() {
                    Self::forget_cold_blocks(
                        &mut state.cold_blocks,
                        &mut state.links,
                        &state.blocks,
                        &cold.blocks,
                        &record.revision,
                    );
                }
                row.restore_resident(record, state.gc_enabled, &mut state.root_counts);
                let cold = row.cold.as_mut().expect("restored cold revision");
                cold.owners
                    .retain(|owner| owner != &image.agent.revision.id);
                if cold.owners.is_empty() {
                    if state.block_swap.is_some() && state.gc_enabled {
                        for root in &cold.blocks {
                            Self::release_root(
                                &mut state.root_counts,
                                &mut state.candidates,
                                *root,
                            );
                        }
                    }
                    row.cold = None;
                }
            }
            Self::refresh_paged_agent(state, &image.agent.revision.id, old_agent.as_deref());
            drop(old_agent);
            Self::collect_reclaimable_blocks(state);
            Ok(())
        });
        if result.is_ok() {
            self.bump(&image.agent.revision.id);
        }
        result
    }

    fn latest_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.row(id).with(|state| Self::latest_version(state, id))
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        let result = self.with_resident_rows(&[(id, None, true)], RowScope::Collection, |state| {
            let history = state.histories.get_mut(id).ok_or(ObjectError::NotFound)?;
            if history.deleted {
                return Err(ObjectError::NotFound);
            }
            Self::delete_history(state, id);
            Self::collect_reclaimable_blocks(state);
            Ok(())
        });
        if result.is_ok() {
            self.bump(id);
        }
        result
    }

    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        // Capture all heads at one point. The public ordering only needs the
        // captured IDs, so comparing them need not stop unrelated shard readers.
        let mut rows: Vec<_> = self.with_graph(histories::ALL, |state| {
            state
                .histories
                .kind(kind)
                .map(|(random, version)| ObjectVersion {
                    id: ObjectId {
                        kind: kind.into(),
                        random,
                    },
                    version,
                })
                .collect()
        });
        rows.sort_unstable_by_key(|row| row.id.random);
        Ok(rows)
    }

    fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash::of(bytes);
        let data = self.resident_or_copy_block(&hash, bytes)?;
        self.publish_permanent(hash, data)
    }

    fn put_owned_block(&self, bytes: Vec<u8>) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash::of(&bytes);
        self.publish_permanent(hash, ResidentBlock::from_owned(bytes)?)
    }

    fn put_reclaimable_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash::of(bytes);
        let data = self.resident_or_copy_block(&hash, bytes)?;
        self.state.with(|state| {
            Self::insert_block(state, hash, data)?;
            if state.gc_enabled {
                state.candidates.insert(hash);
            }
            Ok(hash)
        })
    }

    fn put_reclaimable_block_pinned(
        &self,
        bytes: &[u8],
    ) -> Result<(ContentHash, Arc<dyn core::any::Any + Send + Sync>), ObjectError> {
        self.stage_block(bytes, &[])
    }

    fn linked_blocks(&self) -> Option<&dyn iface_object::LinkedBlocks> {
        Some(self)
    }

    fn collect_evicted_blocks(&self, image: &AgentImage) -> usize {
        let mask =
            histories::bit(&image.agent.revision.id) | histories::bit(&image.context.revision.id);
        self.with_collection(mask, |state| {
            if state.block_swap.is_some() {
                // Drop warm block bytes only after the pager has committed the image and
                // released its pins. A failed write/eviction leaves its readers warm.
                let mut roots = Vec::new();
                for record in [&image.agent, &image.context] {
                    if let Some(row) = state
                        .histories
                        .hot(&record.revision.id)
                        .and_then(|history| history.row(Some(record.revision.version)))
                        && let Some(cold) = &row.cold
                        && cold.owners.contains(&image.agent.revision.id)
                    {
                        roots.extend_from_slice(&cold.blocks);
                    }
                }
                let mut bytes = 0;
                for hash in Self::reachable(&state.links, &roots) {
                    if state.extents.contains_key(&hash)
                        && let Some(block) = state.blocks.remove(&hash)
                    {
                        bytes += block.len();
                    }
                }
                Self::collect_reclaimable_blocks(state);
                bytes
            } else {
                let hashes: BTreeSet<_> = image.blocks.iter().map(|(hash, _)| *hash).collect();
                Self::collect_blocks(state, |hash| hashes.contains(hash))
            }
        })
    }

    fn collect_reclaimable_blocks(&self) {
        self.with_collection(0, Self::collect_reclaimable_blocks);
    }

    fn collect_after_version_release(&self) {
        // Live revisions produce no retirement notice. A burst of snapshot
        // drops must not make each reader lock and scan the shared block graph.
        // The idle sweep and subsequent block lookups service any backlog.
        self.sweep_pin_releases();
    }

    fn sweep_pin_releases(&self) -> usize {
        if !self.releases.pending() {
            return 0;
        }
        const BATCH: usize = 64;
        self.with_release_batch(
            0,
            if self.releases.queued() > BATCH {
                4 * BATCH
            } else {
                BATCH
            },
            |state, n| {
                let edge_count = state.release_edges.as_ref().map_or(0, |(edges, next)| edges.len() - next);
                let budget = if state.released.len().saturating_add(edge_count) > BATCH {
                    4 * BATCH
                } else {
                    BATCH
                };
                Self::collect_released(state, budget);
                n
            },
        )
    }

    fn resident_block_bytes(&self, hash: ContentHash) -> Option<usize> {
        self.finish_pin_releases();
        Some(self.state.with(|s| s.blocks.get(&hash).map_or(0, |block| block.len())))
    }

    fn shared_block(&self, hash: ContentHash) -> Result<Arc<ResidentBlock>, ObjectError> {
        self.page_in_block_if_swapped(hash)
    }

    fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.page_in_block_if_swapped(hash)?.try_to_vec()
    }
}

impl<L: Locked<MemoryState> + Send + Sync> iface_object::LinkedBlocks for MemoryStore<L> {
    fn put_linked_block_pinned(
        &self,
        bytes: &[u8],
        children: &[ContentHash],
    ) -> Result<(ContentHash, Arc<dyn core::any::Any + Send + Sync>), ObjectError> {
        self.stage_block(bytes, children)
    }
}

impl<L: Locked<MemoryState> + Send + Sync> AtomicWrites for MemoryStore<L> {
    fn replace_many(&self, updates: Vec<(ObjectVersion, ObjectData)>) -> Result<(), ObjectError> {
        if updates.is_empty() {
            return Ok(());
        }
        let (targets, payloads): (Vec<_>, Vec<_>) = updates.into_iter().unzip();
        let mut ids = BTreeSet::new();
        for target in &targets {
            if !ids.insert(&target.id) {
                return Err(ObjectError::InvalidData);
            }
        }
        let rows: Vec<_> = targets
            .iter()
            .map(|target| (&target.id, Some(target.version), true))
            .collect();
        let result = self.with_resident_rows(&rows, RowScope::Versions, |state| {
            for target in &targets {
                Self::matches_latest(state, target)?;
                target
                    .version
                    .checked_add(1)
                    .ok_or(ObjectError::Exhausted)?;
            }
            for (target, data) in targets.iter().zip(payloads) {
                let id = &target.id;
                let next = target.version + 1;
                let gc_enabled = state.gc_enabled;
                let history = state.histories.get_mut(id).expect("validated target");
                debug_assert_eq!(history.next_version.checked_add(1), Some(next));
                Self::append_version(
                    &state.releases,
                    history,
                    id,
                    &mut state.resident_references,
                    MemoryVersion {
                        retirement: Default::default(),
                        payload: MemoryPayload::Bytes(data),
                        reclaimable_blocks: Vec::new(),
                    },
                    gc_enabled,
                )
                .expect("validated version sequence");
            }
            Ok(())
        });
        if result.is_ok() {
            self.bump(&targets[0].id);
        }
        result
    }
}
