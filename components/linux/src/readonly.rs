use super::*;

/// Immutable ambient files have persistent object identity. They expose
/// committed pages to the loader, but never offer an exclusive byte lease.
pub(super) const KIND: &str = "linux-readonly-file";
pub(super) fn is(kind: &str) -> bool {
    matches!(kind, KIND | toolbox::volume::KIND)
}

pub(super) struct Provider(pub Arc<dyn ObjectStore>);

impl Provider {
    pub(super) fn create_immutable(
        &self,
        id: &ObjectId,
        source: Arc<dyn iface_object::ImmutableRegionBytes>,
    ) -> Result<u64, ObjectError> {
        self.0.ensure_absent(id)?;
        self.0.write_immutable_region(id, source, Vec::new())
    }
}

impl TypeProvider for Provider {
    fn kind(&self) -> &str {
        KIND
    }

    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        if !data.references.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        match self.0.latest_version(id) {
            Err(ObjectError::NotFound) => self.0.write_region(id, data),
            Ok(_) => Err(ObjectError::AlreadyExists),
            Err(e) => Err(e),
        }
    }
    fn current_version(&self, id: &ObjectId) -> Result<u64, ObjectError> {
        self.0.latest_version(id)
    }

    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        self.0.read(id, version)
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        self.0.retain_version(revision)
    }
    fn update(&self, _: &ObjectId, _: ObjectData) -> Result<u64, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.0.delete(id)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.0.list(KIND)
    }
}
