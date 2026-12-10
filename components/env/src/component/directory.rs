//! Registry writers serialize insertion and removal. Readers pin a snapshot of
//! one bucket and keep the table alive independently of directory changes.
use super::{BTreeMap, ENVIRONMENT_KIND, LiveTable, ObjectId};
use alloc::sync::Arc;
use arcshift::ArcShift;

pub(crate) struct TableDirectory {
    buckets: [ArcShift<BTreeMap<u128, Arc<LiveTable>>>; 256],
}

impl Default for TableDirectory {
    fn default() -> Self {
        Self {
            buckets: core::array::from_fn(|_| ArcShift::new(BTreeMap::new())),
        }
    }
}

impl TableDirectory {
    fn bucket(&self, key: u128) -> &ArcShift<BTreeMap<u128, Arc<LiveTable>>> {
        &self.buckets[key.to_le_bytes().iter().fold(0u8, |a, &b| a ^ b) as usize]
    }

    pub(crate) fn get(&self, id: &ObjectId) -> Option<Arc<LiveTable>> {
        if id.kind != ENVIRONMENT_KIND {
            return None;
        }
        self.bucket(id.random).shared_get().get(&id.random).cloned()
    }

    pub(crate) fn insert(&self, id: &ObjectId, table: Arc<LiveTable>) {
        let mut bucket = self.bucket(id.random).clone();
        let mut next = bucket.get().clone();
        next.insert(id.random, table);
        bucket.update(next);
    }

    pub(crate) fn remove(&self, id: &ObjectId) {
        if id.kind == ENVIRONMENT_KIND {
            let mut bucket = self.bucket(id.random).clone();
            let mut next = bucket.get().clone();
            if next.remove(&id.random).is_some() {
                bucket.update(next);
            }
        }
    }
}
