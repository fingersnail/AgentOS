//! Object type provider backed by the kernel's volatile version store.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion, TypeProvider,
    Version,
};
use iface_platform::Locked;

use crate::{Manager, Registry};

/// Backing for one registered object type. The supplied ObjectStore is
/// volatile; its records remain available while the kernel is running.
pub struct StoredType {
    kind: String,
    store: Arc<dyn ObjectStore>,
}

impl StoredType {
    pub fn new(kind: &str, store: Arc<dyn ObjectStore>) -> Self {
        Self {
            kind: kind.into(),
            store,
        }
    }

    fn check(&self, id: &ObjectId) -> Result<(), ObjectError> {
        if id.kind == self.kind {
            Ok(())
        } else {
            Err(ObjectError::UnknownType)
        }
    }
}

impl TypeProvider for StoredType {
    fn independent_mutations(&self) -> bool {
        true
    }

    fn byte_backing(
        &self,
        target: &ObjectVersion,
        source: &ObjectVersion,
    ) -> Option<iface_object::ByteBacking<'_>> {
        (target == source).then(|| iface_object::ByteBacking::Stored(self.store.clone()))
    }

    fn kind(&self) -> &str {
        &self.kind
    }

    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.check(id)?;
        self.store.ensure_absent(id)?;
        match self.store.write_region(id, data) {
            Err(ObjectError::Conflict) => Err(ObjectError::AlreadyExists),
            result => result,
        }
    }

    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.check(id)?;
        self.store.latest_version(id)
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.check(id)?;
        self.store.read(id, version)
    }

    fn retain_version(
        &self,
        revision: &ObjectVersion,
    ) -> Result<iface_object::VersionHandle, ObjectError> {
        self.check(&revision.id)?;
        self.store.retain_version(revision)
    }

    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.check(id)?;
        self.store.latest_version(id)?;
        self.store.write_region(id, data)
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.check(id)?;
        self.store.delete(id)
    }

    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.store.list(&self.kind)
    }
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    pub fn register_store_type(
        &self,
        kind: &str,
        store: Arc<dyn ObjectStore>,
    ) -> Result<(), ObjectError> {
        if self
            .registry
            .with(|registry| registry.providers.contains_key(kind))
        {
            return Ok(());
        }
        match self.attach_provider(Box::new(StoredType::new(kind, store))) {
            Err(ObjectError::AlreadyExists)
                if self
                    .registry
                    .with(|registry| registry.providers.contains_key(kind)) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) fn attach_provider(
        &self,
        provider: Box<dyn TypeProvider>,
    ) -> Result<(), ObjectError> {
        let kind = String::from(provider.kind());
        if kind.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        let existing = provider.list()?;
        if existing.iter().any(|item| item.id.kind != kind) {
            return Err(ObjectError::InvalidData);
        }
        self.registry.with(|registry| {
            if registry.providers.contains_key(&kind) {
                return Err(ObjectError::AlreadyExists);
            }
            registry.issued.insert(
                kind.clone(),
                existing.into_iter().map(|row| row.id.random).collect(),
            );
            if !provider.independent_mutations() {
                registry
                    .type_operations
                    .insert(kind.clone(), Arc::default());
            }
            iface_measure::names::register(&kind);
            registry.providers.insert(kind, Arc::from(provider));
            Ok(())
        })
    }
}
