pub(super) mod atomic;
mod group;
pub(super) mod retained;
use super::{Manager, Registry};
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec::Vec};
use iface_object::{
    ByteBacking, BytePin, ChangeKind, ObjectError, ObjectVersion, Objects, PageRecord, RegionLease,
    RegionPage, RegionPages, Version, VersionHandle,
};
use iface_platform::Locked;

impl Registry {
    pub(super) fn hidden_version(&self, id: &iface_object::ObjectId) -> Option<Version> {
        self.publishing.get(id).copied()
    }

    pub(super) fn readable_version(
        &self,
        id: &iface_object::ObjectId,
        version: Option<Version>,
    ) -> Result<Option<Version>, ObjectError> {
        if let Some(pending) = self.hidden_version(id) {
            return match version {
                None => Ok(Some(pending - 1)),
                Some(v) if v == pending => Err(ObjectError::Storage),
                other => Ok(other),
            };
        }
        Ok(version)
    }
}
impl<L: Locked<Registry>> Manager<L> {
    pub(super) fn page_provider(
        &self,
        revision: &ObjectVersion,
    ) -> Result<Arc<dyn iface_object::TypeProvider>, ObjectError> {
        self.registry.with(|r| {
            r.readable_version(&revision.id, Some(revision.version))?;
            r.provider_handle(&revision.id.kind).cloned()
        })
    }

    fn lease_record(&self, pin: &BytePin) -> Result<PageRecord, ObjectError> {
        let provider = self.page_provider(&pin.source)?;
        if pin.target != pin.source {
            // A private copy inherits only the source bytes. The source provider
            // can supply immutable pages without supporting replacement leases.
            return Ok(PageRecord { pages: provider.read_only_pages(&pin.source)?, references: Vec::new() });
        }
        provider
            .byte_backing(&pin.target, &pin.source)
            .ok_or(ObjectError::Unsupported)?
            .read_pages(&pin.source)
    }
}

struct Lease<L: Locked<Registry>> {
    manager: Arc<Manager<L>>,
    pin: BytePin,
    _version: VersionHandle,
    data: PageRecord,
    grown: bool,
}

impl<L: Locked<Registry>> Lease<L> {
    fn dirty_indices(&self, pages: &BTreeMap<usize, Arc<RegionPage>>) -> alloc::vec::Vec<usize> {
        if self.grown {
            (0..self.data.pages.len().div_ceil(iface_object::PAGE_SIZE)).collect()
        } else {
            pages.keys().copied().collect()
        }
    }
}

impl<L: Locked<Registry>> Drop for Lease<L> {
    fn drop(&mut self) {
        self.manager.release_page_lease(&self.pin.target.id);
    }
}

impl<L: Locked<Registry>> Manager<L> {
    fn release_page_lease(&self, object: &iface_object::ObjectId) {
        let (released, next) = self.registry.with(|r| {
            let (holder, next) = r.borrowed.release(object);
            (
                holder.and_then(|h| r.on_borrow_release.clone().map(|notify| (h, notify))),
                next,
            )
        });
        if let Some((holder, notify)) = released {
            notify(object, &holder);
        }
        if let Some(wake) = next {
            wake();
        }
    }
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    fn cancel_page_wait(&self, object: &iface_object::ObjectId, holder: &iface_object::ObjectId) {
        let next = self.registry.with(|r| r.borrowed.cancel(object, holder));
        if let Some(wake) = next {
            wake();
        }
    }

    pub(super) fn count_lease(&self, phase: &'static str) {
        if let Some(probe) = self.probe.as_ref().and_then(|s| s.commit_probe()) {
            probe.count(phase, 1);
        }
    }

    pub(super) fn lease_pages(
        self: Arc<Self>,
        pin: &BytePin,
        holder: Option<&iface_object::ObjectId>,
    ) -> Result<Box<dyn RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        self.lease_with_cache(pin, holder, None)
    }

    pub(super) fn lease_with_cache(
        self: Arc<Self>,
        pin: &BytePin,
        holder: Option<&iface_object::ObjectId>,
        mut cache: Option<&mut Option<Box<dyn iface_object::RegionReadCredential>>>,
    ) -> Result<Box<dyn RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        if let (Some(holder), Some(slot)) = (holder, cache.as_deref_mut()) {
            if let Some(lease) = retained::reuse(&self, pin, holder, slot) {
                return Ok(lease);
            }
        }
        if !pin.write
            && let Some(lease) = self.borrow_live_read(pin, holder)?
        {
            return Ok(lease);
        }
        let probe = self.probe.as_ref().and_then(|store| store.commit_probe());
        let _measurement = probe.map(|probe| LeaseMeasurement {
            probe,
            begin: probe.now_ns(),
        });
        let id = &pin.target.id;
        let registration = holder
            .filter(|_| cache.is_some() && !pin.write)
            .map(|h| retained::Registration::new(self.clone(), pin, h));
        let mut admitted = false;
        // Lease admission is a short registry transaction, not an object
        // operation. A mixed-provider publication may still be installing heads.
        let reserved = self.registry.with(|r| {
            if !r.borrowed.available(pin, holder) {
                return Err(ObjectError::Conflict);
            }
            admitted = true;
            r.readable_version(id, Some(pin.target.version))?;
            let provider = r.provider_handle(&id.kind)?.clone();
            let hidden = r.hidden_version(id);
            let next = r.borrowed.acquire(pin, holder);
            if let Some(reg) = &registration {
                r.borrowed.register_read(id, &reg.gate);
            }
            Ok((provider, hidden, next))
        });
        let (provider, hidden, next) = match reserved {
            Ok(reserved) => reserved,
            Err(error) => {
                if admitted && let Some(holder) = holder {
                    self.cancel_page_wait(id, holder);
                }
                if error == ObjectError::Conflict {
                    self.count_lease("lease_conflict");
                }
                return Err(error);
            }
        };
        let result = (|| {
            let published = match hidden {
                Some(version) => version.checked_sub(1).ok_or(ObjectError::Storage)?,
                None => match provider
                    .byte_backing(&pin.target, &pin.source)
                    .ok_or(ObjectError::Unsupported)?
                {
                    ByteBacking::Volatile(memory) => memory.latest_version(id)?,
                    ByteBacking::Stored(store) => store.latest_version(id)?,
                },
            };
            if published != pin.target.version {
                return Err(ObjectError::Conflict);
            }
            self.lease_record(pin)
        })();
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                self.release_page_lease(id);
                if admitted && let Some(holder) = holder {
                    self.cancel_page_wait(id, holder);
                }
                if e == ObjectError::Conflict {
                    self.count_lease("lease_conflict");
                }
                return Err(e);
            }
        };
        let version = match Objects::retain_version(self.as_ref(), &pin.target) {
            Ok(version) => version,
            Err(error) => {
                self.release_page_lease(id);
                if admitted && let Some(holder) = holder {
                    self.cancel_page_wait(id, holder);
                }
                return Err(error);
            }
        };
        if let Some(wake) = next {
            wake();
        }
        if let (Some(slot), Some(reg)) = (cache, registration)
            && reg.gate.open()
        {
            *slot = Some(reg.credential(pin.clone(), version.clone(), data.pages.clone()));
        }
        drop(_measurement);
        Ok(Box::new(Lease {
            manager: self,
            pin: pin.clone(),
            _version: version,
            data,
            grown: false,
        }))
    }
}

struct LeaseMeasurement<'a> {
    probe: &'a dyn iface_object::CommitProbe,
    begin: u64,
}

impl Drop for LeaseMeasurement<'_> {
    fn drop(&mut self) {
        let end = self.probe.now_ns();
        if self.begin != 0 && end >= self.begin {
            self.probe
                .count("reader_lease_ns", (end - self.begin) as usize);
        }
    }
}

impl<L: Locked<Registry> + Send + Sync + 'static> RegionLease for Lease<L> {
    fn group_member(&mut self) -> Option<&mut dyn core::any::Any> {
        Some(self)
    }
    fn revision(&self) -> &ObjectVersion {
        &self.pin.target
    }

    fn view(&self) -> &RegionPages {
        &self.data.pages
    }

    fn grow(&mut self, capacity: usize) -> Result<(), ObjectError> {
        use iface_object::PAGE_SIZE;
        if !self.pin.write {
            return Err(ObjectError::Unsupported);
        }
        let current = self.data.pages.len();
        if capacity < current {
            return Err(ObjectError::InvalidData);
        }
        if capacity == current {
            return Ok(());
        }
        let count = capacity.div_ceil(PAGE_SIZE);
        let mut pages = alloc::vec::Vec::new();
        pages
            .try_reserve_exact(count)
            .map_err(|_| ObjectError::OutOfMemory)?;
        pages.extend_from_slice(self.data.pages.pages());
        // The old revision exposes only a prefix of its last page. Discard any
        // private padding before those bytes become addressable.
        let tail = current % PAGE_SIZE;
        if tail != 0 {
            let mut bytes = [0; PAGE_SIZE];
            self.data.pages.read_range(current - tail, &mut bytes[..tail])?;
            *pages.last_mut().ok_or(ObjectError::InvalidData)? =
                RegionPages::sealed_from_bytes(&bytes[..tail])?;
        }
        if pages.len() < count {
            let zero = RegionPages::sealed_from_bytes(&[])?;
            pages.resize(count, zero);
        }
        let view = RegionPages::from_pages(capacity, pages.into())?;
        self.manager
            .registry
            .with(|r| r.borrowed.revoke_reads(&self.pin.target.id, None));
        self.data.pages = view;
        self.grown = true;
        Ok(())
    }

    fn commit(
        &mut self,
        written: &BTreeMap<usize, Arc<RegionPage>>,
    ) -> Result<Version, ObjectError> {
        if written.is_empty() && !self.grown {
            return Ok(self.pin.target.version);
        }
        if !self.pin.write {
            return Err(ObjectError::Unsupported);
        }
        let version = self.pin.target.version;
        version.checked_add(1).ok_or(ObjectError::Exhausted)?;
        let next = PageRecord {
            pages: self.data.pages.replacing(written)?,
            references: self.data.references.clone(),
        };
        let dirty = self.dirty_indices(written);
        let id = self.pin.target.id.clone();
        self.manager.mutate(|record| {
            self.manager.ordered_backing([&id], || {
                let mut revision = self.pin.target.clone();
                let provider = self.manager.provider(&id.kind)?;
                match provider
                    .byte_backing(&revision, &self.pin.source)
                    .ok_or(ObjectError::Unsupported)?
                {
                    ByteBacking::Volatile(memory) => {
                        revision.version = memory.publish_pages(&revision, &next)?;
                    }
                    ByteBacking::Stored(store) => {
                        revision.version = store.replace_dirty_pages(
                            &revision,
                            &self.pin.source,
                            &next,
                            &dirty,
                        )?;
                    }
                }
                self.manager
                    .note_change(provider.as_ref(), ChangeKind::Updated, revision.clone(), record);
                self.pin.source = revision.clone();
                self.pin.target = revision;
                self.data = next;
                self.grown = false;
                Ok(self.pin.target.version)
            })
        })
    }
}
