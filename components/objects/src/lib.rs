#![no_std]
#![feature(allocator_ext)]
#![forbid(unsafe_code)]

//! The registry reserves object IDs and orders operations on each ID. Providers
//! own their records and run outside the registry lock. Changes are drained
//! after publication so receivers may consult or update the registry.

extern crate alloc;

mod leases;
mod memory;
mod operations;
mod pages;
mod pins;
mod program;
mod stored;
pub use memory::{Histories, MemoryType};
pub use program::{LaunchProgram, ProgramRegistry};
pub use stored::StoredType;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_object::{
    ChangeSink, ObjectChange, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore,
    ObjectVersion, Objects, TypeProvider, Version, VersionHandle,
};
use iface_platform::{Entropy, Locked};

#[derive(Default)]
pub struct Registry {
    providers: BTreeMap<String, Arc<dyn TypeProvider>>,
    issued: BTreeMap<String, BTreeSet<u128>>,
    borrowed: leases::Leases,
    on_borrow_release: Option<BorrowRelease>,
    recent_operation: Option<(ObjectId, Arc<operation_order::OperationQueue>)>,
    operations: BTreeMap<ObjectId, Arc<operation_order::OperationQueue>>,
    type_operations: BTreeMap<String, Arc<operation_order::OperationQueue>>,
    page_group_epoch: u64,
    publishing: BTreeMap<ObjectId, Version>,
    pending: VecDeque<ObjectChange>,
    delivering: bool,
}

impl Registry {
    fn provider_handle(&self, kind: &str) -> Result<&Arc<dyn TypeProvider>, ObjectError> {
        self.providers.get(kind).ok_or(ObjectError::UnknownType)
    }
}

pub type BorrowRelease = Arc<dyn Fn(&ObjectId, &ObjectId) + Send + Sync>;

pub struct Manager<L> {
    registry: L,
    entropy: Arc<dyn Entropy>,
    changes: Arc<dyn ChangeSink>,
    probe: Option<Arc<dyn ObjectStore>>,
    waiter: Option<Arc<dyn iface_object::CompletionWait>>,
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    pub fn on_borrow_release(&self, callback: BorrowRelease) {
        self.registry.with(|r| r.on_borrow_release = Some(callback));
    }
    pub fn new(
        entropy: Arc<dyn Entropy>,
        changes: Arc<dyn ChangeSink>,
        lock: impl FnOnce(Registry) -> L,
    ) -> Self {
        Self {
            registry: lock(Registry::default()),
            entropy,
            changes,
            probe: None,
            waiter: None,
        }
    }

    pub fn with_completion_wait(mut self, waiter: Arc<dyn iface_object::CompletionWait>) -> Self {
        self.waiter = Some(waiter);
        self
    }

    pub fn with_probe(mut self, store: Arc<dyn ObjectStore>) -> Self {
        self.probe = Some(store);
        self
    }

    // Report after the provider has left its per-object queue. A change
    // receiver may synchronously read or update that very object.
    fn mutate<T>(
        &self,
        operation: impl FnOnce(&mut dyn FnMut(ObjectChange)) -> Result<T, ObjectError>,
    ) -> Result<T, ObjectError> {
        if let Some(sink) = self.changes.staged() {
            // The provider can yield while it commits. Retain only this call's
            // rows, so another carrier cannot deliver them in its own open group.
            let mut first = None;
            let mut rest = Vec::new();
            let result = operation(&mut |change| {
                let change = sink.reserve(change);
                if first.is_none() {
                    first = Some(change);
                } else {
                    rest.push(change);
                }
            });
            let mut notices = Vec::new();
            for change in first.into_iter().chain(rest) {
                match change {
                    iface_object::ReservedChange::AfterUnlock(change) => sink.stage(change, Vec::new()),
                    iface_object::ReservedChange::Grouped => {}
                    iface_object::ReservedChange::Publish(publish) => publish(&mut notices),
                }
            }
            for notify in notices { notify(); }
            return result;
        }
        self.changes.begin_batch();
        let result = operation(&mut |change| self.registry.with(|r| r.pending.push_back(change)));
        let drain = self.registry.with(|registry| {
            let drain = !registry.delivering && !registry.pending.is_empty();
            if drain {
                registry.delivering = true;
            }
            drain
        });
        if drain {
            while let Some(change) = self.registry.with(|registry| {
                let next = registry.pending.pop_front();
                if next.is_none() {
                    registry.delivering = false;
                }
                next
            }) {
                self.changes.changed(change);
            }
        }
        self.changes.end_batch();
        result
    }
}

impl<L: Locked<Registry> + Send + Sync> Objects for Manager<L> {
    fn region_pages(
        &self,
        revision: &ObjectVersion,
    ) -> Result<iface_object::RegionPages, ObjectError> {
        self.page_provider(revision)?.read_only_pages(revision)
    }

    fn read_active_region(&self, object: &ObjectId, offset: usize, dst: &mut [u8]) -> Result<bool, ObjectError> {
        let region = self.registry.with(|r| r.borrowed.live_region(object));
        if let Some(region) = region {
            region.read_range(offset, dst)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn begin_atomic_pages(
        self: Arc<Self>,
        pins: &[iface_object::BytePin],
        holder: Option<&ObjectId>,
    ) -> Result<iface_object::AtomicPageAdmission, ObjectError>
    where
        Self: 'static,
    {
        self.atomic_pages(pins, holder)
    }
    fn borrow_pages(
        self: Arc<Self>,
        pin: &iface_object::BytePin,
    ) -> Result<Box<dyn iface_object::RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        self.lease_pages(pin, None)
    }
    fn borrow_pages_for(
        self: Arc<Self>,
        pin: &iface_object::BytePin,
        holder: &ObjectId,
    ) -> Result<Box<dyn iface_object::RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        self.lease_pages(pin, Some(holder))
    }
    fn commit_page_leases(
        &self,
        writes: &mut [iface_object::LeaseWrite<'_>],
    ) -> Result<(), ObjectError>
    where
        Self: 'static,
    {
        self.publish_leases(writes)
    }
    fn watch_borrow(&self, object: &ObjectId) -> Option<(ObjectId, iface_object::BorrowWatch)> {
        self.registry.with(|r| r.borrowed.watch(object))
    }
    fn borrow_pages_retained(
        self: Arc<Self>,
        pin: &iface_object::BytePin,
        holder: &ObjectId,
        cache: &mut Option<Box<dyn iface_object::RegionReadCredential>>,
    ) -> Result<Box<dyn iface_object::RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        self.lease_with_cache(pin, Some(holder), Some(cache))
    }

    fn wait_for_pages(
        &self,
        pin: &iface_object::BytePin,
        holder: &ObjectId,
        wake: leases::Wake,
    ) -> Result<(), ObjectError> {
        let next = self.registry.with(|r| {
            r.provider_handle(&pin.target.id.kind)?;
            r.borrowed.register(pin, holder, wake)
        })?;
        self.count_lease("lease_wait");
        if let Some(wake) = next {
            wake();
        }
        Ok(())
    }
    fn cancel_page_wait(&self, id: &ObjectId, holder: &ObjectId) {
        let next = self.registry.with(|r| r.borrowed.cancel(id, holder));
        if let Some(wake) = next {
            wake();
        }
    }
    fn superseded_notifications(&self) -> u64 {
        self.changes.staged().map_or(0, |s| s.superseded_notifications())
    }

    fn try_batch_changes(&self, run: &mut dyn FnMut()) -> Result<(), ObjectError> {
        let Some(sink) = self.changes.staged() else {
            self.batch_changes(run);
            return Ok(());
        };
        struct Group<'a>(Option<&'a dyn iface_object::StagedChanges>);
        impl Drop for Group<'_> {
            fn drop(&mut self) {
                if let Some(sink) = self.0.take() {
                    let _ = sink.end_group();
                }
            }
        }
        sink.begin_group();
        let mut group = Group(Some(sink));
        run();
        group.0.take().unwrap().end_group()
    }
    fn batch_changes(&self, run: &mut dyn FnMut()) {
        struct Batch<'a>(&'a dyn ChangeSink);
        impl Drop for Batch<'_> {
            fn drop(&mut self) {
                self.0.end_batch();
            }
        }
        self.changes.begin_batch();
        let _end = Batch(self.changes.as_ref());
        run();
    }
    fn with_bytes_tracked(
        &self,
        pins: &[iface_object::BytePin],
        run: &mut dyn FnMut(&mut [&mut [u8]], &mut [bool]),
    ) -> Result<(), ObjectError> {
        self.borrow_bytes(pins, false, run)
    }
    fn with_bytes(
        &self,
        pins: &[iface_object::BytePin],
        run: &mut dyn FnMut(&mut [&mut [u8]]),
    ) -> Result<(), ObjectError> {
        self.borrow_bytes(pins, true, &mut |slices, _| run(slices))
    }
    fn register(&self, provider: Box<dyn TypeProvider>) -> Result<(), ObjectError> {
        self.attach_provider(provider)
    }

    fn create(&self, kind: &str, data: ObjectData) -> Result<ObjectVersion, ObjectError> {
        self.mutate(|record| self.create_object(kind, data, record))
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        let (provider, wanted) = self.registry.with(|r| {
            Ok((
                r.provider_handle(&id.kind)?.clone(),
                r.readable_version(id, version)?,
            ))
        })?;
        let record = provider.read(id, wanted)?;
        // A mixed-provider group may have staged this head between the registry
        // check and the provider read. Only expose it after group publication.
        let visible = self.registry.with(|r| {
            if version.is_none() && r.hidden_version(id) == Some(record.revision.version) {
                return r.readable_version(id, None);
            }
            r.readable_version(id, Some(record.revision.version))
        })?;
        if visible == Some(record.revision.version) {
            Ok(record)
        } else {
            provider.read(id, visible)
        }
    }

    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        let provider = self.registry.with(|r| r.provider_handle(&id.kind).cloned())?;
        let head = provider.current_version(id)?;
        // A mixed-provider publication keeps the previous revision visible until
        // its last install. Check after sampling the provider outside the lock.
        Ok(self.registry.with(|r| r.readable_version(id, None))?.unwrap_or(head))
    }

    fn weak_version(&self, revision: &ObjectVersion) -> Option<iface_object::WeakVersion> {
        let provider = self.registry.with(|r| {
            r.readable_version(&revision.id, Some(revision.version))
                .ok()?;
            r.provider_handle(&revision.id.kind).ok().cloned()
        })?;
        provider.weak_version(revision)
    }

    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let (provider, version) = self.registry.with(|registry| {
            let provider = registry.provider_handle(&revision.id.kind)?.clone();
            let version = registry
                .readable_version(&revision.id, Some(revision.version))?
                .ok_or(ObjectError::NotFound)?;
            Ok((provider, version))
        })?;
        let visible_revision = ObjectVersion {
            id: revision.id.clone(),
            version,
        };
        let retained = provider.retain_version(&visible_revision)?;
        let visible = self.registry.with(|registry| {
            registry.readable_version(&revision.id, Some(visible_revision.version))
        })?;
        if visible == Some(visible_revision.version) && retained.revision() == &visible_revision {
            Ok(retained)
        } else {
            Err(ObjectError::NotFound)
        }
    }

    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.mutate(|record| self.update_object(id, None, data, record))
    }

    fn update_if_version(
        &self,
        id: &ObjectId,
        expected: Version,
        data: ObjectData,
    ) -> Result<Version, ObjectError> {
        self.mutate(|record| self.update_object(id, Some(expected), data, record))
    }

    fn replace_reference_suffix(
        &self, id: &ObjectId, expected: Version, references: Vec<iface_object::Reference>,
    ) -> Result<Version, ObjectError> {
        self.mutate(|record| self.update_with(id, Some(expected), record, |provider| {
            provider.replace_reference_suffix(id, expected, references)
        }))
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.mutate(|record| self.delete_objects(id, record))
    }

    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        let provider = self.provider(kind)?;
        // A volatile provider can enumerate while several prepared heads are
        // being installed. Retry if their visibility changed during enumeration.
        loop {
            let epoch = self.registry.with(|r| r.page_group_epoch);
            let mut list = provider.list()?;
            let pending = self.registry.with(|r| {
                let range = ObjectId {
                    kind: kind.into(),
                    random: 0,
                }..=ObjectId {
                    kind: kind.into(),
                    random: u128::MAX,
                };
                if r.page_group_epoch != epoch {
                    return None;
                }
                Some(
                    r.publishing
                        .range(range)
                        .map(|(id, v)| (id.clone(), *v))
                        .collect::<BTreeMap<_, _>>(),
                )
            });
            let Some(pending) = pending else { continue };
            for row in &mut list {
                if let Some(v) = pending.get(&row.id) {
                    row.version = row.version.min(v - 1);
                }
            }
            return Ok(list);
        }
    }
}

#[cfg(test)]
mod tests;
