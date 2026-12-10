use super::{Manager, Registry};
use alloc::{sync::Arc, vec::Vec};
use iface_object::{
    ByteBacking, BytePin, ChangeKind, ObjectChange, ObjectData, ObjectError,
    ObjectStore, TypeProvider,
};
use iface_platform::Locked;

struct Admission {
    data: Vec<ObjectData>,
    store: Option<Arc<dyn ObjectStore>>,
}

struct Providers {
    target: Arc<dyn TypeProvider>,
    source: Option<Arc<dyn TypeProvider>>,
}

impl Registry {
    fn reserve(&mut self, pins: &[BytePin]) -> Result<Vec<Providers>, ObjectError> {
        if pins.windows(2).any(|w| w[0].target.id >= w[1].target.id) {
            return Err(ObjectError::InvalidData);
        }
        let mut providers = Vec::with_capacity(pins.len());
        for pin in pins {
            if !self.borrowed.available(pin, None) {
                return Err(ObjectError::Conflict);
            }
            self.readable_version(&pin.target.id, Some(pin.target.version))?;
            self.readable_version(&pin.source.id, Some(pin.source.version))?;
            let source = if pin.target != pin.source {
                Some(self.provider_handle(&pin.source.id.kind)?.clone())
            } else {
                None
            };
            providers.push(Providers {
                target: self.provider_handle(&pin.target.id.kind)?.clone(),
                source,
            });
        }
        for pin in pins {
            self.borrowed.acquire(pin, None);
        }
        Ok(providers)
    }
}

impl Admission {
    // All targets have been reserved together. Immutable source versions can
    // be read and copied without excluding a disjoint group from the registry.
    fn load(pins: &[BytePin], providers: &[Providers]) -> Result<Self, ObjectError> {
        let mut store = None;
        let mut data = Vec::with_capacity(pins.len());
        for (pin, provider) in pins.iter().zip(providers) {
            let target = &pin.target;
            let current = provider.target.read(&target.id, None)?;
            if &current.revision != target {
                return Err(ObjectError::Conflict);
            }
            if pin.write {
                target
                    .version
                    .checked_add(1)
                    .ok_or(ObjectError::Exhausted)?;
                if let ByteBacking::Stored(backing) = provider
                    .target
                    .byte_backing(target, &pin.source)
                    .ok_or(ObjectError::Unsupported)?
                {
                    if backing.atomic_writes().is_none()
                        || store
                            .as_ref()
                            .is_some_and(|other| !Arc::ptr_eq(other, &backing))
                    {
                        return Err(ObjectError::Unsupported);
                    }
                    store = Some(backing);
                }
            }
            data.push(if let Some(source) = &provider.source {
                ObjectData {
                    bytes: source
                        .read(&pin.source.id, Some(pin.source.version))?
                        .data
                        .bytes,
                    references: Vec::new(),
                }
            } else {
                current.data
            });
        }
        Ok(Self { data, store })
    }
}

struct Lease<'a, L: Locked<Registry>> {
    registry: &'a L,
    pins: &'a [BytePin],
    active: bool,
}
impl<L: Locked<Registry>> Lease<'_, L> {
    fn release(&mut self) {
        let wakes: Vec<_> = self.registry.with(|r| {
            self.pins
                .iter()
                .filter_map(|p| r.borrowed.release(&p.target.id).1)
                .collect()
        });
        self.active = false;
        for wake in wakes {
            wake();
        }
    }
}
impl<L: Locked<Registry>> Drop for Lease<'_, L> {
    fn drop(&mut self) {
        if self.active {
            self.release();
        }
    }
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    pub(super) fn borrow_bytes(
        &self,
        pins: &[BytePin],
        detect: bool,
        run: &mut dyn FnMut(&mut [&mut [u8]], &mut [bool]),
    ) -> Result<(), ObjectError> {
        let providers = self.ordered_backing(pins.iter().map(|p| &p.target.id), || {
            self.registry.with(|r| r.reserve(pins))
        })?;
        let mut lease = Lease {
            registry: &self.registry,
            pins,
            active: true,
        };
        let mut batch = Admission::load(pins, &providers)?;
        if pins.iter().any(|p| p.target != p.source) {
            self.registry.with(|r| {
                for pin in pins {
                    r.readable_version(&pin.source.id, Some(pin.source.version))?;
                }
                Ok(())
            })?;
        }
        let before: Vec<_> = pins
            .iter()
            .zip(&batch.data)
            .map(|(pin, data)| (detect && pin.write).then(|| data.bytes.clone()))
            .collect();
        let mut written = alloc::vec![false; pins.len()];
        let mut slices: Vec<_> = batch
            .data
            .iter_mut()
            .map(|d| d.bytes.as_mut_slice())
            .collect();
        run(&mut slices, &mut written);
        for (i, original) in before.into_iter().enumerate() {
            if let Some(bytes) = original {
                written[i] = bytes != slices[i];
            }
        }
        // The lease pins every target across hashing and publication. Resolve all
        // fallible backings before submitting the atomic disk group.
        let mut disk = Vec::new();
        let mut memory = Vec::new();
        for (((pin, provider), data), dirty) in pins
            .iter()
            .zip(&providers)
            .zip(batch.data)
            .zip(&written)
        {
            if !(pin.write && *dirty) {
                continue;
            }
            match provider
                .target
                .byte_backing(&pin.target, &pin.source)
                .ok_or(ObjectError::Unsupported)?
            {
                ByteBacking::Stored(store) => {
                    if !batch.store.as_ref().is_some_and(|s| Arc::ptr_eq(s, &store)) {
                        return Err(ObjectError::Unsupported);
                    }
                    disk.push((pin.target.clone(), data));
                }
                ByteBacking::Volatile(writer) => memory.push(writer.prepare_byte_install(&pin.target, data)?),
            }
        }
        let writer = if disk.is_empty() {
            None
        } else {
            Some(batch.store.as_ref().and_then(|s| s.atomic_writes()).ok_or(ObjectError::Unsupported)?)
        };
        self.mutate(|record| {
            let dirty: Vec<_> = pins
                .iter()
                .zip(&providers)
                .zip(written)
                .filter(|((pin, _), changed)| pin.write && *changed)
                .map(|((pin, provider), _)| (&pin.target, &provider.target))
                .collect();
            self.registry.with(|r| {
                for (target, _) in &dirty {
                    r.publishing.insert(target.id.clone(), target.version + 1);
                }
            });
            let result = writer.map_or(Ok(()), |store| store.replace_many(disk));
            if result.is_ok() {
                for install in memory {
                    install();
                }
            }
            let changes: Vec<_> = dirty
                .iter()
                .filter(|(_, provider)| result.is_ok() && !provider.reports_changes())
                .map(|&(target, _)| {
                    let mut revision = target.clone();
                    revision.version += 1;
                    ObjectChange {
                        kind: ChangeKind::Updated,
                        revision,
                    }
                })
                .collect();
            self.registry.with(|r| {
                for (revision, _) in dirty {
                    r.publishing.remove(&revision.id);
                }
            });
            changes.into_iter().for_each(record);
            lease.release();
            result
        })
    }
}
