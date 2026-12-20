use alloc::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    vec::Vec,
};
use iface_object::{
    ByteBacking, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
    Objects, TypeProvider, Version, VersionHandle,
};
use iface_platform::Locked;

use crate::cache::RegionEntry;
use crate::{
    BindingSnapshot, BindingTable, EnvironmentState, TRIAL_REGION_KIND, region::source_revision,
    table::SharedFileVersion,
};

pub const ENVIRONMENT_KIND: &str = "environment";

/// Acquiring a private file changes only the links following the binding table.
struct SavedBindings {
    bytes: Vec<u8>,
    references: Vec<iface_object::Reference>,
    file_versions: Arc<Vec<ObjectVersion>>,
}

impl iface_object::ImmutableRegionBytes for SavedBindings {
    fn as_bytes(&self) -> &[u8] { &self.bytes }
    fn reference_prefix(&self) -> &[iface_object::Reference] { &self.references }
}

pub(crate) struct SavedHead {
    pub(crate) version: Version,
    bindings: Weak<SavedBindings>,
    pub(crate) owners: Arc<Vec<iface_object::Reference>>,
    file_versions: Arc<Vec<ObjectVersion>>,
}

enum CheckedRecord {
    Ordinary(Vec<SharedFileVersion>),
    Shared(Arc<SavedBindings>),
}

impl CheckedRecord {
    /// Keep the ownership suffix in the record and move its validated binding
    /// prefix to the immutable body. Large mounted tables need only one prefix.
    fn take_binding_references(data: &mut ObjectData, count: usize) -> Result<Vec<iface_object::Reference>, ObjectError> {
        if count == 0 { return Ok(Vec::new()); }
        let mut owners = Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut owners, data.references.len() - count)
            .map_err(|_| ObjectError::OutOfMemory)?;
        owners.extend(data.references.drain(count..));
        Ok(core::mem::replace(&mut data.references, owners))
    }

    fn environment(data: &mut ObjectData, prior: Option<Arc<SavedBindings>>) -> Result<Self, ObjectError> {
        if let Some(prior) = prior
            && data.bytes == prior.bytes && data.references.starts_with(&prior.references)
        {
            let count = prior.references.len();
            crate::snapshot::check_ownership_links(&data.references[count..])?;
            Self::take_binding_references(data, count)?;
            drop(core::mem::take(&mut data.bytes));
            return Ok(Self::Shared(prior));
        }
        let (snapshot, count) = BindingSnapshot::decode_with_reference_count(data)?;
        // A trial can acquire an ownership suffix on its very first write, even
        // when the saved table is small and initially owns no private files.
        if data.bytes.len() < 64 * 1024 && snapshot.trial_copies.is_none() && count == data.references.len() {
            return Ok(Self::Ordinary(snapshot.shared_files));
        }
        let mut versions = Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut versions, snapshot.shared_files.len())
            .map_err(|_| ObjectError::OutOfMemory)?;
        versions.extend(snapshot.shared_files.into_iter().map(|file| file.source));
        let bindings = SavedBindings {
            bytes: core::mem::take(&mut data.bytes),
            references: Self::take_binding_references(data, count)?,
            file_versions: Arc::try_new(versions).map_err(|_| ObjectError::OutOfMemory)?,
        };
        Ok(Self::Shared(Arc::try_new(bindings).map_err(|_| ObjectError::OutOfMemory)?))
    }
}

// Pin resolution and the subsequent registry admission both need a live head.
// A store stamp covers writes and deletion. A store without one
// validates each request directly. The stamp is taken before the lookup.
pub(crate) fn region_head<L: Locked<EnvironmentState>>(
    store: &dyn ObjectStore,
    state: &L,
    id: &ObjectId,
) -> Result<Version, ObjectError> {
    let Some(epoch) = store.revision_epoch() else {
        return store.latest_version(id);
    };
    if let Some(version) = state.with(|s| s.regions.head(id, epoch)) {
        return Ok(version);
    }
    let version = store.latest_version(id)?;
    state.with(|s| s.regions.remember_head(id, version, epoch));
    Ok(version)
}

pub(crate) struct StoredType<L> {
    pub(crate) binding_observer: crate::component::BindingObserver,
    pub(crate) objects: Weak<dyn Objects>,
    pub(crate) clock: Arc<dyn iface_platform::Clock>,
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) state: Arc<L>,
    pub(crate) kind: &'static str,
}

// A page lease may materialize a descriptor directly through the byte backing.
// Once that admission ends, release the old head's sources if it was replaced.
struct DescriptorLease<L: Locked<EnvironmentState>> {
    revision: ObjectVersion,
    _sources: Arc<[VersionHandle]>,
    state: Weak<L>,
    store: Arc<dyn ObjectStore>,
}

impl<L: Locked<EnvironmentState>> Drop for DescriptorLease<L> {
    fn drop(&mut self) {
        if self.store.latest_version(&self.revision.id)
            .is_ok_and(|v| v > self.revision.version)
            && let Some(state) = self.state.upgrade()
        {
            state.with(|s| s.release_descriptor(&self.revision));
        }
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync> StoredType<L> {
    // Page-backed revisions expose references alongside their shared page list.
    // The version handle remains readable even if deletion raced this lookup.
    fn descriptor_data(&self, row: &VersionHandle) -> Result<Option<ObjectData>, ObjectError> {
        match self.store.read_pages(row.revision()) {
            Ok(record) if record.references.is_empty() => Ok(None),
            Ok(record) => Ok(Some(record.into_data())),
            Err(ObjectError::Unsupported | ObjectError::NotFound) => {
                let data = row.read()?.data;
                Ok((!data.references.is_empty()).then_some(data))
            }
            Err(e) => Err(e),
        }
    }

    fn file_sources<'a>(
        &self, id: &ObjectId, files: impl ExactSizeIterator<Item = &'a ObjectVersion> + Clone,
    ) -> Result<Option<Arc<[VersionHandle]>>, ObjectError> {
        if files.len() == 0 {
            return Ok(None);
        }
        // An unchanged logical file still needs its exact revision pinned.
        // A previous snapshot of this environment already owns those pins.
        let tables = self.state.with(|s| s.tables.clone());
        let matches = |pins: &[VersionHandle]| {
            pins.iter().map(VersionHandle::revision).eq(files.clone())
        };
        // A live capture already pinned the exact sources for this write.
        // Other writes can reuse a previously admitted descriptor if it matches.
        if let Some(live) = tables.get(id)
            && let Some(pins) = live.captured_sources.with(|slot| slot.as_ref().and_then(Weak::upgrade))
            && matches(&pins)
        {
            return Ok(Some(pins));
        }
        if let Some(pins) = self.state.with(|s| s.sources.get(id).map(|(_, pins)| pins.clone()))
            && matches(&pins)
        {
            return Ok(Some(pins));
        }
        let objects = self.objects.upgrade().ok_or(ObjectError::Storage)?;
        let handles = files.map(|revision| objects.retain_version(revision))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(handles.into()))
    }

    // Retain the entire source of a nested COW descriptor before publishing it.
    // Existing descriptors already own these rows; cloning a handle shares its pin.
    fn descriptor_sources(
        &self,
        data: &ObjectData,
    ) -> Result<Option<Arc<[VersionHandle]>>, ObjectError> {
        if self.kind != TRIAL_REGION_KIND || data.references.is_empty() {
            return Ok(None);
        }
        let mut source = source_revision(data).map_err(|_| ObjectError::InvalidData)?;
        let mut handles = Vec::new();
        let mut seen = BTreeSet::new();
        while source.id.kind == TRIAL_REGION_KIND {
            if !seen.insert((source.id.clone(), source.version)) {
                return Err(ObjectError::InvalidData);
            }
            let row = self.store.retain_version(&source)?;
            let (known, direct) = self.state.with(|s| {
                (s.descriptor(&source), s.regions.direct(&source.id, source.version))
            });
            if let Some(known) = known {
                // Share the parent's pins across siblings and nested trials.
                handles.push(row.with_lease(Arc::new(known)));
                return Ok(Some(handles.into()));
            }
            if direct {
                handles.push(row);
                return Ok(Some(handles.into()));
            }
            let data = self.descriptor_data(&row)?;
            handles.push(row);
            let Some(data) = data else {
                return Ok(Some(handles.into()));
            };
            source = source_revision(&data).map_err(|_| ObjectError::InvalidData)?;
        }
        let objects = self.objects.upgrade().ok_or(ObjectError::Storage)?;
        handles.push(objects.retain_version(&source)?);
        Ok(Some(handles.into()))
    }

    fn checked_record(&self, id: &ObjectId, data: &mut ObjectData, prototype: bool) -> Result<CheckedRecord, ObjectError> {
        if id.kind != self.kind { return Err(ObjectError::InvalidData); }
        if prototype { return Ok(CheckedRecord::Ordinary(Vec::new())); }
        if self.kind == ENVIRONMENT_KIND {
            let prior = self.state.with(|s| s.saved_bindings.get(id).and_then(|head| head.bindings.upgrade()));
            return CheckedRecord::environment(data, prior);
        }
        if !data.references.is_empty() {
            let source = source_revision(data).map_err(|_| ObjectError::InvalidData)?;
            if source.id == *id || source.version == 0 {
                return Err(ObjectError::InvalidData);
            }
        }
        Ok(CheckedRecord::Ordinary(Vec::new()))
    }

    fn write(&self, id: &ObjectId, data: ObjectData, checked: CheckedRecord) -> Result<Version, ObjectError> {
        let sources = if self.kind == ENVIRONMENT_KIND {
            match &checked {
                CheckedRecord::Ordinary(files) => self.file_sources(id, files.iter().map(|file| &file.source))?,
                CheckedRecord::Shared(bindings) => self.file_sources(id, bindings.file_versions.iter())?,
            }
        } else {
            self.descriptor_sources(&data)?
        };
        let version = if let CheckedRecord::Shared(bindings) = checked {
            let weak = Arc::downgrade(&bindings);
            let file_versions = bindings.file_versions.clone();
            let owners = Arc::try_new(data.references).map_err(|_| ObjectError::OutOfMemory)?;
            let version = self.store.write_immutable_region_shared(id, bindings, owners.clone())?;
            self.state.with(|s| s.saved_bindings.insert(id.clone(), SavedHead { version, bindings: weak, owners, file_versions }));
            version
        } else if self.kind == TRIAL_REGION_KIND {
            self.store.write_region(id, data)?
        } else {
            let version = self.store.write(id, data)?;
            if self.kind == ENVIRONMENT_KIND {
                self.state.with(|s| s.saved_bindings.remove(id));
            }
            version
        };
        if self.kind == TRIAL_REGION_KIND || self.kind == ENVIRONMENT_KIND {
            self.state.with(|s| match sources {
                Some(handles) => s.sources.insert(id.clone(), (version, handles)),
                None => s.sources.remove(id),
            });
        }
        Ok(version)
    }

    fn insert_bytes(
        &self,
        id: &ObjectId,
        changes: iface_environment::region_insert::Insertions<'_>,
    ) -> Result<Version, ObjectError> {
        use iface_object::{ObjectVersion, PAGE_SIZE, PageRecord, RegionPages};
        let revision = ObjectVersion {
            id: id.clone(),
            version: changes.base,
        };
        if self.store.latest_version(id)? != revision.version {
            return Err(ObjectError::Conflict);
        }
        let record = match self.store.read_pages(&revision) {
            Ok(record) => record,
            Err(ObjectError::Unsupported) => {
                let old = self.store.read(id, Some(revision.version))?.data;
                PageRecord {
                    pages: RegionPages::try_from_bytes(&old.bytes)?,
                    references: old.references,
                }
            }
            Err(error) => return Err(error),
        };
        if !record.references.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        let old = record.pages;
        let first_page = changes.parts[0].0 / PAGE_SIZE;
        let old_len = old.len();
        if changes.parts.last().unwrap().0 > old_len {
            return Err(ObjectError::InvalidData);
        }
        let prefix_len = first_page * PAGE_SIZE;
        let len = changes.parts.iter().try_fold(old_len, |len, (_, bytes)|
            len.checked_add(bytes.len()).ok_or(ObjectError::Exhausted))?;
        let mut pages = alloc::vec::Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut pages, len.div_ceil(PAGE_SIZE))
            .map_err(|_| ObjectError::OutOfMemory)?;
        pages.extend_from_slice(&old.pages()[..first_page]);
        let mut tail = alloc::vec::Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut tail, len - prefix_len)
            .map_err(|_| ObjectError::OutOfMemory)?;
        let mut cursor = prefix_len;
        let mut copy_old = |end: usize, tail: &mut alloc::vec::Vec<u8>| {
            while cursor < end {
                let at = cursor % PAGE_SIZE;
                let n = (end - cursor).min(PAGE_SIZE - at);
                let page = &old.pages()[cursor / PAGE_SIZE];
                tail.extend((at..at + n).map(|index| page.byte(index)));
                cursor += n;
            }
        };
        for (offset, bytes) in changes.parts {
            copy_old(offset, &mut tail);
            tail.extend_from_slice(bytes);
        }
        copy_old(old_len, &mut tail);
        for part in tail.chunks(PAGE_SIZE) {
            pages.push(RegionPages::sealed_from_bytes(part)?);
        }
        let mut dirty = alloc::vec::Vec::new();
        iface_platform::user_memory::try_reserve_exact(&mut dirty, pages.len() - first_page)
            .map_err(|_| ObjectError::OutOfMemory)?;
        dirty.extend(first_page..pages.len());
        let next = PageRecord {
            pages: RegionPages::from_pages(len, pages.into())?,
            references: alloc::vec![],
        };
        let version = match self
            .store
            .replace_dirty_pages(&revision, &revision, &next, &dirty)
        {
            Err(ObjectError::Unsupported) => self.store.write(id, ObjectData {
                bytes: next.pages.try_to_bytes()?,
                references: next.references,
            })?,
            result => result?,
        };
        self.state.with(|s| {
            s.regions.remember_direct(&ObjectVersion {
                id: id.clone(),
                version,
            })
        });
        Ok(version)
    }

}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> TypeProvider for StoredType<L> {
    fn byte_backing(&self, target: &ObjectVersion, _: &ObjectVersion) -> Option<ByteBacking<'_>> {
        (self.kind == TRIAL_REGION_KIND && target.id.kind == TRIAL_REGION_KIND)
            .then(|| ByteBacking::Stored(self.store.clone()))
    }
    fn kind(&self) -> &str {
        self.kind
    }
    fn create(&self, id: &ObjectId, mut data: ObjectData) -> Result<Version, ObjectError> {
        let _provider = iface_environment::timing::scope(
            iface_environment::timing::Phase::ProviderCreate, || self.clock.now_ns(),
        );
        let prototype = if self.kind == ENVIRONMENT_KIND && id.kind == ENVIRONMENT_KIND {
            self.state.with(|s| {
                s.prototype
                    .as_ref()
                    .filter(|(_, bytes)| bytes == &data)
                    .map(|(slots, _)| slots.clone())
            })
        } else {
            None
        };
        let checked = self.checked_record(id, &mut data, prototype.is_some())?;
        self.store.ensure_absent(id)?;
        let entry = (self.kind == TRIAL_REGION_KIND).then(|| RegionEntry::new(id, &data));
        let write = iface_environment::timing::scope(
            iface_environment::timing::Phase::ProviderWrite,
            || self.clock.now_ns(),
        );
        let version = self.write(id, data, checked)?;
        drop(write);
        if let Some(slots) = prototype {
            // Creation is serialized by the object manager. This snapshot only
            // contains kernel builtins and has no external references to reopen.
            self.state.with(|s| {
                if s.tables.get(id).is_none() {
                    s.tables.insert(
                        id,
                        Arc::new(crate::component::LiveTable::new(
                            BindingTable::with_builtins(slots),
                        )),
                    );
                }
            });
        }
        if let Some(entry) = entry {
            self.state.with(|s| s.regions.remember(entry, version));
        }
        Ok(version)
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        if self.kind != TRIAL_REGION_KIND {
            return self.store.read(id, version);
        }
        let head = region_head(self.store.as_ref(), self.state.as_ref(), id)?;
        let wanted = version.unwrap_or(head);
        if wanted == head
            && let Some(data) = self.state.with(|s| s.regions.read(id, wanted))
        {
            return Ok(ObjectRecord {
                revision: ObjectVersion {
                    id: id.clone(),
                    version: wanted,
                },
                data: ObjectData::try_copy(&data.bytes, &data.references)?,
            });
        }
        let record = self.store.read_for_paging(&ObjectVersion {
            id: id.clone(),
            version: wanted,
        })?;
        if wanted == head {
            let entry = RegionEntry::new(id, &record.data);
            self.state.with(|s| s.regions.remember(entry, wanted));
        }
        Ok(record)
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let row = self.store.retain_version(revision)?;
        if self.kind == ENVIRONMENT_KIND {
            let (known, files) = self.state.with(|s| {
                let files = s.saved_bindings.get(&revision.id)
                    .filter(|head| head.version == revision.version)
                    .map(|head| head.file_versions.clone());
                (s.descriptor(revision), files)
            });
            let sources = match (known, files) {
                (Some(handles), _) => Some(handles),
                (None, Some(files)) => self.file_sources(&revision.id, files.iter())?,
                (None, None) => {
                    let data = row.read()?.data;
                    if BindingSnapshot::stores_file_versions(&data.bytes) {
                        let snapshot = BindingSnapshot::decode(&data)?;
                        self.file_sources(&revision.id, snapshot.shared_files.iter().map(|file| &file.source))?
                    } else {
                        None
                    }
                }
            };
            return Ok(match sources {
                Some(handles) => row.with_lease(Arc::new(handles)),
                None => row,
            });
        }
        if self.kind != TRIAL_REGION_KIND {
            return Ok(row);
        }
        let (known, direct) = self.state.with(|s| {
            (s.descriptor(revision), s.regions.direct(&revision.id, revision.version))
        });
        if direct {
            return Ok(row);
        }
        let sources = match known {
            Some(sources) => Some(sources),
            // This may be a historical descriptor or a concurrent first publication.
            None => match self.descriptor_data(&row)? {
                Some(data) => self.descriptor_sources(&data)?,
                None => None,
            },
        };
        if let Some(sources) = sources {
            let lease = DescriptorLease {
                revision: revision.clone(),
                _sources: sources,
                state: Arc::downgrade(&self.state),
                store: self.store.clone(),
            };
            return Ok(row.with_lease(Arc::new(lease)));
        }
        Ok(row)
    }
    fn update(&self, id: &ObjectId, mut data: ObjectData) -> Result<Version, ObjectError> {
        if self.kind == TRIAL_REGION_KIND && self.state.with(|s| s.sealed_input(id)) {
            return Err(ObjectError::Conflict);
        }
        if self.kind == TRIAL_REGION_KIND
            && let Some(inserts) = iface_environment::region_insert::decode(id, &data)?
        {
            return self.insert_bytes(id, inserts);
        }
        let checked = self.checked_record(id, &mut data, false)?;
        self.store.latest_version(id)?;
        // This is the saved version. Saving an executing environment must not
        // replace its live table or drop edits pending at its next boundary.
        self.write(id, data, checked)
    }
    fn replace_reference_suffix(
        &self, id: &ObjectId, expected: Version, references: Vec<iface_object::Reference>,
    ) -> Result<Version, ObjectError> {
        if self.kind != ENVIRONMENT_KIND || id.kind != self.kind {
            return Err(ObjectError::Unsupported);
        }
        if self.store.latest_version(id)? != expected { return Err(ObjectError::Conflict); }
        let (resident, old_owners, file_versions) = self.state.with(|s| s.saved_bindings.get(id)
            .filter(|head| head.version == expected)
            .map(|head| (head.bindings.upgrade(), head.owners.clone(), head.file_versions.clone())))
            .ok_or(ObjectError::Unsupported)?;
        crate::snapshot::check_ownership_links(&references)?;
        // An evicting or copying store may have dropped the in-memory body. The
        // exact revision already passed validation. Recover its immutable prefix
        // without decoding its slots or rebuilding its path and target indexes.
        let bindings = if let Some(body) = resident {
            body
        } else {
            let record = self.store.read(id, Some(expected))?;
            if record.revision.version != expected || &record.revision.id != id
                || !record.data.references.ends_with(&old_owners)
            {
                return Err(ObjectError::InvalidData);
            }
            let ObjectData { bytes, mut references } = record.data;
            references.truncate(references.len() - old_owners.len());
            Arc::try_new(SavedBindings { bytes, references, file_versions }).map_err(|_| ObjectError::OutOfMemory)?
        };
        self.write(id, ObjectData { bytes: Vec::new(), references }, CheckedRecord::Shared(bindings))
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        if self.kind != ENVIRONMENT_KIND {
            self.store.delete(id)?;
            self.state.with(|s| {
                s.regions.forget(id);
                s.input_guards.remove(id);
                s.sources.remove(id)
            });
            return Ok(());
        }
        let live = self.state.with(|s| {
            if !s.deleting.insert(id.clone()) {
                return Err(ObjectError::Conflict);
            }
            let live = s.tables.get(id);
            if let Some(live) = &live {
                live.invalidate_link_observer();
                live.closed
                    .store(true, core::sync::atomic::Ordering::Release);
                live.generation
                    .fetch_add(1, core::sync::atomic::Ordering::Release);
            }
            Ok(live)
        })?;
        if live.is_some() && let Some(observer) = self.binding_observer.get() { observer(id); }
        // Complete any admitted table edit before removing the current revision.
        let open = live
            .as_ref()
            .map(|live| {
                live.table.with(|table| {
                    table
                        .open_names()
                        .map(|name| crate::component::condition(id, name))
                        .collect()
                })
            })
            .unwrap_or_default();
        let result = self.store.delete(id);
        if result.is_ok() {
            self.state.with(|s| s.sources.remove(id));
        }
        self.state.with(|state| {
            state.deleting.remove(id);
            if result.is_ok() {
                state.forget(id, open);
            } else if let Some(live) = &live {
                live.closed
                    .store(false, core::sync::atomic::Ordering::Release);
            }
        });
        result
    }
    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        if id.kind != self.kind {
            return Err(ObjectError::NotFound);
        }
        self.store.latest_version(id)
    }

    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.store.list(self.kind())
    }
}

#[cfg(test)]
mod saved_binding_tests {
    use super::*;
    use iface_environment::{Region, Target, TargetKind};
    use iface_object::{ObjectId, Reference, ReferenceKind};

    #[test]
    fn ownership_edits_share_only_the_verified_binding_data() {
        let mut table = BindingTable::default();
        let slot = table.declare("tool", TargetKind::Region, Some("/tool")).unwrap();
        let source = ObjectId { kind: iface_environment::TOOL_VOLUME_FILE_KIND.into(), random: 1 };
        table.bind(slot, Target::Region(Region { object: source, offset: 0, length: 4 })).unwrap();
        let mut snapshot = table.save();
        snapshot.trial_copies = Some(Default::default());
        let initial = snapshot.encode().unwrap();
        let CheckedRecord::Shared(prior) = CheckedRecord::environment(&mut initial.clone(), None).unwrap()
            else { panic!("trial table requires a shareable binding body") };
        let owner = Reference {
            kind: ReferenceKind::Strong, target: ObjectId { kind: TRIAL_REGION_KIND.into(), random: 2 },
        };
        let mut updated = initial.clone();
        updated.references.push(owner.clone());
        let CheckedRecord::Shared(reused) = CheckedRecord::environment(&mut updated.clone(), Some(prior.clone())).unwrap()
            else { panic!("ownership update lost the binding body") };
        assert!(Arc::ptr_eq(&prior, &reused));

        for invalid in [owner, initial.references[0].clone()] {
            let mut bad = updated.clone();
            bad.references.push(invalid);
            assert!(matches!(CheckedRecord::environment(&mut bad, Some(prior.clone())), Err(ObjectError::InvalidData)));
        }
        updated.references[0].target.random = 3;
        let CheckedRecord::Shared(changed) = CheckedRecord::environment(&mut updated, Some(prior.clone())).unwrap()
            else { panic!("rebound trial table requires a shareable binding body") };
        assert!(!Arc::ptr_eq(&prior, &changed));
        assert_ne!(prior.references, changed.references);
        let mut corrupt = initial;
        corrupt.bytes[0] = 0;
        assert!(matches!(CheckedRecord::environment(&mut corrupt, Some(prior)), Err(ObjectError::InvalidData)));
    }
}
