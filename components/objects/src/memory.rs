use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectVersion, PageRecord, RegionPages,
    TypeProvider, Version,
};
use iface_platform::Locked;

#[derive(Default)]
pub struct Histories(BTreeMap<ObjectId, Vec<Entry>>);

enum Entry {
    Bytes(Arc<ObjectData>),
    RegionBytes(ObjectData),
    Region(PageRecord),
}

impl Entry {
    fn new(data: ObjectData, region: bool) -> Result<Self, ObjectError> {
        if region {
            Ok(Self::RegionBytes(data))
        } else {
            Ok(Self::Bytes(Arc::try_new(data).map_err(|_| ObjectError::OutOfMemory)?))
        }
    }

    fn data(&self) -> Result<ObjectData, ObjectError> {
        match self {
            Self::Bytes(data) => ObjectData::try_copy(&data.bytes, &data.references),
            Self::RegionBytes(data) => ObjectData::try_copy(&data.bytes, &data.references),
            Self::Region(record) => Ok(ObjectData {
                bytes: record.pages.try_to_bytes()?,
                references: ObjectData::try_copy_references(&record.references)?,
            }),
        }
    }

    fn pages(&mut self) -> Result<PageRecord, ObjectError> {
        // Keep admitted bytes usable even if a page view cannot be allocated.
        // The first successful mapping installs the immutable view for all later readers.
        if let Self::RegionBytes(data) = self {
            let pages = RegionPages::try_from_bytes(&data.bytes)?;
            *self = Self::Region(PageRecord {
                pages,
                references: core::mem::take(&mut data.references),
            });
        }
        match self {
            Self::Region(record) => record.try_clone(),
            _ => Err(ObjectError::Unsupported),
        }
    }
}

impl Histories {
    fn entry(
        &self,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<(Version, &Entry), ObjectError> {
        let history = self.0.get(id).ok_or(ObjectError::NotFound)?;
        let version = version.unwrap_or(history.len() as u64);
        let index = version
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(ObjectError::NotFound)?;
        Ok((version, history.get(index).ok_or(ObjectError::NotFound)?))
    }
}

pub(crate) type Validator = fn(&ObjectId, Option<Version>, &ObjectData) -> Result<(), ObjectError>;

/// A versioned in-memory provider suitable for M1 object types. Validation
/// and appending the next version share one critical section.
pub struct MemoryType<L> {
    kind: String,
    histories: Arc<L>,
    validate: Option<Validator>,
}

impl<L: Locked<Histories> + Send + Sync> MemoryType<L> {
    fn prepare_entry_install(
        &self,
        target: &ObjectVersion,
        entry: Entry,
    ) -> Result<Box<dyn FnOnce() + '_>, ObjectError> {
        let id = target.id.try_clone()?;
        self.histories.with(|h| {
            let history = h.0.get_mut(&id).ok_or(ObjectError::NotFound)?;
            if history.len() as Version != target.version {
                return Err(ObjectError::Conflict);
            }
            history.try_reserve(1).map_err(|_| ObjectError::OutOfMemory)
        })?;
        let install = Box::try_new(move || {
            self.histories.with(|h| {
                h.0.get_mut(&id).expect("admitted target").push(entry);
            });
        }).map_err(|_| ObjectError::OutOfMemory)?;
        Ok(install)
    }

    pub fn new(kind: &str, lock: impl FnOnce(Histories) -> L) -> Self {
        Self {
            kind: kind.into(),
            histories: Arc::new(lock(Histories::default())),
            validate: None,
        }
    }

    pub(crate) fn validated(
        kind: &str,
        validate: Validator,
        lock: impl FnOnce(Histories) -> L,
    ) -> Self {
        Self {
            kind: String::from(kind),
            histories: Arc::new(lock(Histories::default())),
            validate: Some(validate),
        }
    }
}

impl<L: Locked<Histories> + Send + Sync + 'static> TypeProvider for MemoryType<L> {
    fn weak_version(&self, revision: &ObjectVersion) -> Option<iface_object::WeakVersion> {
        let weak = self.histories.with(|h| {
            let (version, entry) = h.entry(&revision.id, None).ok()?;
            let Entry::Bytes(bytes) = entry else {
                return None;
            };
            (version == revision.version).then(|| Arc::downgrade(bytes))
        })?;
        let histories = Arc::downgrade(&self.histories);
        Some(iface_object::WeakVersion::new(
            revision.clone(),
            move |rev, accept| {
                let Some(histories) = histories.upgrade() else {
                    return false;
                };
                histories
                    .try_with(|h| {
                        let Ok((version, Entry::Bytes(current))) = h.entry(&rev.id, None) else {
                            return false;
                        };
                        if version != rev.version || weak.as_ptr() != Arc::as_ptr(current) {
                            return false;
                        }
                        weak.upgrade().is_some_and(|pin| accept(pin))
                    })
                    .unwrap_or(false)
            },
        ))
    }

    fn independent_mutations(&self) -> bool {
        true
    }
    fn byte_backing(
        &self,
        target: &ObjectVersion,
        source: &ObjectVersion,
    ) -> Option<iface_object::ByteBacking<'_>> {
        (self.validate.is_none() && target == source)
            .then_some(iface_object::ByteBacking::Volatile(self))
    }
    fn kind(&self) -> &str {
        &self.kind
    }

    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        if id.kind != self.kind {
            return Err(ObjectError::UnknownType);
        }
        self.histories.with(|histories| {
            if histories.0.contains_key(id) {
                return Err(ObjectError::AlreadyExists);
            }
            if let Some(validate) = self.validate {
                validate(id, None, &data)?;
            }
            let mut history = Vec::new();
            history.try_reserve_exact(1).map_err(|_| ObjectError::OutOfMemory)?;
            history.push(Entry::new(data, self.validate.is_none())?);
            histories.0.insert(id.try_clone()?, history);
            Ok(1)
        })
    }

    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.histories.with(|h| Ok(h.entry(id, None)?.0))
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.histories.with(|histories| {
            let (version, entry) = histories.entry(id, version)?;
            Ok(ObjectRecord {
                revision: ObjectVersion {
                    id: id.clone(),
                    version,
                },
                data: entry.data()?,
            })
        })
    }

    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.histories.with(|histories| {
            let history = histories.0.get_mut(id).ok_or(ObjectError::NotFound)?;
            if let Some(validate) = self.validate {
                validate(id, Some(history.len() as u64), &data)?;
            }
            history.try_reserve(1).map_err(|_| ObjectError::OutOfMemory)?;
            history.push(Entry::new(data, self.validate.is_none())?);
            Ok(history.len() as u64)
        })
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.histories.with(|histories| {
            histories
                .0
                .remove(id)
                .map(|_| ())
                .ok_or(ObjectError::NotFound)
        })
    }

    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.histories.with(|histories| {
            Ok(histories
                .0
                .iter()
                .map(|(id, versions)| ObjectVersion {
                    id: id.clone(),
                    version: versions.len() as u64,
                })
                .collect())
        })
    }
}

impl<L: Locked<Histories> + Send + Sync> iface_object::VolatileBytes for MemoryType<L> {
    fn latest_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.histories.with(|h| Ok(h.entry(id, None)?.0))
    }

    fn read_pages(&self, revision: &ObjectVersion) -> Result<PageRecord, ObjectError> {
        let index = revision.version.checked_sub(1)
            .and_then(|n| usize::try_from(n).ok()).ok_or(ObjectError::NotFound)?;
        self.histories.with(|h| {
            h.0.get_mut(&revision.id)
                .and_then(|history| history.get_mut(index))
                .ok_or(ObjectError::NotFound)?
                .pages()
        })
    }

    fn publish_pages(
        &self,
        target: &ObjectVersion,
        data: &PageRecord,
    ) -> Result<Version, ObjectError> {
        self.histories.with(|h| {
            let history = h.0.get_mut(&target.id).ok_or(ObjectError::NotFound)?;
            if history.len() as Version != target.version {
                return Err(ObjectError::Conflict);
            }
            history.try_reserve(1).map_err(|_| ObjectError::OutOfMemory)?;
            history.push(Entry::Region(data.try_clone()?));
            Ok(history.len() as Version)
        })
    }

    fn prepare_page_install(
        &self,
        target: &ObjectVersion,
        data: &PageRecord,
    ) -> Result<Box<dyn FnOnce() + '_>, ObjectError> {
        self.prepare_entry_install(target, Entry::Region(data.try_clone()?))
    }

    fn prepare_byte_install(
        &self,
        target: &ObjectVersion,
        data: ObjectData,
    ) -> Result<Box<dyn FnOnce() + '_>, ObjectError> {
        self.prepare_entry_install(target, Entry::RegionBytes(data))
    }

    fn publish_bytes(&self, target: &ObjectVersion, data: ObjectData) {
        self.histories.with(|h| {
            h.0.get_mut(&target.id)
                .expect("admitted byte target")
                .push(Entry::RegionBytes(data))
        });
    }
}
