use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct MemoryStore {
    versions: Mutex<BTreeMap<ObjectId, Vec<ObjectData>>>,
    blocks: Mutex<BTreeMap<ContentHash, Arc<iface_object::ResidentBlock>>>,
}

impl ObjectStore for MemoryStore {
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        let mut objects = self.versions.lock().unwrap();
        let versions = objects.entry(id.clone()).or_default();
        versions.push(data);
        Ok(versions.len() as u64)
    }

    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        let objects = self.versions.lock().unwrap();
        let versions = objects.get(id).ok_or(ObjectError::NotFound)?;
        let version = version.unwrap_or(versions.len() as u64);
        let index = version.checked_sub(1).ok_or(ObjectError::NotFound)?;
        let data = versions
            .get(index as usize)
            .ok_or(ObjectError::NotFound)?
            .clone();
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data,
        })
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.versions
            .lock()
            .unwrap()
            .remove(id)
            .map(drop)
            .ok_or(ObjectError::NotFound)
    }

    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self
            .versions
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id.kind == kind)
            .map(|(id, records)| ObjectVersion {
                id: id.clone(),
                version: records.len() as u64,
            })
            .collect())
    }

    fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash::of(bytes);
        self.blocks
            .lock()
            .unwrap()
            .entry(hash)
            .or_insert_with(|| Arc::new(iface_object::ResidentBlock::new(bytes)));
        Ok(hash)
    }

    fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.shared_block(hash)?.try_to_vec()
    }

    fn shared_block(&self, hash: ContentHash) -> Result<Arc<iface_object::ResidentBlock>, ObjectError> {
        self.blocks
            .lock()
            .unwrap()
            .get(&hash)
            .cloned()
            .ok_or(ObjectError::NotFound)
    }

}
