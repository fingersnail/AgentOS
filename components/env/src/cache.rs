use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use iface_object::{ObjectData, ObjectId, ObjectVersion};

// Keep large direct bodies separately so a burst of small revisions cannot
// evict a just-published executable. The provider checks the live head first.
const SETS: usize = 16;
const WAYS: usize = 4;
const MAX_BYTES: usize = 4096;
pub(crate) const BODY_BUDGET: usize = 16 << 20;
const BODY_SLOTS: usize = 16;

pub(crate) struct RegionEntry {
    revision: ObjectVersion,
    direct: bool,
    data: Option<Arc<ObjectData>>,
}

impl RegionEntry {
    fn cache_body(bytes: &[u8], references: &[iface_object::Reference]) -> Option<Arc<ObjectData>> {
        let copy = ObjectData::try_copy(bytes, references).ok()?;
        Arc::try_new(copy).ok()
    }

    // A committed byte borrow publishes a direct object, including when it
    // materializes a trial descriptor. Bodies beyond the budget retain metadata only.
    pub(crate) fn pinned(
        target: &ObjectVersion,
        bytes: &[u8],
        budget: &mut usize,
        reuse: impl FnOnce() -> Option<Arc<ObjectData>>,
    ) -> Self {
        let data = budget.checked_sub(bytes.len()).and_then(|remaining| {
            if bytes.len() > MAX_BYTES
                && let Some(mut body) = reuse()
                && let Some(data) = Arc::get_mut(&mut body)
            {
                data.bytes.copy_from_slice(bytes);
                *budget = remaining;
                return Some(body);
            }
            let body = Self::cache_body(bytes, &[])?;
            *budget = remaining;
            Some(body)
        });
        Self {
            revision: target.clone(),
            direct: true,
            data,
        }
    }

    pub(crate) fn new(id: &ObjectId, data: &ObjectData) -> Self {
        Self {
            revision: ObjectVersion {
                id: id.clone(),
                version: 0,
            },
            direct: data.references.is_empty(),
            data: if (data.bytes.len() <= MAX_BYTES && data.references.len() <= 1)
                || (data.references.is_empty() && data.bytes.len() <= BODY_BUDGET)
            {
                Self::cache_body(&data.bytes, &data.references)
            } else {
                None
            },
        }
    }
}

#[derive(Default)]
pub(crate) struct RegionCache {
    sets: Vec<Option<RegionEntry>>,
    bodies: VecDeque<(ObjectVersion, Arc<ObjectData>)>,
    heads: [Option<(ObjectVersion, u64)>; 32],
}

impl RegionCache {
    pub(crate) fn head(&self, id: &ObjectId, epoch: u64) -> Option<u64> {
        self.heads[id.random as usize % self.heads.len()].as_ref()
            .filter(|(revision, stamp)| revision.id == *id && *stamp == epoch)
            .map(|(revision, _)| revision.version)
    }

    pub(crate) fn remember_head(&mut self, id: &ObjectId, version: u64, epoch: u64) {
        let index = id.random as usize % self.heads.len();
        self.heads[index] = Some((ObjectVersion { id: id.clone(), version }, epoch));
    }

    // The object store owns each published revision. Only recycle an allocation
    // for the same object and size after all readers have dropped their Arc.
    // The caller copies outside the cache lock and reinstalls it after commit.
    pub(crate) fn reusable_body(
        &mut self,
        target: &ObjectVersion,
        len: usize,
    ) -> Option<Arc<ObjectData>> {
        let index = self.bodies.iter().position(|(rev, body)| {
            rev.id == target.id
                && rev.version <= target.version
                && body.bytes.len() == len
                && Arc::strong_count(body) == 1
        })?;
        self.bodies.remove(index).map(|(_, body)| body)
    }

    fn set(&mut self, id: &ObjectId) -> &mut [Option<RegionEntry>] {
        if self.sets.is_empty() {
            self.sets.resize_with(SETS * WAYS, || None);
        }
        let start = (id.random as usize % SETS) * WAYS;
        &mut self.sets[start..start + WAYS]
    }

    pub(crate) fn remember(&mut self, mut entry: RegionEntry, version: u64) {
        entry.revision.version = version;
        if entry
            .data
            .as_ref()
            .is_some_and(|body| body.bytes.len() > MAX_BYTES)
        {
            let body = entry.data.take().unwrap();
            self.bodies.retain(|(rev, _)| rev != &entry.revision);
            let mut bytes = self
                .bodies
                .iter()
                .map(|(_, b)| b.bytes.len())
                .sum::<usize>()
                + body.bytes.len();
            while bytes > BODY_BUDGET || self.bodies.len() >= BODY_SLOTS {
                // Prefer an older version of this object to another session's
                // only cached body. Evicted revisions remain in the object store.
                let oldest = self
                    .bodies
                    .iter()
                    .position(|(rev, _)| rev.id == entry.revision.id && rev.version < version)
                    .unwrap_or(0);
                bytes -= self.bodies.remove(oldest).unwrap().1.bytes.len();
            }
            self.bodies.push_back((entry.revision.clone(), body));
        }
        let set = self.set(&entry.revision.id);
        let i = set.iter().position(|e| {
            e.as_ref()
                .is_some_and(|old| old.revision.id == entry.revision.id)
        });
        if i.is_some_and(|i| set[i].as_ref().unwrap().revision.version > version) {
            return;
        }
        let i = i
            .or_else(|| set.iter().position(Option::is_none))
            .unwrap_or(WAYS - 1);
        set[..=i].rotate_right(1);
        set[0] = Some(entry);
    }

    pub(crate) fn forget(&mut self, id: &ObjectId) {
        self.bodies.retain(|(revision, _)| &revision.id != id);
        let set = self.set(id);
        if let Some(entry) = set
            .iter_mut()
            .find(|e| e.as_ref().is_some_and(|v| v.revision.id == *id))
        {
            *entry = None;
        }
    }

    fn find(&mut self, id: &ObjectId, version: u64) -> Option<&RegionEntry> {
        let set = self.set(id);
        let i = set.iter().position(|e| {
            e.as_ref()
                .is_some_and(|v| v.revision.id == *id && v.revision.version == version)
        })?;
        set[..=i].rotate_right(1);
        set[0].as_ref()
    }

    pub(crate) fn direct(&mut self, id: &ObjectId, version: u64) -> bool {
        self.find(id, version).is_some_and(|e| e.direct)
            || self
                .bodies
                .iter()
                .any(|(r, _)| r.id == *id && r.version == version)
    }

    pub(crate) fn remember_direct(&mut self, revision: &ObjectVersion) {
        let set = self.set(&revision.id);
        let index = set.iter().position(|entry| {
            entry.as_ref().is_some_and(|entry| entry.revision.id == revision.id)
        });
        if let Some(index) = index {
            let entry = set[index].as_mut().unwrap();
            if entry.revision.version > revision.version {
                return;
            }
            if entry.revision.version < revision.version {
                entry.revision.version = revision.version;
                entry.data = None;
            }
            entry.direct = true;
            set[..=index].rotate_right(1);
        } else {
            let index = set.iter().position(Option::is_none).unwrap_or(WAYS - 1);
            set[..=index].rotate_right(1);
            set[0] = Some(RegionEntry { revision: revision.clone(), direct: true, data: None });
        }
    }

    pub(crate) fn read(&mut self, id: &ObjectId, version: u64) -> Option<Arc<ObjectData>> {
        if let Some(data) = self.find(id, version).and_then(|entry| entry.data.clone()) {
            return Some(data);
        }
        self.bodies
            .iter()
            .find(|(r, _)| r.id == *id && r.version == version)
            .map(|(_, data)| data.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn a_head_hint_requires_the_same_object_and_store_epoch() {
        let id = ObjectId { kind: "environment-region".into(), random: 7 };
        let other = ObjectId { random: id.random + 32, ..id.clone() };
        let mut cache = RegionCache::default();
        cache.remember_head(&id, 4, 19);
        assert_eq!(cache.head(&id, 19), Some(4));
        assert_eq!(cache.head(&id, 20), None);
        assert_eq!(cache.head(&other, 19), None);
        cache.remember_head(&other, 1, 20);
        assert_eq!(cache.head(&id, 20), None);
        assert_eq!(cache.head(&other, 20), Some(1));
    }

    #[test]
    fn recycling_preserves_shared_reads_and_only_installs_the_committed_revision() {
        let target = ObjectVersion {
            id: ObjectId {
                kind: "environment-region".into(),
                random: 7,
            },
            version: 3,
        };
        let old = vec![1; MAX_BYTES + 1];
        let new = vec![2; old.len()];
        let mut cache = RegionCache::default();
        let mut budget = BODY_BUDGET;
        cache.remember(RegionEntry::pinned(&target, &old, &mut budget, || None), 3);
        let reader = cache.read(&target.id, 3).unwrap();
        let address = reader.bytes.as_ptr();
        assert!(cache.reusable_body(&target, old.len()).is_none());
        assert_eq!(reader.bytes, old);
        drop(reader);
        let next = RegionEntry::pinned(&target, &new, &mut budget, || {
            cache.reusable_body(&target, new.len())
        });
        assert!(cache.read(&target.id, 4).is_none());
        cache.remember(next, 4);
        let committed = cache.read(&target.id, 4).unwrap();
        assert_eq!(committed.bytes.as_ptr(), address);
        assert_eq!(committed.bytes, new);
        assert!(cache.reusable_body(&target, new.len()).is_none());
    }

    #[test]
    fn staged_bodies_share_a_budget_and_only_match_the_published_revision() {
        let target = ObjectVersion {
            id: ObjectId {
                kind: "environment-region".into(),
                random: 3,
            },
            version: 7,
        };
        let mut budget = 4;
        let staged = RegionEntry::pinned(&target, &[1, 2, 3, 4], &mut budget, || None);
        let mut cache = RegionCache::default();
        assert!(cache.read(&target.id, 8).is_none());
        cache.remember(staged, 8);
        assert!(cache.read(&target.id, 7).is_none());
        assert_eq!(cache.read(&target.id, 8).unwrap().bytes, [1, 2, 3, 4]);
        cache.remember(RegionEntry::pinned(&target, &[5], &mut budget, || None), 9);
        assert!(cache.direct(&target.id, 9));
        assert!(cache.read(&target.id, 9).is_none());
    }

    #[test]
    fn remembering_a_direct_revision_preserves_its_body_until_the_next_version() {
        let mut cache = RegionCache::default();
        let mut rev = ObjectVersion { id: ObjectId { kind: "trial-region".into(), random: 7 }, version: 1 };
        let body = ObjectData { bytes: vec![3], references: Vec::new() };
        cache.remember(RegionEntry::new(&rev.id, &body), rev.version);
        cache.remember_direct(&rev);
        assert_eq!(cache.read(&rev.id, 1).unwrap().bytes, [3]);
        rev.version = 2;
        cache.remember_direct(&rev);
        rev.version = 1;
        cache.remember_direct(&rev);
        assert!(cache.direct(&rev.id, 2));
        assert!(cache.read(&rev.id, 2).is_none());
        assert!(!cache.direct(&rev.id, 1));
    }

    #[test]
    fn advancing_one_busy_region_preserves_other_cached_heads() {
        let mut cache = RegionCache::default();
        let ids: Vec<_> = (0..BODY_SLOTS)
            .map(|i| ObjectId {
                kind: "environment-region".into(),
                random: i as u128,
            })
            .collect();
        let data = ObjectData {
            bytes: vec![42; MAX_BYTES + 1],
            references: Vec::new(),
        };
        for id in &ids {
            cache.remember(RegionEntry::new(id, &data), 1);
        }
        let busy = ids.last().unwrap();
        for version in 2..=5 {
            cache.remember(RegionEntry::new(busy, &data), version);
        }
        for id in &ids[..BODY_SLOTS - 1] {
            assert!(cache.read(id, 1).is_some());
        }
        assert!(cache.read(busy, 4).is_none());
        assert!(cache.read(busy, 5).is_some());
    }

    #[test]
    fn large_bodies_follow_exact_revisions_and_can_be_evicted_independently() {
        let mut cache = RegionCache::default();
        let id = ObjectId {
            kind: "environment-region".into(),
            random: 1,
        };
        let mut data = ObjectData {
            bytes: vec![1; MAX_BYTES + 1],
            references: Vec::new(),
        };
        cache.remember(RegionEntry::new(&id, &data), 1);
        data.bytes[0] = 2;
        cache.remember(RegionEntry::new(&id, &data), 2);
        assert_eq!(cache.read(&id, 1).unwrap().bytes[0], 1);
        assert_eq!(cache.read(&id, 2).unwrap().bytes[0], 2);
        assert!(cache.read(&id, 3).is_none());
        for revision in 3..=BODY_SLOTS as u64 + 1 {
            cache.remember(RegionEntry::new(&id, &data), revision);
        }
        assert!(cache.read(&id, 1).is_none());
        assert!(cache.read(&id, 2).is_some());
        cache.forget(&id);
        assert!(cache.read(&id, 2).is_none());
    }
}
