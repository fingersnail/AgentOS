use crate::err;
use alloc::string::{String, ToString};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectStore, ObjectVersion, Reference, ReferenceKind,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value as Json, json};

pub(super) fn wire_revision(revision: &ObjectVersion) -> Json {
    json!({"id":revision.id.to_string(),"version":revision.version.to_string()})
}

pub(super) fn read<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    id: &ObjectId,
) -> Result<Option<T>, String> {
    match store.read(id, None) {
        Err(ObjectError::NotFound) => Ok(None),
        Ok(r) => serde_json::from_slice(&r.data.bytes).map(Some).map_err(err),
        Err(e) => Err(err(e)),
    }
}
pub(super) fn save<T: Serialize>(
    store: &dyn ObjectStore,
    id: &ObjectId,
    value: &T,
    refs: &[&ObjectId],
) -> Result<(), String> {
    store
        .write(
            id,
            ObjectData {
                bytes: serde_json::to_vec(value).map_err(err)?,
                references: refs
                    .iter()
                    .map(|id| Reference {
                        kind: ReferenceKind::Ordinary,
                        target: (*id).clone(),
                    })
                    .collect(),
            },
        )
        .map(|_| ())
        .map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_object_version_matches_existing_records_byte_for_byte() {
        let previous = br#"{"id":{"kind":"artifact","random":42},"version":18446744073709551615}"#;
        let revision: ObjectVersion = serde_json::from_slice(previous).unwrap();
        assert_eq!(revision.id.random, 42);
        assert_eq!(revision.version, u64::MAX);
        assert_eq!(serde_json::to_vec(&revision).unwrap(), previous);
        assert_eq!(wire_revision(&revision)["version"], "18446744073709551615");
    }
}
