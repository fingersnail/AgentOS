//! Only the owner of the last pin produces a release. Its destructor may run
//! under a row or graph lock, so it hands off exact keys without taking either.
use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::VecDeque;
use core::sync::atomic::AtomicUsize;

pub(super) enum Release {
    Root(ContentHash, usize),
    Deleted(ObjectId),
    Parked(ParkedRecord),
}

// Drop can run inside the graph, a history transaction, or a caller's lock.
// Producers take only this queue lock. Consumers detach their batch before
// touching histories, the block graph, or a swap extent.
pub(super) struct Releases {
    queue: ThreadLock<VecDeque<Release>>,
    queued: AtomicUsize,
    pub(super) candidates_left: AtomicBool,
}

impl Default for Releases {
    fn default() -> Self {
        Self {
            queue: ThreadLock::new(VecDeque::new()),
            queued: AtomicUsize::new(0),
            candidates_left: AtomicBool::new(false),
        }
    }
}

impl Releases {
    pub(super) fn queued(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }

    pub(super) fn pending(&self) -> bool {
        self.queued() != 0 || self.candidates_left.load(Ordering::Acquire)
    }

    fn enqueue(&self, insert: impl FnOnce(&mut VecDeque<Release>)) {
        // A last pin can drop outside a store lock. Keep its carrier running
        // until unlock, even if another local carrier needs the queue under GC.
        self.queue.with(|queue| {
            insert(queue);
            self.queued.store(queue.len(), Ordering::Release);
        });
    }

    fn release(&self, roots: &[ContentHash], count: usize, parked: Option<ParkedRecord>) {
        if (roots.is_empty() || count == 0) && parked.is_none() {
            return;
        }
        self.enqueue(|queue| {
            if count != 0 {
                queue.extend(roots.iter().map(|&hash| Release::Root(hash, count)));
            }
            queue.extend(parked.map(Release::Parked));
        });
    }

    pub(super) fn take(&self, limit: usize) -> VecDeque<Release> {
        if self.queued() == 0 {
            return VecDeque::new();
        }
        self.queue.with(|queue| {
            let batch = if queue.len() <= limit {
                core::mem::take(queue)
            } else {
                queue.drain(..limit).collect()
            };
            self.queued.store(queue.len(), Ordering::Release);
            batch
        })
    }
}

pub(super) struct DeletedHistory {
    pub id: ObjectId,
    pub releases: Arc<Releases>,
}
impl Drop for DeletedHistory {
    fn drop(&mut self) {
        self.releases
            .enqueue(|queue| queue.push_back(Release::Deleted(self.id.clone())));
    }
}

pub(super) struct Retirement {
    releases: Arc<Releases>,
    pins: ThreadLock<RetiredPins>,
}

#[derive(Default)]
struct RetiredPins {
    sets: usize,
    parked: Option<ParkedRecord>,
    deleted: Option<Arc<DeletedHistory>>,
}

impl MemoryVersion {
    fn retire(&self, releases: &Arc<Releases>, change: impl FnOnce(&mut RetiredPins)) {
        // Pin state is rare. Competing initializers publish a fully built box
        // without waiting for a carrier that may have been switched out.
        let retired = self.retirement.get_or_init(|| {
            Box::new(Retirement {
                releases: releases.clone(),
                pins: ThreadLock::new(RetiredPins::default()),
            })
        });
        retired.pins.with(change);
    }

    pub(super) fn release_resident(data: Arc<Self>, releases: &Arc<Releases>) {
        if data.reclaimable_blocks.is_empty() {
            return;
        }
        match Arc::try_unwrap(data) {
            Ok(data) => releases.release(&data.reclaimable_blocks, 1, None),
            Err(pin) => pin.retire(releases, |r| r.sets += 1),
        }
    }

    pub(super) fn hold_deleted(&self, token: &Arc<DeletedHistory>) {
        self.retire(&token.releases, |r| r.deleted = Some(token.clone()));
    }

    pub(super) fn has_parked_record(&self) -> bool {
        self.retirement
            .get()
            .is_some_and(|r| r.pins.with(|pins| pins.parked.is_some()))
    }

    pub(super) fn hold_record(&self, releases: &Arc<Releases>, record: ParkedRecord) {
        self.retire(releases, |r| {
            r.parked.get_or_insert(record);
        });
    }
}

impl Drop for MemoryVersion {
    fn drop(&mut self) {
        if let Some(retired) = self.retirement.get() {
            let (sets, parked) = retired.pins.with(|pins| (pins.sets, pins.parked.take()));
            retired
                .releases
                .release(&self.reclaimable_blocks, sets, parked);
        }
    }
}

struct BlockPin {
    hash: ContentHash,
    releases: Arc<Releases>,
}
impl Drop for BlockPin {
    fn drop(&mut self) {
        self.releases
            .release(core::slice::from_ref(&self.hash), 1, None);
    }
}
impl MemoryState {
    pub(super) fn block_pin(&mut self, hash: ContentHash) -> Arc<dyn core::any::Any + Send + Sync> {
        if !self.gc_enabled {
            return Arc::new(());
        }
        *self.root_counts.entry(hash).or_default() += 1;
        Arc::new(BlockPin {
            hash,
            releases: self.releases.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Mutex as HostMutex;

    struct Lock<T>(HostMutex<T>);
    impl<T: Send> Locked<T> for Lock<T> {
        fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
            f(&mut self.0.try_lock().expect("graph/row lock reentered"))
        }
    }

    #[test]
    fn resubmitting_known_bytes_reuses_the_payload_and_preserves_permanent_ownership() {
        let store = MemoryStore::partitioned(|s| Lock(HostMutex::new(s))).with_gc_enabled(true);
        let data = alloc::vec![25; 65536];
        let hash = store.put_reclaimable_block(&data).unwrap();
        let first = store.shared_block(hash).unwrap();
        assert!(Arc::ptr_eq(&first, &store.resident_or_copy_block(&hash, &data).unwrap()));
        assert!(matches!(store.resident_or_copy_block(&hash, b"different"), Err(ObjectError::Storage)));
        assert_eq!(store.put_block(&data).unwrap(), hash);
        drop(first);
        store.collect_reclaimable_blocks();
        assert_eq!(&store.shared_block(hash).unwrap()[..], data.as_slice());
    }

    #[test]
    fn cold_owned_block_keeps_the_incoming_buffer() {
        let store = MemoryStore::partitioned(|s| Lock(HostMutex::new(s)));
        let data = alloc::vec![19; 65536];
        let address = data.as_ptr();
        let hash = store.put_owned_block(data).unwrap();
        assert_eq!(store.shared_block(hash).unwrap().as_ptr(), address);
        assert_eq!(store.get_block(hash).unwrap()[65535], 19);
    }

    #[test]
    fn concurrent_resident_releases_publish_one_final_root_count() {
        let releases = Arc::new(Releases::default());
        let hash = ContentHash::of(b"shared pinned root");
        let data = Arc::new(MemoryVersion {
            retirement: Default::default(),
            payload: MemoryPayload::Bytes(ObjectData {
                bytes: Vec::new(),
                references: Vec::new(),
            }),
            reclaimable_blocks: alloc::vec![hash],
        });
        let ready = std::sync::Barrier::new(4);
        std::thread::scope(|threads| {
            for _ in 0..4 {
                let pin = data.clone();
                let (ready, releases) = (&ready, &releases);
                threads.spawn(move || {
                    ready.wait();
                    MemoryVersion::release_resident(pin, releases);
                });
            }
        });
        assert_eq!(releases.queued(), 0);
        drop(data);
        let mut batch = releases.take(64);
        assert!(matches!(batch.pop_front(), Some(Release::Root(key, 4)) if key == hash));
        assert!(batch.is_empty());
    }

    #[test]
    fn final_revision_drop_inside_graph_and_history_locks_only_enqueues() {
        let store = MemoryStore::partitioned(|s| Lock(HostMutex::new(s))).with_gc_enabled(true);
        let id = ObjectId {
            kind: "context".into(),
            random: 3,
        };
        let root = store.put_reclaimable_block(b"unlinked on drop").unwrap();
        let data = || ObjectData {
            bytes: Vec::new(),
            references: Vec::new(),
        };
        let version = store
            .write_with_reclaimable_blocks(&id, data(), &[root])
            .unwrap();
        let pin = store
            .retain_version(&ObjectVersion {
                id: id.clone(),
                version,
            })
            .unwrap();
        store.delete(&id).unwrap();
        let block = Arc::downgrade(&store.shared_block(root).unwrap());
        store.with_graph(histories::bit(&id), |_| drop(pin));
        assert!(block.upgrade().is_some());
        assert_eq!(store.sweep_pin_releases(), 2);
        assert!(block.upgrade().is_none());
        assert_eq!(store.read(&id, Some(version)), Err(ObjectError::NotFound));
    }
}
