use super::{MemoryState, MemoryStore, SwapArea};
extern crate std;
use alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use iface_block::{BlockDevice, BlockError};
use iface_object::{
    AgentImage, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
    PAGE_SIZE, PageRecord, PageReplacement, RegionPages, SwapStore,
};
use iface_platform::Locked;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Barrier, Mutex, mpsc};
use std::{thread, time::Duration};

struct ContextIds(AtomicU64);

impl iface_platform::Entropy for ContextIds {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), iface_platform::PlatformError> {
        let id = self.0.fetch_add(1, AtomicOrdering::Relaxed) as u128;
        bytes.copy_from_slice(&id.to_le_bytes());
        Ok(())
    }
}

struct ContextSink;

impl iface_object::ChangeSink for ContextSink {
    fn changed(&self, _: iface_object::ObjectChange) {}
}

// Pause one real context write after its sealed block is inserted but before
// the caller can publish a version that roots it.
struct StagedContextStore {
    inner: MemoryStore<HostLock<MemoryState>>,
    target: [u8; 1],
    armed: AtomicBool,
    staged: Barrier,
    resume: Barrier,
}

impl StagedContextStore {
    fn pause_after_target_insert(&self, bytes: &[u8]) {
        if bytes.starts_with(&self.target) && self.armed.swap(false, AtomicOrdering::SeqCst) {
            self.staged.wait();
            self.resume.wait();
        }
    }
}

impl ObjectStore for StagedContextStore {
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        self.inner.write(id, data)
    }

    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        self.inner.read(id, version)
    }

    fn retain_version(
        &self,
        revision: &ObjectVersion,
    ) -> Result<iface_object::VersionHandle, ObjectError> {
        self.inner.retain_version(revision)
    }

    fn reclaimable_blocks(
        &self,
        revision: &ObjectVersion,
    ) -> Result<Vec<iface_object::ContentHash>, ObjectError> {
        self.inner.reclaimable_blocks(revision)
    }

    fn write_with_reclaimable_blocks(
        &self,
        id: &ObjectId,
        data: ObjectData,
        roots: &[iface_object::ContentHash],
    ) -> Result<u64, ObjectError> {
        self.inner.write_with_reclaimable_blocks(id, data, roots)
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.inner.delete(id)
    }

    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.inner.list(kind)
    }

    fn put_block(&self, bytes: &[u8]) -> Result<iface_object::ContentHash, ObjectError> {
        self.inner.put_block(bytes)
    }

    fn put_reclaimable_block(
        &self,
        bytes: &[u8],
    ) -> Result<iface_object::ContentHash, ObjectError> {
        let hash = self.inner.put_reclaimable_block(bytes)?;
        self.pause_after_target_insert(bytes);
        Ok(hash)
    }

    fn put_reclaimable_block_pinned(
        &self,
        bytes: &[u8],
    ) -> Result<
        (
            iface_object::ContentHash,
            Arc<dyn core::any::Any + Send + Sync>,
        ),
        ObjectError,
    > {
        let (hash, lease) = self.inner.put_reclaimable_block_pinned(bytes)?;
        self.pause_after_target_insert(bytes);
        Ok((hash, lease))
    }

    fn collect_reclaimable_blocks(&self) {
        self.inner.collect_reclaimable_blocks();
    }

    fn shared_block(&self, hash: iface_object::ContentHash) -> Result<Arc<iface_object::ResidentBlock>, ObjectError> {
        self.inner.shared_block(hash)
    }

    fn get_block(&self, hash: iface_object::ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.inner.get_block(hash)
    }
}

fn check_concurrent_context_seal(gc_enabled: bool) -> bool {
    use context::ContextService;
    use iface_context::{Contexts, Part, SegmentKind};
    use objects::Manager;
    use std::sync::Arc;

    let store = Arc::new(StagedContextStore {
        inner: MemoryStore::partitioned(HostLock::new).with_gc_enabled(gc_enabled),
        target: *b"S",
        armed: AtomicBool::new(false),
        staged: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let objects = Arc::new(Manager::new(
        Arc::new(ContextIds(AtomicU64::new(1))),
        Arc::new(ContextSink),
        HostLock::new,
    ));
    let contexts =
        ContextService::install(objects, store.clone())
            .unwrap();
    let first = contexts.create(SegmentKind::User).unwrap();
    let second = contexts.create(SegmentKind::User).unwrap();
    contexts
        .append(&first, Part::Text("first writer".into()))
        .unwrap();
    let snapshot = contexts.snapshot_pinned(&first).unwrap();
    store.armed.store(true, AtomicOrdering::SeqCst);

    let (concurrent_append, sealed) = thread::scope(|scope| {
        let writer = scope.spawn(|| contexts.seal(&first, SegmentKind::Model));
        store.staged.wait();
        let append = contexts.append(&second, Part::Text("independent writer".into()));
        store.resume.wait();
        (append, writer.join().unwrap())
    });
    let visible = sealed.and_then(|hash| contexts.read_sealed(hash).map(|s| s.body.parts.clone()));
    assert_eq!(snapshot.version, 2);
    concurrent_append.is_ok() && visible == Ok(vec![Part::Text("first writer".into())])
}

#[test]
fn concurrent_context_seal_keeps_unpublished_block_alive_during_gc() {
    assert!(check_concurrent_context_seal(false));
    assert!(check_concurrent_context_seal(true));
}

type StagedContexts = context::ContextService;

fn no_context_setup(_: &StagedContexts, _: &ObjectId) {}

fn setup_open_base(contexts: &StagedContexts, id: &ObjectId) {
    use iface_context::{Contexts, Part};
    contexts.append(id, Part::Text("open base".into())).unwrap();
}

fn setup_directory_page(contexts: &StagedContexts, id: &ObjectId) {
    use iface_context::{Contexts, Part, SegmentKind};
    for _ in 0..16 {
        contexts
            .append(id, Part::Text("page entry".into()))
            .unwrap();
        contexts.seal(id, SegmentKind::User).unwrap();
    }
}

fn append_context_part(contexts: &StagedContexts, id: &ObjectId) -> Result<(), ObjectError> {
    use iface_context::{Contexts, Part};
    contexts.append(id, Part::Text("staged append".into()))
}

fn seal_context_segment(contexts: &StagedContexts, id: &ObjectId) -> Result<(), ObjectError> {
    use iface_context::{Contexts, SegmentKind};
    contexts.seal(id, SegmentKind::Model).map(|_| ())
}

fn append_and_seal_context_segment(
    contexts: &StagedContexts,
    id: &ObjectId,
) -> Result<(), ObjectError> {
    use iface_context::{Contexts, Part, SegmentKind};
    contexts.append(id, Part::Text("directory tail".into()))?;
    contexts.seal(id, SegmentKind::Model).map(|_| ())
}

fn check_concurrent_pending_block(
    target: [u8; 1],
    prepare: fn(&StagedContexts, &ObjectId),
    write: fn(&StagedContexts, &ObjectId) -> Result<(), ObjectError>,
) -> bool {
    use context::ContextService;
    use iface_context::{Contexts, Part, SegmentKind};
    use objects::Manager;
    use std::sync::Arc;

    let store = Arc::new(StagedContextStore {
        inner: MemoryStore::partitioned(HostLock::new).with_gc_enabled(true),
        target,
        armed: AtomicBool::new(false),
        staged: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let objects = Arc::new(Manager::new(
        Arc::new(ContextIds(AtomicU64::new(1))),
        Arc::new(ContextSink),
        HostLock::new,
    ));
    let contexts =
        ContextService::install(objects, store.clone())
            .unwrap();
    let first = contexts.create(SegmentKind::User).unwrap();
    let second = contexts.create(SegmentKind::User).unwrap();
    prepare(&contexts, &first);
    store.armed.store(true, AtomicOrdering::SeqCst);

    let (independent_write, staged_write) = thread::scope(|scope| {
        let writer = scope.spawn(|| write(&contexts, &first));
        store.staged.wait();
        let independent = contexts.append(&second, Part::Text("independent writer".into()));
        store.resume.wait();
        (independent, writer.join().unwrap())
    });
    independent_write.is_ok() && staged_write.is_ok() && contexts.snapshot(&first).is_ok()
}

#[test]
fn concurrent_context_writers_pin_every_unpublished_block_format_during_gc() {
    assert!(check_concurrent_pending_block(
        *b"S",
        |contexts, id| {
            use iface_context::{Contexts, Part};
            contexts
                .append(id, Part::Text("before seal".into()))
                .unwrap();
        },
        seal_context_segment,
    ));
    assert!(check_concurrent_pending_block(
        *b"O",
        no_context_setup,
        append_context_part,
    ));
    assert!(check_concurrent_pending_block(
        *b"P",
        setup_open_base,
        append_context_part,
    ));
    assert!(check_concurrent_pending_block(
        *b"T",
        |contexts, id| {
            use iface_context::{Contexts, Part};
            contexts.begin_output(id, id).unwrap();
            contexts
                .append_output(id, id, Part::Text("pending text".into()))
                .unwrap();
        },
        append_context_part,
    ));
    assert!(check_concurrent_pending_block(
        *b"D",
        setup_directory_page,
        append_and_seal_context_segment,
    ));
}

#[test]
fn pinned_context_snapshot_keeps_sealed_block_alive_after_delete() {
    use context::ContextService;
    use iface_context::{Contexts, Part, SegmentKind};
    use iface_object::Objects;
    use objects::Manager;
    use std::sync::Arc;

    for gc_enabled in [false, true] {
        let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(gc_enabled));
        let objects = Arc::new(Manager::new(
            Arc::new(ContextIds(AtomicU64::new(1))),
            Arc::new(ContextSink),
            HostLock::new,
        ));
        let contexts = ContextService::install(objects.clone(), store.clone())
        .unwrap();
        let id = contexts.create(SegmentKind::User).unwrap();
        contexts
            .append(&id, Part::Text("held across deletion".into()))
            .unwrap();
        let hash = contexts.seal(&id, SegmentKind::Model).unwrap();
        let pin = contexts.snapshot_pinned(&id).unwrap();
        objects.delete(&id).unwrap();

        assert_eq!(objects.read(&id, None), Err(ObjectError::NotFound));
        assert!(store.get_block(hash).is_ok(), "gc_enabled={gc_enabled}");
        drop(pin);
        store.collect_reclaimable_blocks();
        if gc_enabled {
            assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
        } else {
            assert!(store.get_block(hash).is_ok());
        }
    }
}

struct HostLock<T>(Mutex<T>);
impl<T> HostLock<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
}
impl<T: Send> Locked<T> for HostLock<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}
fn data(bytes: &[u8]) -> ObjectData {
    ObjectData {
        bytes: bytes.into(),
        references: Vec::new(),
    }
}

struct CountedLock {
    state: HostLock<MemoryState>,
    acquisitions: Arc<AtomicUsize>,
}

impl Locked<MemoryState> for CountedLock {
    fn with<R>(&self, operation: impl FnOnce(&mut MemoryState) -> R) -> R {
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
        self.state.with(operation)
    }
}

fn counted_store() -> (MemoryStore<CountedLock>, Vec<Arc<AtomicUsize>>) {
    let mut locks = Vec::new();
    let store = MemoryStore::partitioned(|state| {
        let acquisitions = Arc::new(AtomicUsize::new(0));
        locks.push(acquisitions.clone());
        CountedLock {
            state: HostLock::new(state),
            acquisitions,
        }
    })
    .with_gc_enabled(true);
    (store, locks)
}

#[test]
fn dropping_snapshots_of_live_contexts_skips_the_shared_block_graph() {
    use context::ContextService;
    use iface_context::{Contexts, Part, SegmentKind};
    use iface_object::Objects;
    use objects::Manager;

    let (store, locks) = counted_store();
    let store = Arc::new(store);
    let objects = Arc::new(Manager::new(
        Arc::new(ContextIds(AtomicU64::new(1))),
        Arc::new(ContextSink),
        HostLock::new,
    ));
    let contexts =
        ContextService::install(objects.clone(), store.clone())
            .unwrap();
    let mut pins = Vec::new();
    for _ in 0..128 {
        let id = contexts.create(SegmentKind::User).unwrap();
        pins.push(contexts.snapshot_pinned(&id).unwrap());
    }
    locks[0].store(0, Ordering::Relaxed);
    drop(pins);
    assert_eq!(locks[0].load(Ordering::Relaxed), 0);

    let id = contexts.create(SegmentKind::User).unwrap();
    contexts
        .append(&id, Part::Text("last owner".into()))
        .unwrap();
    let hash = contexts.seal(&id, SegmentKind::Model).unwrap();
    let pin = contexts.snapshot_pinned(&id).unwrap();
    objects.delete(&id).unwrap();
    assert!(store.get_block(hash).is_ok());
    locks[0].store(0, Ordering::Relaxed);
    drop(pin);
    assert!(locks[0].load(Ordering::Relaxed) > 0);
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
}

#[test]
fn independent_object_writes_reads_and_pins_only_lock_their_version_shards() {
    let (store, locks) = counted_store();
    for count in &locks {
        count.store(0, Ordering::Relaxed);
    }
    let first = id("note", 1);
    let second = id("note", 2);
    for target in [&first, &second] {
        let version = store.write(target, data(b"old")).unwrap();
        let revision = ObjectVersion {
            id: target.clone(),
            version,
        };
        let pinned = store.retain_version(&revision).unwrap();
        store.write(target, data(b"new")).unwrap();
        assert_eq!(
            store.read(target, Some(version)).unwrap().data,
            data(b"old")
        );
        assert_eq!(store.latest_version(target).unwrap(), version + 1);
        drop(pinned);
    }
    assert_eq!(locks[0].load(Ordering::Relaxed), 0);
    assert_eq!(
        locks[1..]
            .iter()
            .filter(|n| n.load(Ordering::Relaxed) > 0)
            .count(),
        2
    );
    let replace = |id: &ObjectId, version| {
        (
            ObjectVersion {
                id: id.clone(),
                version,
            },
            data(b"atomic"),
        )
    };
    for (random, context) in [(1, &second), (2, &first), (17, &first)] {
        let owner = id("agent", random);
        store.write(&owner, agent_data(b"warm", context)).unwrap();
        let before = locks[0].load(Ordering::Relaxed);
        let image = store
            .cached_paging_image(&owner, &|data| Ok(&data.references[0].target))
            .unwrap();
        assert!(store.paging_generation(&image).unwrap().is_current());
        assert_eq!(locks[0].load(Ordering::Relaxed), before);
    }
    let tx = store.atomic_writes().unwrap();
    assert!(
        tx.replace_many(vec![replace(&first, 2), replace(&second, 1)])
            .is_err()
    );
    assert_eq!(store.read(&first, None).unwrap().data, data(b"new"));
    tx.replace_many(vec![replace(&first, 2), replace(&second, 2)])
        .unwrap();
    assert!(locks[0].load(Ordering::Relaxed) > 0);
    assert_eq!(store.latest_version(&first).unwrap(), 3);
    assert_eq!(store.latest_version(&second).unwrap(), 3);
}

fn agent_data(bytes: &[u8], context: &ObjectId) -> ObjectData {
    ObjectData {
        bytes: bytes.into(),
        references: vec![iface_object::Reference {
            target: context.clone(),
            kind: iface_object::ReferenceKind::Strong,
        }],
    }
}

#[test]
fn streamed_roots_own_the_chain_through_swap_and_discard_decoded_bodies_on_eviction() {
    use iface_context::{Contexts, Part, SegmentKind};
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(true));
    let objects = Arc::new(objects::Manager::new(
        Arc::new(ContextIds(AtomicU64::new(1))),
        Arc::new(ContextSink),
        HostLock::new,
    ));
    let service = context::ContextService::install(objects.clone(), store.clone())
    .unwrap();
    let ctx = service.create(SegmentKind::User).unwrap();
    service.append(&ctx, Part::Text("source".into())).unwrap();
    let sealed = service.seal(&ctx, SegmentKind::Model).unwrap();
    let writer = id("model", 841);
    service.begin_output(&ctx, &writer).unwrap();
    for i in 0..64 {
        service.append(&ctx, Part::Bytes(vec![i])).unwrap();
    }
    let full = Part::Text("x".repeat(255));
    for part in [
        full.clone(),
        Part::Text("after".into()),
        Part::Text(" restore".into()),
    ] {
        service.append_output(&ctx, &writer, part).unwrap();
    }
    let row = store.read(&ctx, None).unwrap();
    let roots = store.reclaimable_blocks(&row.revision).unwrap();
    assert_eq!(roots.len(), 2, "immutable base and final fragment");
    let body = service.read_sealed(sealed).unwrap().body;
    let weak = Arc::downgrade(&body);
    drop(body);
    let owner = id("agent", 840);
    store.write(&owner, agent_data(b"owner", &ctx)).unwrap();
    let image = AgentImage::new(store.read(&owner, None).unwrap(), row);
    let swapped = store.prepare_page_out_image(&image).unwrap();
    assert!(swapped.blocks.len() >= 66);
    store.page_out_image(&image).unwrap();
    assert!(weak.upgrade().is_none());
    store.restore_page_in_image(&swapped).unwrap();
    assert_eq!(
        store.reclaimable_blocks(&image.context.revision).unwrap(),
        roots
    );
    let snapshot = service.snapshot(&ctx).unwrap();
    let iface_context::Segment::Open(tail) = &snapshot.segments[1].segment else {
        panic!("open tail")
    };
    assert_eq!(tail.parts.len(), 67);
    assert_eq!(tail.parts[0], Part::Bytes(vec![0]));
    assert_eq!(tail.parts[63], Part::Bytes(vec![63]));
    assert_eq!(
        tail.parts[64..],
        [
            full,
            Part::Text("after".into()),
            Part::Text(" restore".into())
        ]
    );
    service.rollback_output(&ctx, &writer).unwrap();
    let restored = service.view(&ctx, &[1]).unwrap();
    let iface_context::Segment::Open(tail) = &restored.segments[0] else {
        panic!("open tail")
    };
    assert_eq!(tail.parts.len(), 64);
    store.delete(&owner).unwrap();
    iface_object::Objects::delete(objects.as_ref(), &ctx).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.store_usage().unwrap().blocks, 0);
}

#[test]
fn page_out_replaces_rows_with_cold_placeholders_and_restores_reclaimable_blocks() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let owner = id("agent", 901);
    let context = id("context", 902);
    let payload = vec![0x5a; 128 * 1024];
    let hash = store.put_reclaimable_block(&payload).unwrap();
    let agent_version = store.write(&owner, agent_data(b"agent", &context)).unwrap();
    store
        .write_with_reclaimable_blocks(&context, data(b"prior context"), &[hash])
        .unwrap();
    let context_version = store
        .write_with_reclaimable_blocks(&context, data(b"context"), &[hash])
        .unwrap();
    let image = AgentImage::new(
        store.read(&owner, Some(agent_version)).unwrap(),
        store.read(&context, Some(context_version)).unwrap(),
    );
    let resident = store.pin_paging_image(&image).unwrap();
    let swapped = store.prepare_page_out_image(&resident).unwrap();
    assert_eq!(swapped.blocks, vec![(hash, payload.clone())]);
    let before = store.store_usage().unwrap().bytes;

    store.page_out_image(&resident).unwrap();
    drop(resident);
    store.collect_reclaimable_blocks();
    assert_eq!(store.latest_version(&owner), Ok(agent_version));
    assert_eq!(store.latest_version(&context), Ok(context_version));
    assert_eq!(
        store.read(&context, Some(context_version)),
        Err(ObjectError::NotFound)
    );
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
    assert!(before - store.store_usage().unwrap().bytes >= payload.len());

    store.restore_page_in_image(&swapped).unwrap();
    assert_eq!(
        store.read(&owner, None).unwrap().data,
        agent_data(b"agent", &context)
    );
    assert_eq!(store.read(&context, None).unwrap().data, data(b"context"));
    assert_eq!(store.get_block(hash).unwrap(), payload);
    store.page_out_image(&image).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
}

#[test]
fn read_latest_for_paging_pins_blocks_before_a_concurrent_delete_can_collect_them() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let owner = id("agent", 903);
    let payload = vec![0x6b; 4096];
    let hash = store.put_reclaimable_block(&payload).unwrap();
    store
        .write_with_reclaimable_blocks(&owner, data(b"agent"), &[hash])
        .unwrap();

    let (record, pin) = store.read_latest_for_paging_pinned(&owner).unwrap();
    assert_eq!(record.data, data(b"agent"));
    store.write(&owner, data(b"v2")).unwrap();
    store.write(&owner, data(b"v3")).unwrap();
    let image = AgentImage::new(record.clone(), record.clone());
    let installed = store.pin_paging_image(&image).unwrap();
    assert_eq!(pin.read().unwrap(), record);
    drop(installed);
    store.delete(&owner).unwrap();
    assert_eq!(store.get_block(hash), Ok(payload.clone()));

    drop(pin);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
}

#[test]
fn deleting_a_swapped_pair_releases_restored_blocks_and_prevents_recursive_faults() {
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(true));
    let owner = id("agent", 87);
    let context = id("context", 88);
    let hash = store.put_reclaimable_block(b"sealed").unwrap();
    store.write(&owner, agent_data(b"a", &context)).unwrap();
    store
        .write_with_reclaimable_blocks(&context, data(b"c"), &[hash])
        .unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );
    let swap = store.prepare_page_out_image(&image).unwrap();
    store.page_out_image(&image).unwrap();
    let weak = Arc::downgrade(&store);
    store.set_page_in_handler(Arc::new(move |owner| {
        let store = weak.upgrade().unwrap();
        assert_eq!(store.read(owner, None), Err(ObjectError::Conflict));
        store.restore_page_in_image(&swap)
    }));
    store.delete_many(&[owner, context]).unwrap();
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
    assert_eq!(store.store_usage().unwrap().bytes, 0);
}

#[test]
fn native_context_read_keeps_its_owner_cold_and_preserves_block_roots() {
    let disk = Arc::new(RamDisk::new(512));
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new)
        .with_gc_enabled(true)
        .with_native_swap(area.clone());
    let owner = id("agent", 940);
    let context = id("context", 941);
    let root = store.put_reclaimable_block(b"paged conversation").unwrap();
    store
        .write_with_reclaimable_blocks(&context, data(b"head"), &[root])
        .unwrap();
    store
        .write(&owner, agent_data(&vec![0x41; 8192], &context))
        .unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );
    let head = store.prepare_page_out_image(&image).unwrap();
    area.write_image(&head).unwrap();
    store.page_out_image(&image).unwrap();
    store.collect_evicted_blocks(&head);

    let before = disk.read_bytes.load(Ordering::Relaxed);
    assert_eq!(store.read(&context, None).unwrap(), image.context);
    assert!(disk.read_bytes.load(Ordering::Relaxed) - before < 1024);
    assert_eq!(
        store
            .swapped_owners_for_test(&image.context.revision)
            .unwrap(),
        vec![owner.clone()]
    );
    assert_eq!(
        store
            .swapped_owners_for_test(&image.agent.revision)
            .unwrap(),
        vec![owner.clone()]
    );
    assert_eq!(&store.get_block(root).unwrap()[..], b"paged conversation");

    store
        .restore_page_in_image(&area.read_image(&owner).unwrap().unwrap())
        .unwrap();
    area.remove_image(&owner).unwrap();
    assert_eq!(store.read(&owner, None).unwrap(), image.agent);
    assert_eq!(store.read(&context, None).unwrap(), image.context);
    assert!(
        store
            .swapped_owners_for_test(&image.context.revision)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn context_read_racing_a_write_observes_the_new_head_after_io() {
    let disk = ControlledDisk::new(256);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_native_swap(area.clone()));
    let owner = id("agent", 942);
    let context = id("context", 943);
    store.write(&context, data(b"old")).unwrap();
    store
        .write(&owner, agent_data(b"program", &context))
        .unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );
    area.write_image(&image).unwrap();
    store.page_out_image(&image).unwrap();

    let restores = Arc::new(AtomicUsize::new(0));
    let seen = restores.clone();
    let weak = Arc::downgrade(&store);
    store.set_page_in_handler(Arc::new(move |requested| {
        assert_eq!(requested, &image.agent.revision.id);
        seen.fetch_add(1, Ordering::Relaxed);
        weak.upgrade().unwrap().restore_page_in_image(&image)?;
        area.remove_image(requested)
    }));
    let gate = IoGate::new();
    *disk.read_gate.lock().unwrap() = Some(gate.clone());
    thread::scope(|scope| {
        let reader = scope.spawn(|| store.read(&context, None));
        gate.entered.wait();
        let new_version = store.write(&context, data(b"new")).unwrap();
        gate.release.wait();
        let actual = reader.join().unwrap().unwrap();
        assert_eq!(actual.revision.version, new_version);
        assert_eq!(actual.data, data(b"new"));
    });
    assert_eq!(restores.load(Ordering::Relaxed), 1);
}

#[test]
fn mismatched_context_revision_uses_the_complete_owner_restore() {
    use super::BlockSwap;
    let disk = Arc::new(RamDisk::new(256));
    let area = Arc::new(SwapArea::new(disk, HostLock::new).unwrap());
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_native_swap(area.clone()));
    let owner = id("agent", 944);
    let context = id("context", 945);
    store.write(&context, data(b"authoritative")).unwrap();
    store
        .write(&owner, agent_data(b"program", &context))
        .unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );
    area.write_image(&image).unwrap();
    store.page_out_image(&image).unwrap();
    assert!(
        area.read_context(&image.agent.revision, &image.context.revision)
            .unwrap()
            .is_some()
    );
    let mut other = image.context.clone();
    other.revision.version += 1;
    other.data = data(b"different revision");
    area.write_image(&AgentImage::new(image.agent.clone(), other))
        .unwrap();
    assert!(
        area.read_context(&image.agent.revision, &image.context.revision)
            .unwrap()
            .is_none()
    );

    let restores = Arc::new(AtomicUsize::new(0));
    let seen = restores.clone();
    let weak = Arc::downgrade(&store);
    store.set_page_in_handler(Arc::new(move |requested| {
        assert_eq!(requested, &image.agent.revision.id);
        seen.fetch_add(1, Ordering::Relaxed);
        weak.upgrade().unwrap().restore_page_in_image(&image)
    }));
    assert_eq!(
        store.read(&context, None).unwrap().data,
        data(b"authoritative")
    );
    assert_eq!(restores.load(Ordering::Relaxed), 1);
}

#[test]
fn direct_read_pages_in_a_cold_context_through_its_owner() {
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(true));
    let owner = id("agent", 921);
    let context = id("context", 922);
    let agent_version = store.write(&owner, agent_data(b"agent", &context)).unwrap();
    let context_version = store.write(&context, data(b"cold context")).unwrap();
    let resident = AgentImage::new(
        store.read(&owner, Some(agent_version)).unwrap(),
        store.read(&context, Some(context_version)).unwrap(),
    );
    let swapped = store.prepare_page_out_image(&resident).unwrap();
    store.page_out_image(&resident).unwrap();

    let weak = Arc::downgrade(&store);
    let paging_owner = owner.clone();
    store.set_page_in_handler(Arc::new(move |requested_owner| {
        if requested_owner != &paging_owner {
            return Err(ObjectError::NotFound);
        }
        weak.upgrade()
            .ok_or(ObjectError::NotFound)?
            .restore_page_in_image(&swapped)
    }));

    assert_eq!(
        store.read(&context, None).unwrap().data,
        data(b"cold context")
    );
    assert_eq!(
        store.read(&owner, None).unwrap().data,
        agent_data(b"agent", &context)
    );
}

#[test]
fn page_out_preserves_a_context_until_each_resident_owner_is_swapped() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let first = id("agent", 911);
    let second = id("agent", 912);
    let context = id("context", 913);
    let first_version = store.write(&first, agent_data(b"first", &context)).unwrap();
    // Two edges from the same agent are not two independent resident owners.
    let mut second_data = agent_data(b"second", &context);
    second_data
        .references
        .push(second_data.references[0].clone());
    let second_version = store.write(&second, second_data).unwrap();
    let context_version = store.write(&context, data(b"shared context")).unwrap();
    let first_image = store
        .prepare_page_out_image(&AgentImage::new(
            store.read(&first, Some(first_version)).unwrap(),
            store.read(&context, Some(context_version)).unwrap(),
        ))
        .unwrap();
    let second_image = store
        .prepare_page_out_image(&AgentImage::new(
            store.read(&second, Some(second_version)).unwrap(),
            store.read(&context, Some(context_version)).unwrap(),
        ))
        .unwrap();

    let first_generation = store.paging_generation(&first_image).unwrap();
    let second_generation = store.paging_generation(&second_image).unwrap();
    store.page_out_image(&first_image).unwrap();
    assert!(!first_generation.is_current());
    assert!(second_generation.is_current());
    assert_eq!(
        store.read(&context, None).unwrap().data,
        data(b"shared context")
    );
    let revision = ObjectVersion {
        id: context.clone(),
        version: context_version,
    };
    assert_eq!(
        store.swapped_owners_for_test(&revision),
        Ok(vec![first.clone()])
    );

    store.page_out_image(&second_image).unwrap();
    assert!(!second_generation.is_current());
    assert_eq!(store.read(&context, None), Err(ObjectError::NotFound));
    assert_eq!(
        store.swapped_owners_for_test(&revision),
        Ok(vec![first.clone(), second.clone()])
    );

    store.restore_page_in_image(&first_image).unwrap();
    assert_eq!(
        store.read(&context, None).unwrap().data,
        data(b"shared context")
    );
    assert_eq!(
        store.swapped_owners_for_test(&revision),
        Ok(vec![second.clone()])
    );
    store.restore_page_in_image(&second_image).unwrap();
    assert_eq!(store.swapped_owners_for_test(&revision), Ok(vec![]));
}

#[test]
fn revalidating_a_resident_pair_ignores_other_writes_but_rejects_a_changed_or_deleted_row() {
    let store = MemoryStore::partitioned(HostLock::new);
    let owner = id("agent", 5);
    let context = id("context", 9);
    store.write(&owner, data(b"agent")).unwrap();
    store.write(&context, data(b"one")).unwrap();
    let snapshot = || {
        iface_object::AgentImage::new(
            store.read(&owner, None).unwrap(),
            store.read(&context, None).unwrap(),
        )
    };
    let first = store.pin_paging_image(&snapshot()).unwrap();
    let original = store.paging_generation(&first).unwrap();
    store.write(&id("other", 1), data(b"unrelated")).unwrap();
    assert!(original.is_current());
    store.write(&context, data(b"two")).unwrap();
    assert!(!original.is_current());
    assert!(store.paging_generation(&first).is_none());
    let second = store.pin_paging_image(&snapshot()).unwrap();
    let before_evict = store.paging_generation(&second).unwrap();
    store.page_out_image(&second).unwrap();
    assert!(!before_evict.is_current());
    assert!(store.paging_generation(&second).is_none());
    store.restore_page_in_image(&second).unwrap();
    let restored = store.paging_generation(&second).unwrap();
    assert!(!before_evict.is_current());
    store.delete(&owner).unwrap();
    assert!(!restored.is_current());
}

#[test]
fn volatile_store_keeps_two_versions_and_pins_older_versions_until_drop() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let object = id("test", 1);
    assert_eq!(store.write(&object, data(b"one")), Ok(1));
    let first = ObjectVersion {
        id: object.clone(),
        version: 1,
    };
    let pin = store.retain_version(&first).unwrap();
    assert_eq!(store.write(&object, data(b"two")), Ok(2));
    assert_eq!(store.write(&object, data(b"three")), Ok(3));
    assert_eq!(store.read(&object, Some(1)).unwrap().data, data(b"one"));
    assert_eq!(pin.read().unwrap().data, data(b"one"));
    assert_eq!(store.read(&object, None).unwrap().data, data(b"three"));
    assert_eq!(store.store_usage().unwrap().versions, 3);

    drop(pin);

    assert_eq!(store.read(&object, Some(1)), Err(ObjectError::NotFound));
    assert_eq!(store.store_usage().unwrap().versions, 2);
    assert_eq!(store.write(&object, data(b"four")), Ok(4));
    let latest = store
        .retain_version(&ObjectVersion {
            id: object.clone(),
            version: 4,
        })
        .unwrap();
    store.delete(&object).unwrap();
    assert_eq!(store.read(&object, None), Err(ObjectError::NotFound));
    assert_eq!(latest.read().unwrap().data, data(b"four"));
    assert_eq!(
        store.write(&object, data(b"recreate")),
        Err(ObjectError::Conflict)
    );
    assert!(store.list("test").unwrap().is_empty());
}

#[test]
fn ten_thousand_deleted_objects_release_history_entries() {
    for gc in [false, true] {
        let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(gc);
        for n in 0..10_000 {
            let object = id("result", n);
            store.write(&object, data(b"x")).unwrap();
            store.delete(&object).unwrap();
        }
        assert_eq!(store.store_usage().unwrap().bytes, 0);
    }
}

#[test]
fn updating_one_context_with_ten_thousand_live_roots() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    for n in 0..10_000u128 {
        let root = store.put_reclaimable_block(&n.to_le_bytes()).unwrap();
        store
            .write_with_reclaimable_blocks(&id("context", n), data(b"v"), &[root])
            .unwrap();
    }
    let context = id("context", 0);
    let root = store.put_reclaimable_block(b"updated").unwrap();
    let start = std::time::Instant::now();
    for _ in 0..100 {
        store
            .write_with_reclaimable_blocks(&context, data(b"update"), &[root])
            .unwrap();
    }
    std::println!("100 updates with 10k contexts: {:?}", start.elapsed());
    assert_eq!(store.store_usage().unwrap().blocks, 10_000);
}

#[test]
fn store_usage_counts_retained_versions_and_unique_unreferenced_blocks() {
    let store = MemoryStore::partitioned(HostLock::new);
    let object = id("usage", 1);
    store.write(&object, data(b"first")).unwrap();
    store.write(&object, data(b"second")).unwrap();
    let rooted = store.put_reclaimable_block(b"rooted block").unwrap();
    store
        .write_with_reclaimable_blocks(&object, data(b"third"), &[rooted])
        .unwrap();
    store.put_block(b"orphan block").unwrap();
    store.put_block(b"orphan block").unwrap();

    let usage = store.store_usage().unwrap();
    assert_eq!(usage.versions, 3);
    assert_eq!(usage.blocks, 2);
    assert!(
        usage.bytes >= b"first".len() + b"second".len() + b"third".len() + b"orphan block".len()
    );
    let kind = usage
        .by_kind
        .iter()
        .find(|kind| kind.kind == "usage")
        .unwrap();
    assert!(kind.block_bytes >= b"rooted block".len());
}

#[test]
fn collecting_another_shard_releases_local_retirements_and_honors_deleted_pins() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let first = id("context", 1);
    let deleted = id("context", 2);
    let other = id("context", 3);
    let block = store.put_reclaimable_block(b"local retirement").unwrap();
    store
        .write_with_reclaimable_blocks(&first, data(b"first"), &[block])
        .unwrap();
    store.write(&first, data(b"second")).unwrap();
    store.write(&first, data(b"third")).unwrap();

    let version = store.write(&deleted, data(b"pinned")).unwrap();
    let pin = store
        .retain_version(&ObjectVersion {
            id: deleted.clone(),
            version,
        })
        .unwrap();
    store.delete(&deleted).unwrap();
    store
        .write_with_reclaimable_blocks(&other, data(b"collect"), &[])
        .unwrap();
    assert_eq!(store.get_block(block), Err(ObjectError::NotFound));
    assert_eq!(pin.read().unwrap().data.bytes, b"pinned");
    drop(pin);
    store.collect_reclaimable_blocks();
    assert_eq!(
        store.read(&deleted, Some(version)),
        Err(ObjectError::NotFound)
    );
}

#[test]
fn revising_bytes_publishes_once_with_the_previous_references_and_block_roots() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let object = id("context", 72);
    let root = store.put_reclaimable_block(b"published segment").unwrap();
    let mut first = data(b"one");
    first.references.push(iface_object::Reference {
        target: id("segment", 5),
        kind: iface_object::ReferenceKind::Ordinary,
    });
    let version = store
        .write_with_reclaimable_blocks(&object, first.clone(), &[root])
        .unwrap();
    let pin = store
        .retain_version(&ObjectVersion {
            id: object.clone(),
            version,
        })
        .unwrap();
    let epoch = store.revision_epoch().unwrap();
    assert_eq!(store.try_revise_bytes(&object, &mut |_| Ok(None)), Ok(None));
    assert_eq!(
        store.try_revise_bytes(&object, &mut |_| Err(ObjectError::InvalidData)),
        Err(ObjectError::InvalidData)
    );
    assert_eq!(store.revision_epoch(), Some(epoch));
    assert_eq!(store.latest_version(&object), Ok(version));

    assert_eq!(
        store.try_revise_bytes(&object, &mut |previous| {
            assert_eq!(previous, &first);
            Ok(Some(b"two".to_vec()))
        }),
        Ok(Some(version + 1))
    );
    assert_eq!(store.revision_epoch(), Some(epoch + 1));
    let current = store.read(&object, None).unwrap();
    assert_eq!(current.data.bytes, b"two");
    assert_eq!(current.data.references, first.references);
    assert_eq!(
        store.reclaimable_blocks(&current.revision).unwrap(),
        vec![root]
    );
    assert_eq!(pin.read().unwrap().data, first);
    drop(pin);
    // Retire the source revision; only its successor can keep the block live.
    store.write(&object, data(b"three")).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(root).unwrap(), b"published segment");
    store.write(&object, data(b"four")).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(root), Err(ObjectError::NotFound));
}

#[test]
fn context_blocks_follow_live_version_roots_and_version_pins() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let object = id("context", 7);
    let first = store.put_reclaimable_block(b"sealed one").unwrap();
    let permanent = store.put_block(b"externally owned block").unwrap();

    assert_eq!(
        store.write_with_reclaimable_blocks(&object, data(b"v1"), &[first]),
        Ok(1)
    );
    let pin = store
        .retain_version(&ObjectVersion {
            id: object.clone(),
            version: 1,
        })
        .unwrap();
    let second = store.put_reclaimable_block(b"sealed two").unwrap();
    store
        .write_with_reclaimable_blocks(&object, data(b"v2"), &[second])
        .unwrap();
    let third = store.put_reclaimable_block(b"sealed three").unwrap();
    store
        .write_with_reclaimable_blocks(&object, data(b"v3"), &[third])
        .unwrap();
    let orphan = store.put_reclaimable_block(b"uncommitted block").unwrap();

    assert_eq!(store.read(&object, Some(1)).unwrap().data, data(b"v1"));
    assert_eq!(store.store_usage().unwrap().blocks, 4);
    assert_eq!(store.get_block(orphan), Err(ObjectError::NotFound));

    drop(pin);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(first), Err(ObjectError::NotFound));
    assert_eq!(store.get_block(second).unwrap(), b"sealed two");
    assert_eq!(store.get_block(third).unwrap(), b"sealed three");
    assert_eq!(
        store.get_block(permanent).unwrap(),
        b"externally owned block"
    );

    store.delete(&object).unwrap();
    assert_eq!(store.get_block(second), Err(ObjectError::NotFound));
    assert_eq!(store.get_block(third), Err(ObjectError::NotFound));
    assert_eq!(
        store.get_block(permanent).unwrap(),
        b"externally owned block"
    );
}

#[test]
fn garbage_collection_is_disabled_by_default() {
    let store = MemoryStore::partitioned(HostLock::new);
    let object = id("gc-default", 1);
    let first = store.put_reclaimable_block(b"first block").unwrap();
    store
        .write_with_reclaimable_blocks(&object, data(b"v1"), &[first])
        .unwrap();
    store.write(&object, data(b"v2")).unwrap();
    store.write(&object, data(b"v3")).unwrap();
    let orphan = store.put_reclaimable_block(b"uncommitted").unwrap();
    store.collect_reclaimable_blocks();

    assert_eq!(store.read(&object, Some(1)).unwrap().data, data(b"v1"));
    assert_eq!(store.get_block(first).unwrap(), b"first block");
    assert_eq!(store.get_block(orphan).unwrap(), b"uncommitted");
}

#[test]
fn region_sources_are_exact_for_bytes_pages_and_old_versions() {
    use iface_object::{Reference, ReferenceKind};
    let store = MemoryStore::partitioned(HostLock::new);
    let region = id("region", 1);
    let first = ObjectVersion {
        id: region.clone(), version: store.write(&region, data(&vec![0; PAGE_SIZE * 16])).unwrap(),
    };
    let source = ObjectVersion { id: id("other", 2), version: 19 };
    let descriptor = ObjectData {
        bytes: source.version.to_le_bytes().to_vec(),
        references: vec![Reference { target: source.id.clone(), kind: ReferenceKind::Ordinary }],
    };
    assert_eq!(store.region_source(&first), Ok(None));
    assert_eq!(store.revision_byte_len(&first), Ok(PAGE_SIZE * 16));
    let next = ObjectVersion { id: region.clone(), version: store.write(&region, descriptor.clone()).unwrap() };
    assert_eq!(store.region_source(&next), Ok(Some(source.clone())));
    let pages = PageRecord { pages: RegionPages::from_bytes(&descriptor.bytes), references: descriptor.references };
    let third = ObjectVersion { id: region.clone(), version: store.replace_pages(&next, &next, &pages).unwrap() };
    assert_eq!(store.region_source(&third), Ok(Some(source.clone())));
    assert_eq!(store.revision_byte_len(&third), Ok(8));
    assert_eq!(store.revision_byte_len(&first), Ok(PAGE_SIZE * 16));
    assert_eq!(store.region_source(&next), Ok(Some(source)));
    store.delete(&region).unwrap();
    assert_eq!(store.region_source(&third), Err(ObjectError::NotFound));
    assert_eq!(store.revision_byte_len(&third), Err(ObjectError::NotFound));
}

#[test]
fn store_usage_counts_shared_region_page_payload_once() {
    let store = MemoryStore::partitioned(HostLock::new);
    let pages = RegionPages::from_bytes(&vec![0; PAGE_SIZE]);
    let source = ObjectVersion {
        id: id("source", 3),
        version: 1,
    };
    let first = id("region", 1);
    store.write(&first, data(b"")).unwrap();
    store
        .replace_pages(
            &ObjectVersion {
                id: first,
                version: 1,
            },
            &source,
            &PageRecord {
                pages: pages.clone(),
                references: Vec::new(),
            },
        )
        .unwrap();
    let before_second = store.store_usage().unwrap().bytes;

    let second = id("region", 2);
    store.write(&second, data(b"")).unwrap();
    store
        .replace_pages(
            &ObjectVersion {
                id: second,
                version: 1,
            },
            &source,
            &PageRecord {
                pages,
                references: Vec::new(),
            },
        )
        .unwrap();

    let usage = store.store_usage().unwrap();
    assert_eq!(usage.versions, 4);
    assert!(usage.bytes - before_second < PAGE_SIZE);
}

#[test]
fn memory_store_commits_materialized_pages_from_external_sources() {
    let store = MemoryStore::partitioned(HostLock::new);
    let target = id("trial-region", 1);
    let external_source = ObjectVersion {
        id: id("volatile-region", 2),
        version: 7,
    };
    assert_eq!(store.write(&target, data(b"descriptor")), Ok(1));
    let page_record = PageRecord {
        pages: RegionPages::from_bytes(b"materialized bytes"),
        references: Vec::new(),
    };
    let first = ObjectVersion {
        id: target.clone(),
        version: 1,
    };
    assert_eq!(
        store.replace_pages(&first, &external_source, &page_record),
        Ok(2)
    );

    let second = ObjectVersion {
        id: target.clone(),
        version: 2,
    };
    let third = ObjectVersion {
        id: target,
        version: 3,
    };
    let dirty = [0];
    let replacement = PageReplacement {
        target: &second,
        source: &external_source,
        data: &page_record,
        dirty: &dirty,
    };
    assert_eq!(store.replace_page_group(&[replacement]), Ok(()));
    assert_eq!(
        store
            .read(&third.id, Some(third.version))
            .unwrap()
            .data
            .bytes,
        b"materialized bytes"
    );
}

#[test]
fn memory_store_keeps_region_versions_page_backed_and_immutable() {
    let store = MemoryStore::partitioned(HostLock::new);
    let object = id("region", 3);
    let first = store
        .write_region(&object, data(&vec![0; PAGE_SIZE]))
        .unwrap();
    let shared = RegionPages::sealed_from_bytes(b"base").unwrap();
    let initial = PageRecord {
        pages: RegionPages::from_pages(PAGE_SIZE * 65, vec![shared.clone(); 65].into()).unwrap(),
        references: Vec::new(),
    };
    let revision = ObjectVersion {
        id: object.clone(),
        version: first,
    };
    let second = store.replace_pages(&revision, &revision, &initial).unwrap();

    let replacement = RegionPages::page_from_bytes(b"updated").unwrap();
    let written = BTreeMap::from([(64, replacement.clone())]);
    let next_pages = initial.pages.replacing(&written).unwrap();
    let next = PageRecord {
        pages: next_pages,
        references: Vec::new(),
    };
    let revision = ObjectVersion {
        id: object.clone(),
        version: second,
    };
    let third = store
        .replace_dirty_pages(&revision, &revision, &next, &[64])
        .unwrap();

    let previous = store
        .read_pages(&ObjectVersion {
            id: object.clone(),
            version: second,
        })
        .unwrap();
    let current_revision = ObjectVersion {
        id: object.clone(),
        version: third,
    };
    let current = store.read_pages(&current_revision).unwrap();
    assert!(Arc::ptr_eq(previous.pages.page(64).unwrap(), &shared));
    assert_ne!(
        current.pages.page(64).unwrap().as_ptr(),
        replacement.as_ptr()
    );
    assert!(Arc::ptr_eq(current.pages.page(63).unwrap(), &shared));
    assert_eq!(store.latest_version(&object), Ok(third));
    assert_eq!(
        store.read(&object, Some(third)).unwrap().data.bytes.len(),
        PAGE_SIZE * 65
    );
}

#[test]
fn memory_store_atomic_writes_are_all_or_nothing() {
    let store = MemoryStore::partitioned(HostLock::new);
    let first = id("test", 1);
    let second = id("test", 2);
    store.write(&first, data(b"first v1")).unwrap();
    store.write(&second, data(b"second v1")).unwrap();
    let updates = vec![
        (
            ObjectVersion {
                id: first.clone(),
                version: 1,
            },
            data(b"first v2"),
        ),
        (
            ObjectVersion {
                id: second.clone(),
                version: 1,
            },
            data(b"second v2"),
        ),
    ];
    assert_eq!(store.atomic_writes().unwrap().replace_many(updates), Ok(()));
    assert_eq!(store.read(&first, None).unwrap().data, data(b"first v2"));
    assert_eq!(store.read(&second, None).unwrap().data, data(b"second v2"));

    let rejected = vec![
        (
            ObjectVersion {
                id: first.clone(),
                version: 2,
            },
            data(b"first v3"),
        ),
        (
            ObjectVersion {
                id: second.clone(),
                version: 99,
            },
            data(b"stale second"),
        ),
    ];
    assert_eq!(
        store.atomic_writes().unwrap().replace_many(rejected),
        Err(ObjectError::Conflict)
    );
    assert_eq!(store.read(&first, None).unwrap().data, data(b"first v2"));
}

struct RamDisk {
    bytes: Mutex<Vec<u8>>,
    read_bytes: AtomicUsize,
    reads: AtomicUsize,
    writes: AtomicUsize,
}
impl RamDisk {
    fn new(blocks: usize) -> Self {
        Self {
            bytes: Mutex::new(vec![0; blocks * 128]),
            read_bytes: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }
}
impl BlockDevice for RamDisk {
    fn block_size(&self) -> usize {
        128
    }
    fn block_count(&self) -> u64 {
        (self.bytes.lock().unwrap().len() / 128) as u64
    }
    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        self.read_bytes.fetch_add(dst.len(), Ordering::Relaxed);
        self.reads.fetch_add(1, Ordering::Relaxed);
        if !dst.len().is_multiple_of(128) {
            return Err(BlockError::Alignment);
        }
        let start = first as usize * 128;
        let end = start + dst.len();
        let bytes = self.bytes.lock().unwrap();
        let source = bytes.get(start..end).ok_or(BlockError::Bounds)?;
        dst.copy_from_slice(source);
        Ok(())
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        if !src.len().is_multiple_of(128) {
            return Err(BlockError::Alignment);
        }
        let start = first as usize * 128;
        let end = start + src.len();
        let mut bytes = self.bytes.lock().unwrap();
        bytes
            .get_mut(start..end)
            .ok_or(BlockError::Bounds)?
            .copy_from_slice(src);
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct IoGate {
    entered: Barrier,
    release: Barrier,
}
impl IoGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Barrier::new(2),
            release: Barrier::new(2),
        })
    }
    fn block(&self) {
        self.entered.wait();
        self.release.wait();
    }
}

struct ControlledDisk {
    disk: Arc<RamDisk>,
    read_gate: Mutex<Option<Arc<IoGate>>>,
    write_gate: Mutex<Option<Arc<IoGate>>>,
    fail_next_write: AtomicBool,
    write_starts: Mutex<Vec<u64>>,
}
impl ControlledDisk {
    fn new(blocks: usize) -> Arc<Self> {
        Arc::new(Self {
            disk: Arc::new(RamDisk::new(blocks)),
            read_gate: Mutex::new(None),
            write_gate: Mutex::new(None),
            fail_next_write: AtomicBool::new(false),
            write_starts: Mutex::new(Vec::new()),
        })
    }
}

impl BlockDevice for ControlledDisk {
    fn block_size(&self) -> usize {
        self.disk.block_size()
    }
    fn block_count(&self) -> u64 {
        self.disk.block_count()
    }
    fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        if let Some(gate) = self.read_gate.lock().unwrap().clone() {
            gate.block();
        }
        self.disk.read_blocks(first, dst)
    }
    fn write_blocks(&self, first: u64, src: &[u8]) -> Result<(), BlockError> {
        self.write_starts.lock().unwrap().push(first);
        if let Some(gate) = self.write_gate.lock().unwrap().clone() {
            gate.block();
        }
        if self.fail_next_write.swap(false, Ordering::Relaxed) {
            return Err(BlockError::Io);
        }
        self.disk.write_blocks(first, src)
    }
}

fn image() -> AgentImage {
    let owner = id("agent", 1);
    let context = id("context", 2);
    AgentImage::new(
        ObjectRecord {
            revision: ObjectVersion {
                id: owner,
                version: 3,
            },
            data: data(&vec![0x31; 900]),
        },
        ObjectRecord {
            revision: ObjectVersion {
                id: context,
                version: 7,
            },
            data: data(&vec![0x52; 1700]),
        },
    )
}

fn image_with(owner: u128, context: u128, byte: u8) -> AgentImage {
    AgentImage::new(
        ObjectRecord {
            revision: ObjectVersion {
                id: id("agent", owner),
                version: 3,
            },
            data: data(&vec![byte; 900]),
        },
        ObjectRecord {
            revision: ObjectVersion {
                id: id("context", context),
                version: 7,
            },
            data: data(&vec![byte.wrapping_add(1); 1700]),
        },
    )
}

#[test]
fn swap_extents_round_trip_release_and_start_empty_without_reading_old_media() {
    let disk = Arc::new(RamDisk::new(128));
    let before = disk.reads.load(Ordering::Relaxed);
    let area = SwapArea::new(disk.clone(), HostLock::new).unwrap();
    assert_eq!(disk.reads.load(Ordering::Relaxed), before);
    let image = image();
    let owner = image.agent.revision.id.clone();
    let size = area.write_image(&image).unwrap();
    assert!(size > 128);
    assert_eq!(area.used_bytes(), size);
    assert_eq!(area.read_image(&owner).unwrap(), Some(image.clone()));
    assert!(disk.writes.load(Ordering::Relaxed) > 0);
    area.remove_image(&owner).unwrap();
    assert_eq!(area.used_bytes(), 0);

    let next_boot = SwapArea::new(disk.clone(), HostLock::new).unwrap();
    assert_eq!(next_boot.used_bytes(), 0);
    assert_eq!(next_boot.read_image(&owner).unwrap(), None);
    assert_eq!(disk.reads.load(Ordering::Relaxed), before + 1);
}

#[test]
fn swap_can_write_padded_extents_with_a_single_sector_of_scratch() {
    let disk = RamDisk::new(8);
    disk.bytes.lock().unwrap().fill(0xa5);
    let prefix_and_tail = [0x31; 131];
    let aligned = [0x85; 128];
    crate::swap_area::write_separate(&disk, 1, &[&prefix_and_tail, &[], &aligned]).unwrap();
    let bytes = disk.bytes.lock().unwrap();
    assert!(bytes[..128].iter().all(|v| *v == 0xa5));
    assert_eq!(&bytes[128..259], &prefix_and_tail);
    assert!(bytes[259..512].iter().all(|v| *v == 0));
    assert_eq!(&bytes[512..640], &aligned);
    assert!(bytes[640..].iter().all(|v| *v == 0xa5));
}

#[test]
fn swap_batch_coalesces_adjacent_images_into_one_device_write() {
    let disk = Arc::new(RamDisk::new(128));
    let area = SwapArea::new(disk.clone(), HostLock::new).unwrap();
    let first = image_with(71, 72, 0x31);
    let second = image_with(73, 74, 0x73);
    let first_owner = first.agent.revision.id.clone();
    let second_owner = second.agent.revision.id.clone();
    let writes_before = disk.writes.load(Ordering::Relaxed);

    let sizes = area.write_images(&[&first, &second]).unwrap();

    assert_eq!(sizes.len(), 2);
    assert_eq!(
        disk.writes.load(Ordering::Relaxed),
        writes_before + 1,
        "adjacent swap extents should use one contiguous device write"
    );
    assert_eq!(area.read_image(&first_owner).unwrap(), Some(first));
    assert_eq!(area.read_image(&second_owner).unwrap(), Some(second));
    assert_eq!(area.used_bytes(), sizes.iter().sum::<usize>());
}

#[test]
fn swap_readahead_invalidates_reused_images_and_handles_random_reads() {
    let disk = Arc::new(RamDisk::new(256));
    let area = SwapArea::new(disk.clone(), HostLock::new).unwrap();
    let images: Vec<_> = (0..5)
        .map(|i| image_with(10 + i, 30 + i, i as u8))
        .collect();
    area.write_images(&images.iter().collect::<Vec<_>>())
        .unwrap();
    let read = |image: &AgentImage| {
        assert_eq!(
            area.read_image(&image.agent.revision.id).unwrap().as_ref(),
            Some(image)
        );
    };
    read(&images[4]);
    read(&images[0]);
    read(&images[1]);
    read(&images[3]);
    assert_eq!(disk.reads.load(Ordering::Relaxed), 3);
    area.remove_image(&images[2].agent.revision.id).unwrap();
    let replacement = image_with(67, 68, 0xce);
    area.write_image(&replacement).unwrap();
    assert_eq!(area.read_image(&images[2].agent.revision.id).unwrap(), None);
    read(&replacement);
    assert_eq!(disk.reads.load(Ordering::Relaxed), 4);
    read(&images[4]);
}

#[test]
fn write_io_is_unlocked_and_overlapping_read_delete_uses_commit_order() {
    let disk = ControlledDisk::new(128);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let old = image_with(11, 12, 0x31);
    let owner = old.agent.revision.id.clone();
    area.write_image(&old).unwrap();

    let updated = image_with(11, 12, 0x73);
    let gate = IoGate::new();
    *disk.write_gate.lock().unwrap() = Some(gate.clone());
    let (write_tx, write_rx) = mpsc::channel();
    let write_area = area.clone();
    let write_image = updated.clone();
    let writer = thread::spawn(move || {
        write_tx.send(write_area.write_image(&write_image)).unwrap();
    });
    gate.entered.wait();

    let (read_tx, read_rx) = mpsc::channel();
    let read_area = area.clone();
    let read_owner = owner.clone();
    let reader = thread::spawn(move || {
        read_tx.send(read_area.read_image(&read_owner)).unwrap();
    });
    let read_before_release = read_rx.recv_timeout(Duration::from_secs(5));
    let read_completed_before_release = read_before_release.is_ok();

    let (remove_tx, remove_rx) = mpsc::channel();
    let remove_area = area.clone();
    let remove_owner = owner.clone();
    let remover = thread::spawn(move || {
        remove_tx
            .send(remove_area.remove_image(&remove_owner))
            .unwrap();
    });
    let remove_before_release = remove_rx.recv_timeout(Duration::from_secs(5));
    let remove_completed_before_release = remove_before_release.is_ok();

    gate.release.wait();
    writer.join().unwrap();
    reader.join().unwrap();
    remover.join().unwrap();

    let read_result = read_before_release.unwrap_or_else(|_| read_rx.recv().unwrap());
    let remove_result = remove_before_release.unwrap_or_else(|_| remove_rx.recv().unwrap());
    assert!(
        read_completed_before_release,
        "read blocked behind device write"
    );
    assert!(
        remove_completed_before_release,
        "delete blocked behind device write"
    );
    assert_eq!(read_result.unwrap(), Some(old));
    assert_eq!(remove_result, Ok(()));
    assert!(write_rx.recv().unwrap().is_ok());
    *disk.write_gate.lock().unwrap() = None;
    assert_eq!(area.read_image(&owner).unwrap(), Some(updated));
}

#[test]
fn read_pins_extent_until_concurrent_delete_finishes() {
    let disk = ControlledDisk::new(128);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let original = image_with(21, 22, 0x31);
    let owner = original.agent.revision.id.clone();
    let old_size = area.write_image(&original).unwrap();
    let gate = IoGate::new();
    *disk.read_gate.lock().unwrap() = Some(gate.clone());

    let (read_tx, read_rx) = mpsc::channel();
    let read_area = area.clone();
    let read_owner = owner.clone();
    let reader = thread::spawn(move || {
        read_tx.send(read_area.read_image(&read_owner)).unwrap();
    });
    gate.entered.wait();

    let (remove_tx, remove_rx) = mpsc::channel();
    let remove_area = area.clone();
    let remove_owner = owner.clone();
    let remover = thread::spawn(move || {
        remove_tx
            .send(remove_area.remove_image(&remove_owner))
            .unwrap();
    });
    let remove_before_release = remove_rx.recv_timeout(Duration::from_secs(5));
    let remove_completed_before_release = remove_before_release.is_ok();

    let overlap_write = if matches!(&remove_before_release, Ok(Ok(()))) {
        let next = image_with(31, 32, 0x55);
        let result = area.write_image(&next);
        let used_while_reading = area.used_bytes();
        Some((next, result, used_while_reading))
    } else {
        None
    };

    gate.release.wait();
    reader.join().unwrap();
    remover.join().unwrap();
    let read_result = read_rx.recv().unwrap();
    let remove_result = remove_before_release.unwrap_or_else(|_| remove_rx.recv().unwrap());

    assert!(
        remove_completed_before_release,
        "delete blocked behind device read"
    );
    assert_eq!(remove_result, Ok(()));
    assert_eq!(read_result.unwrap(), Some(original));
    let (next, write_result, used_while_reading) =
        overlap_write.expect("overlapping write should have run");
    let next_size = write_result.unwrap();
    assert_eq!(used_while_reading, old_size + next_size);
    let starts = disk.write_starts.lock().unwrap();
    assert_eq!(starts[0], 0);
    assert_eq!(starts[1], (old_size / 128) as u64);
    drop(starts);
    assert_eq!(area.read_image(&owner).unwrap(), None);
    assert_eq!(area.used_bytes(), next_size);
    *disk.read_gate.lock().unwrap() = None;
    assert_eq!(
        area.read_image(&next.agent.revision.id).unwrap(),
        Some(next)
    );
}

#[test]
fn failed_swap_write_releases_reserved_extent_and_preserves_old_image() {
    let disk = ControlledDisk::new(128);
    let area = SwapArea::new(disk.clone(), HostLock::new).unwrap();
    let old = image_with(41, 42, 0x31);
    let owner = old.agent.revision.id.clone();
    let old_size = area.write_image(&old).unwrap();
    disk.fail_next_write.store(true, Ordering::Relaxed);

    let failed = image_with(41, 42, 0x73);
    assert_eq!(area.write_image(&failed), Err(ObjectError::Storage));
    assert_eq!(area.used_bytes(), old_size);
    assert_eq!(area.read_image(&owner).unwrap(), Some(old));

    let other = image_with(51, 52, 0x55);
    let other_size = area.write_image(&other).unwrap();
    assert_eq!(area.used_bytes(), old_size + other_size);
    let starts = disk.write_starts.lock().unwrap();
    assert_eq!(starts[0], 0);
    assert_eq!(starts[1], (old_size / 128) as u64);
    assert_eq!(starts[2], (old_size / 128) as u64);
}

#[test]
fn cold_owners_keep_one_shared_backing_across_a_read_and_rehibernate() {
    let disk = Arc::new(RamDisk::new(256));
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new)
        .with_gc_enabled(true)
        .with_block_swap(area.clone());
    let bytes = vec![0x41; 4096];
    let hash = store.put_reclaimable_block(&bytes).unwrap();
    let make_owner = |n| {
        let context = id("context", n);
        let agent = id("agent", n);
        store
            .write_with_reclaimable_blocks(&context, data(b"head"), &[hash])
            .unwrap();
        store.write(&agent, agent_data(b"agent", &context)).unwrap();
        AgentImage::new(
            store.read(&agent, None).unwrap(),
            store.read(&context, None).unwrap(),
        )
    };
    let first = make_owner(511);
    let second = make_owner(512);
    let hibernate = |image: &AgentImage| {
        let head = store.prepare_page_out_image(image).unwrap();
        let size = area.write_image(&head).unwrap();
        store.page_out_image(image).unwrap();
        store.collect_evicted_blocks(&head);
        size
    };
    let head_bytes = hibernate(&first) + hibernate(&second);
    assert_eq!(area.used_bytes(), head_bytes + bytes.len());
    let owner = &first.agent.revision.id;
    store
        .restore_page_in_image(&area.read_image(owner).unwrap().unwrap())
        .unwrap();
    area.remove_image(owner).unwrap();
    assert_eq!(store.get_block(hash).unwrap(), bytes);
    let writes = disk.writes.load(Ordering::Relaxed);
    hibernate(&first);
    assert_eq!(disk.writes.load(Ordering::Relaxed), writes + 1);
    assert_eq!(area.used_bytes(), head_bytes + bytes.len());
    for image in [&first, &second] {
        let agent = image.agent.revision.id.clone();
        store
            .restore_page_in_image(&area.read_image(&agent).unwrap().unwrap())
            .unwrap();
        area.remove_image(&agent).unwrap();
        store
            .delete_many(&[agent, image.context.revision.id.clone()])
            .unwrap();
    }
    store.collect_reclaimable_blocks();
    assert_eq!(area.used_bytes(), 0);
}

#[test]
fn failed_swap_writes_leave_the_warm_image_readable_and_retryable() {
    let disk = ControlledDisk::new(256);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new)
        .with_gc_enabled(true)
        .with_block_swap(area.clone());
    let owner = id("agent", 701);
    let context = id("context", 702);
    let payload = vec![0xac; 2_000];
    let hash = store.put_reclaimable_block(&payload).unwrap();
    store
        .write_with_reclaimable_blocks(&context, data(b"head"), &[hash])
        .unwrap();
    store.write(&owner, agent_data(b"agent", &context)).unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );

    let head = store.prepare_page_out_image(&image).unwrap();
    disk.fail_next_write.store(true, Ordering::Relaxed);
    assert_eq!(area.write_image(&head), Err(ObjectError::Storage));
    assert_eq!(area.used_bytes(), 0);
    let head_bytes = area.write_image(&head).unwrap();
    disk.fail_next_write.store(true, Ordering::Relaxed);
    assert_eq!(store.page_out_image(&image), Err(ObjectError::Storage));
    assert_eq!(area.used_bytes(), head_bytes);
    area.remove_image(&owner).unwrap();
    assert_eq!(store.read(&context, None).unwrap(), image.context);
    assert_eq!(store.get_block(hash).unwrap(), payload);

    area.write_image(&head).unwrap();
    store.page_out_image(&image).unwrap();
    store.collect_evicted_blocks(&head);
    store
        .restore_page_in_image(&area.read_image(&owner).unwrap().unwrap())
        .unwrap();
    area.remove_image(&owner).unwrap();
    assert_eq!(store.get_block(hash).unwrap(), payload);
    assert_eq!(area.used_bytes(), 0);
}

#[test]
fn swap_faults_only_requested_immutable_blocks_and_releases_their_extents() {
    let disk = Arc::new(RamDisk::new(1024));
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new)
        .with_gc_enabled(true)
        .with_block_swap(area.clone());
    let owner = id("agent", 471);
    let context = id("context", 472);
    let small = vec![0x21; 1024];
    let large = vec![0x32; 68 * 1024];
    let h1 = store.put_reclaimable_block(&small).unwrap();
    let h2 = store.put_reclaimable_block(&large).unwrap();
    store
        .write_with_reclaimable_blocks(&context, data(b"head"), &[h1, h2])
        .unwrap();
    store.write(&owner, agent_data(b"agent", &context)).unwrap();
    let image = AgentImage::new(
        store.read(&owner, None).unwrap(),
        store.read(&context, None).unwrap(),
    );
    let prepared = store.prepare_page_out_image(&image).unwrap();
    assert!(prepared.blocks.is_empty());
    assert!(area.write_image(&prepared).unwrap() < small.len());
    store.page_out_image(&image).unwrap();
    assert_eq!(
        store.collect_evicted_blocks(&prepared),
        small.len() + large.len()
    );
    let reads = disk.reads.load(Ordering::Relaxed);
    let restored = area.read_image(&owner).unwrap().unwrap();
    assert_eq!(restored, image);
    store.restore_page_in_image(&restored).unwrap();
    area.remove_image(&owner).unwrap();
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 1);
    assert_eq!(area.used_bytes(), small.len() + large.len());
    assert_eq!(store.resident_block_bytes(h1), Some(0));
    assert_eq!(store.resident_block_bytes(h2), Some(0));
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 1);
    assert_eq!(store.get_block(h1).unwrap(), small);
    assert_eq!(area.used_bytes(), large.len());
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 2);
    assert_eq!(store.get_block(h1).unwrap(), small);
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 2);
    assert_eq!(store.resident_block_bytes(h1), Some(small.len()));
    assert_eq!(store.resident_block_bytes(h2), Some(0));
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 2);
    // Corrupt the remaining immutable extent. A failed fault cannot install
    // corrupt content or free the only backing; deletion still releases it.
    disk.bytes.lock().unwrap().fill(0);
    assert_eq!(store.get_block(h2), Err(ObjectError::Storage));
    assert_eq!(area.used_bytes(), large.len());
    store.delete_many(&[owner, context]).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(area.used_bytes(), 0);
    assert_eq!(store.get_block(h2), Err(ObjectError::NotFound));
}

#[test]
fn identical_large_regions_share_storage_and_preserve_independent_writes_and_pins() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let payload = vec![0xa1; 256 * 1024];
    let ids = [id("file", 1), id("file", 2), id("file", 3), id("file", 4)];
    let barrier = Barrier::new(ids.len());
    thread::scope(|scope| {
        for target in &ids {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(store.write_region(target, data(&payload)).unwrap(), 1);
            });
        }
    });
    let retained = store.store_usage().unwrap().bytes;
    assert!((payload.len()..2 * payload.len()).contains(&retained));
    let original = store
        .retain_version(&ObjectVersion {
            id: ids[0].clone(),
            version: 1,
        })
        .unwrap();
    let mut changed = payload.clone();
    changed[payload.len() / 2] ^= 0xff;
    assert_eq!(store.write_region(&ids[0], data(&changed)).unwrap(), 2);
    assert_eq!(store.read(&ids[0], None).unwrap().data.bytes, changed);
    store.delete(&ids[1]).unwrap();
    assert_eq!(store.read(&ids[2], None).unwrap().data.bytes, payload);
    assert_eq!(original.read().unwrap().data.bytes, payload);
    drop(original);
    for target in [&ids[0], &ids[2], &ids[3]] {
        store.delete(target).unwrap();
    }
    assert!(store.store_usage().unwrap().bytes < payload.len());
}

#[test]
fn concurrent_equal_region_reads_share_only_the_live_page_view() {
    let store = MemoryStore::partitioned(HostLock::new);
    let payload = vec![0x51; 16 * PAGE_SIZE + 7];
    let revisions: Vec<_> = (0..128).map(|n| {
        let id = id("file", n);
        let version = store.write_region(&id, data(&payload)).unwrap();
        ObjectVersion { id, version }
    }).collect();
    let barrier = Barrier::new(8);
    let views = thread::scope(|scope| {
        let workers: Vec<_> = revisions.chunks(16).map(|batch| {
            let store = &store;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                batch.iter().map(|rev| store.read_pages(rev).unwrap().pages).collect::<Vec<_>>()
            })
        }).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect::<Vec<_>>()
    });
    let page_count = payload.len().div_ceil(PAGE_SIZE);
    let unique: alloc::collections::BTreeSet<_> = views.iter().flat_map(|view| {
        (0..page_count).map(move |index| Arc::as_ptr(view.page(index).unwrap()))
    }).collect();
    assert_eq!(unique.len(), page_count);
    let released = Arc::downgrade(views[0].page(0).unwrap());
    drop(views);
    assert!(released.upgrade().is_none());
    assert_eq!(store.read_pages(&revisions[0]).unwrap().pages.to_bytes(), payload);
}

#[test]
fn immutable_region_keeps_its_owner_until_swap_and_faults_real_bytes() {
    struct Source(Vec<u8>, Vec<iface_object::Reference>);
    impl iface_object::ImmutableRegionBytes for Source {
        fn as_bytes(&self) -> &[u8] { &self.0 }
        fn reference_prefix(&self) -> &[iface_object::Reference] { &self.1 }
    }

    let disk = ControlledDisk::new(256);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new).with_block_swap(area);
    let file = id("immutable-region", 17);
    let mut original = agent_data(&vec![0x79; PAGE_SIZE + 17], &id("context", 8));
    let owner = Arc::new(Source(original.bytes.clone(), original.references.clone()));
    let extra = iface_object::Reference { kind: iface_object::ReferenceKind::Ordinary, target: id("region", 3) };
    original.references.push(extra.clone());
    let weak = Arc::downgrade(&owner);
    let links = Arc::new(vec![extra]);
    let weak_links = Arc::downgrade(&links);
    let v1 = store.write_immutable_region_shared(&file, owner, links).unwrap();
    assert!(weak.upgrade().is_some());
    assert!(weak_links.upgrade().is_some());
    let rev = ObjectVersion { id: file.clone(), version: v1 };
    assert_eq!(store.read_pages(&rev).unwrap().into_data(), original);
    let pin = store.retain_version(&rev).unwrap();
    let v2 = store.try_revise_bytes(&file, &mut |old| {
        let mut bytes = old.bytes.clone();
        bytes[PAGE_SIZE] = 0x42;
        Ok(Some(bytes))
    }).unwrap().unwrap();
    assert_eq!(v2, v1 + 1);
    assert_eq!(pin.read().unwrap().data, original);
    assert_eq!(weak.upgrade().unwrap().as_ref().0, original.bytes);
    drop(pin);
    disk.fail_next_write.store(true, Ordering::Relaxed);
    assert!(store.park_versions(&file).is_err());
    assert!(weak.upgrade().is_some());
    assert!(store.park_versions(&file).unwrap() > 0);
    assert!(weak.upgrade().is_none());
    assert!(weak_links.upgrade().is_none());
    assert_eq!(store.read(&file, Some(v1)).unwrap().data, original);
    let mut changed = original;
    changed.bytes[PAGE_SIZE] = 0x42;
    assert_eq!(store.read(&file, None).unwrap().data, changed);
}

#[test]
fn default_immutable_region_write_copies_the_bytes_and_releases_the_owner() {
    struct Source(Vec<iface_object::Reference>);
    impl iface_object::ImmutableRegionBytes for Source {
        fn as_bytes(&self) -> &[u8] { b"initial bytes" }
        fn reference_prefix(&self) -> &[iface_object::Reference] { &self.0 }
    }
    let store = StagedContextStore {
        inner: MemoryStore::partitioned(HostLock::new),
        target: *b"S",
        armed: AtomicBool::new(false),
        staged: Barrier::new(1),
        resume: Barrier::new(1),
    };
    let file = id("immutable-region", 18);
    let mut data = agent_data(b"initial bytes", &id("context", 3));
    let owner = Arc::new(Source(data.references.clone()));
    let weak = Arc::downgrade(&owner);
    let extra = iface_object::Reference { kind: iface_object::ReferenceKind::Ordinary, target: id("region", 4) };
    data.references.push(extra.clone());
    let revision = store.write_immutable_region(&file, owner, vec![extra]).unwrap();
    assert!(weak.upgrade().is_none());
    assert_eq!(store.read(&file, Some(revision)).unwrap().data, data);
}

#[test]
fn parked_versions_survive_failed_io_and_release_extents_after_retirement() {
    let disk = ControlledDisk::new(256);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new)
        .with_gc_enabled(true)
        .with_block_swap(area.clone());
    let sub = id("subscription", 7001);
    let old = agent_data(b"old condition", &id("agent", 52));
    let new = agent_data(b"new condition", &id("agent", 53));
    let v1 = store.write(&sub, old.clone()).unwrap();
    let v2 = store.write(&sub, new.clone()).unwrap();
    disk.fail_next_write.store(true, Ordering::Relaxed);
    assert!(store.park_versions(&sub).is_err());
    assert_eq!(area.used_bytes(), 0);
    assert_eq!(store.read(&sub, None).unwrap().data, new);
    let bytes = store.park_versions(&sub).unwrap();
    assert!(bytes > 0);
    let writes = disk.disk.writes.load(Ordering::Relaxed);
    assert_eq!(store.park_versions(&sub).unwrap(), bytes);
    assert_eq!(disk.disk.writes.load(Ordering::Relaxed), writes);
    assert_eq!(store.latest_version(&sub), Ok(v2));
    let pin = store
        .retain_version(&ObjectVersion {
            id: sub.clone(),
            version: v1,
        })
        .unwrap();
    assert_eq!(pin.read().unwrap().data, old);
    store.write(&sub, data(b"third condition")).unwrap();
    store.park_versions(&sub).unwrap();
    assert_eq!(store.read(&sub, Some(v1)).unwrap().data, old);
    assert_eq!(store.read(&sub, Some(v2)).unwrap().data, new);
    let before_drop = area.used_bytes();
    drop(pin);
    assert_eq!(store.read(&sub, Some(v1)), Err(ObjectError::NotFound));
    store.collect_reclaimable_blocks();
    assert!(area.used_bytes() < before_drop);
    let pin = store
        .retain_version(&ObjectVersion {
            id: sub.clone(),
            version: v2,
        })
        .unwrap();
    store.delete(&sub).unwrap();
    assert_eq!(pin.read().unwrap().data, new);
    drop(pin);
    store.collect_reclaimable_blocks();
    assert_eq!(area.used_bytes(), 0);
}

#[test]
fn small_parked_records_survive_a_wake_burst_and_collisions_fall_back_to_disk() {
    use crate::BlockSwap;
    use iface_object::ResidentBlock;

    let disk = Arc::new(RamDisk::new(256));
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    // One more than the direct-mapped capacity, in consecutive sectors.
    let data: Vec<_> = (0..=128u8)
        .map(|byte| ResidentBlock::try_copy(&[byte; 100]).unwrap())
        .collect();
    let mut saved = area.clone().save_records(&data).unwrap();
    assert_eq!(disk.writes.load(Ordering::Relaxed), 1);
    for i in 1..saved.len() {
        assert_eq!(&saved[i].read().unwrap()[..], &data[i][..]);
    }
    assert_eq!(disk.reads.load(Ordering::Relaxed), 0);
    assert_eq!(&saved[0].read().unwrap()[..], &data[0][..]);
    assert_eq!(disk.reads.load(Ordering::Relaxed), 1);
    drop(saved.remove(0));
    // Retiring the displaced extent must not evict the newer colliding tag.
    assert_eq!(&saved.last().unwrap().read().unwrap()[..], &data[128][..]);
    assert_eq!(disk.reads.load(Ordering::Relaxed), 1);
    drop(saved);
    assert_eq!(area.used_bytes(), 0);
}

#[test]
fn released_record_tag_cannot_mask_a_failed_write_or_a_larger_reused_extent() {
    use crate::BlockSwap;
    use iface_object::ResidentBlock;

    let disk = ControlledDisk::new(3);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let small = ResidentBlock::try_copy(&[1; 256]).unwrap();
    let write = |bytes| area.clone().save_records(&[bytes]);
    // Fill all three sectors so both record sizes start at sector zero.
    let saved = area.clone().save_records(&[small.clone(), ResidentBlock::try_copy(&[0]).unwrap()]).unwrap();
    assert_eq!(&saved[0].read().unwrap()[..], &small[..]);
    drop(saved);
    disk.fail_next_write.store(true, Ordering::Relaxed);
    assert!(write(small).is_err());
    assert_eq!(area.used_bytes(), 0);
    let saved = write(ResidentBlock::try_copy(&[2; 257]).unwrap()).unwrap();
    assert_eq!(&saved[0].read().unwrap()[..], &[2; 257]);
    assert_eq!(disk.disk.reads.load(Ordering::Relaxed), 1);
}

#[test]
fn shared_idle_agent_description_keeps_separate_identities_and_versions() {
    let disk = Arc::new(RamDisk::new(256));
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = MemoryStore::partitioned(HostLock::new).with_block_swap(area.clone());
    let first = id("agent", 9011);
    let second = id("agent", 9027); // Same history shard as the first identity.
    let context = id("context", 81);
    store.write(&context, data(b"shared context")).unwrap();
    let spec = agent_data(b"same program", &context);
    for owner in [&first, &second] {
        store.write(owner, spec.clone()).unwrap();
        assert!(store.park_versions(owner).unwrap() > 0);
    }
    let listed = store.list("agent").unwrap();
    assert_eq!(listed.iter().map(|r| &r.id).collect::<Vec<_>>(), [&first, &second]);
    assert_eq!(store.store_usage().unwrap().by_kind.iter().find(|k| k.kind == "agent").unwrap().versions, 2);
    assert_eq!(disk.writes.load(Ordering::Relaxed), 1);
    assert_eq!(store.read(&first, None).unwrap().data, spec);
    // Displace the block device's last-read hint with another extent. A
    // second owner of the verified immutable description needs no disk read.
    let other = id("subscription", 9013);
    store.write(&other, data(b"another extent")).unwrap();
    store.park_versions(&other).unwrap();
    assert_eq!(
        store.read(&other, None).unwrap().data,
        data(b"another extent")
    );
    let reads = disk.reads.load(Ordering::Relaxed);
    store.delete(&first).unwrap();
    let image = store
        .cached_paging_image(&second, &|d| Ok(&d.references[0].target))
        .expect("verified parked description and resident context");
    assert_eq!(image.agent.revision.id, second);
    assert_eq!(image.context.revision.id, context);
    let (record, pin) = store.read_latest_for_paging_pinned(&second).unwrap();
    assert_eq!(record.revision.id, second);
    assert_eq!(record.data, spec);
    assert_eq!(pin.read().unwrap(), record);
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads);
    drop(pin);
    store.delete(&other).unwrap();
    store.delete(&second).unwrap();
    assert_eq!(area.used_bytes(), 0);
}

#[test]
fn parking_does_not_attach_pre_delete_bytes_to_a_recreated_identity() {
    let disk = ControlledDisk::new(256);
    let area = Arc::new(SwapArea::new(disk.clone(), HostLock::new).unwrap());
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_block_swap(area.clone()));
    let sub = id("subscription", 9017);
    let gate = IoGate::new();
    *disk.write_gate.lock().unwrap() = Some(gate.clone());
    assert_eq!(store.write(&sub, data(b"old")), Ok(1));
    std::thread::scope(|threads| {
        let write = threads.spawn(|| store.park_versions(&sub));
        gate.entered.wait();
        store.delete(&sub).unwrap();
        assert_eq!(store.write(&sub, data(b"replacement")), Ok(1));
        gate.release.wait();
        assert_eq!(write.join().unwrap(), Err(ObjectError::Conflict));
    });
    assert_eq!(area.used_bytes(), 0);
    assert_eq!(
        store.read(&sub, Some(1)).unwrap().data,
        data(b"replacement")
    );
}

#[test]
fn list_returns_one_kind_in_order_across_shards_and_includes_both_bounds() {
    let store = MemoryStore::partitioned(HostLock::new);
    for (kind, number) in [
        ("item", u128::MAX), ("item2", 0), ("item", 3), ("item", 0), ("ite", 8),
    ] {
        store.write(&id(kind, number), data(b"first")).unwrap();
    }
    store.write(&id("item", 0), data(b"second")).unwrap();
    store.delete(&id("item", 3)).unwrap();
    let listed = store.list("item").unwrap();
    let versions: Vec<_> = listed.iter().map(|row| (row.id.random, row.version)).collect();
    assert_eq!(versions, [(0, 2), (u128::MAX, 1)]);
    assert!(store.list("").unwrap().is_empty());
}

#[test]
fn last_logical_release_closes_admission_while_an_existing_publication_pin_survives() {
    for gc in [false, true] {
        let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(gc));
        let (body, staged) = store.put_reclaimable_block_pinned(b"submitted body").unwrap();
        let owner = store.clone().activate_block_root(body).unwrap();
        let other = store.clone().activate_block_root(body).unwrap();
        drop(owner);
        drop(staged);
        store.collect_reclaimable_blocks();
        assert_eq!(store.get_block(body).unwrap(), b"submitted body");
        let admitted = store.pin_active_block(body).unwrap();
        drop(other);
        assert!(matches!(store.pin_active_block(body), Err(ObjectError::NotFound)));
        store.collect_reclaimable_blocks();
        assert_eq!(store.get_block(body).unwrap(), b"submitted body");
        drop(admitted);
        store.collect_reclaimable_blocks();
        assert_eq!(store.get_block(body).is_ok(), !gc);
        assert!(matches!(store.pin_active_block(body), Err(ObjectError::NotFound)));
    }
}

#[test]
fn last_pin_is_visible_at_block_access_and_does_not_collect_unpublished_data() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let (root, pin) = store.put_reclaimable_block_pinned(b"two handles").unwrap();
    let staged = store.put_reclaimable_block(b"next commit").unwrap();
    let last = pin.clone();
    drop(pin);
    assert_eq!(store.get_block(root).unwrap(), b"two handles");
    drop(last);
    assert_eq!(store.get_block(root), Err(ObjectError::NotFound));
    assert_eq!(store.get_block(staged).unwrap(), b"next commit");
    store
        .write_with_reclaimable_blocks(&id("context", 55), data(b"head"), &[staged])
        .unwrap();
    assert_eq!(store.get_block(staged).unwrap(), b"next commit");

    let (other, pin) = store
        .put_reclaimable_block_pinned(b"usage boundary")
        .unwrap();
    let bytes = Arc::downgrade(&store.shared_block(other).unwrap());
    drop(pin);
    store.store_usage().unwrap();
    assert!(bytes.upgrade().is_none());
}

#[test]
fn idle_maintenance_physically_reclaims_released_blocks_with_a_bounded_budget() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let mut pins = Vec::new();
    let mut bytes = Vec::new();
    for index in 0..513u32 {
        let (root, pin) = store
            .put_reclaimable_block_pinned(&index.to_le_bytes())
            .unwrap();
        bytes.push(Arc::downgrade(&store.shared_block(root).unwrap()));
        pins.push(pin);
    }
    let last = pins.pop().unwrap();
    drop(pins);
    assert_eq!(store.sweep_pin_releases(), 256);
    assert_eq!(bytes.iter().filter(|b| b.upgrade().is_none()).count(), 256);
    assert_eq!(store.sweep_pin_releases(), 256);
    drop(last);
    assert_eq!(store.sweep_pin_releases(), 1);
    assert!(bytes.iter().all(|b| b.upgrade().is_none()));
    assert_eq!(store.sweep_pin_releases(), 0);
}

#[test]
fn idle_release_bounds_work_on_a_wide_manifest_and_reads_finish_pending_edges() {
    let store = MemoryStore::partitioned(HostLock::new).with_gc_enabled(true);
    let mut roots = Vec::new();
    let mut bytes = Vec::new();
    for n in 0..513u32 {
        let root = store.put_reclaimable_block(&n.to_le_bytes()).unwrap();
        bytes.push(Arc::downgrade(&store.shared_block(root).unwrap()));
        roots.push(root);
    }
    let (_, pin) = store
        .linked_blocks()
        .unwrap()
        .put_linked_block_pinned(b"manifest", &roots)
        .unwrap();
    drop(pin);
    assert_eq!(store.sweep_pin_releases(), 1);
    assert!(bytes.iter().all(|b| b.upgrade().is_some()));
    assert_eq!(store.get_block(roots[0]), Err(ObjectError::NotFound));
    assert!(bytes.iter().all(|b| b.upgrade().is_none()));
}
