extern crate std;

use super::*;
use alloc::{collections::BTreeMap, string::String, vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_context::Segment;
use std::{sync::Mutex, thread};

#[derive(Default)]
struct TestStore {
    objects: Mutex<BTreeMap<ObjectId, Vec<ObjectData>>>,
    blocks: Mutex<BTreeMap<ContentHash, Arc<iface_object::ResidentBlock>>>,
    block_reads: AtomicUsize,
    fail_write: AtomicBool,
}

impl ObjectStore for TestStore {
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        if self.fail_write.swap(false, Ordering::Relaxed) {
            return Err(ObjectError::Storage);
        }
        let mut objects = self.objects.lock().unwrap();
        let versions = objects.entry(id.clone()).or_default();
        versions.push(data);
        Ok(versions.len() as u64)
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        let objects = self.objects.lock().unwrap();
        let versions = objects.get(id).ok_or(ObjectError::NotFound)?;
        let version = version.unwrap_or(versions.len() as u64);
        let index = version.checked_sub(1).ok_or(ObjectError::NotFound)? as usize;
        let data = versions.get(index).ok_or(ObjectError::NotFound)?.clone();
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data,
        })
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.objects
            .lock()
            .unwrap()
            .remove(id)
            .map(|_| ())
            .ok_or(ObjectError::NotFound)
    }

    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id.kind == kind)
            .map(|(id, versions)| ObjectVersion {
                id: id.clone(),
                version: versions.len() as u64,
            })
            .collect())
    }

    fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash(Sha256::digest(bytes).into());
        self.blocks
            .lock()
            .unwrap()
            .entry(hash)
            .or_insert_with(|| Arc::new(iface_object::ResidentBlock::new(bytes)));
        Ok(hash)
    }

    fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.block_reads.fetch_add(1, Ordering::Relaxed);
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

#[derive(Default)]
struct TestObjects {
    registered: Mutex<BTreeMap<String, Box<dyn TypeProvider>>>,
    next_id: AtomicU64,
    // Inject a competing edit after the caller's read and before its update.
    intervening: Mutex<Option<ObjectData>>,
}

impl TestObjects {
    fn with<T>(
        &self,
        kind: &str,
        f: impl FnOnce(&dyn TypeProvider) -> Result<T, ObjectError>,
    ) -> Result<T, ObjectError> {
        let lock = self.registered.lock().unwrap();
        f(lock.get(kind).ok_or(ObjectError::UnknownType)?.as_ref())
    }
}

impl Objects for TestObjects {
    fn register(&self, provider: Box<dyn TypeProvider>) -> Result<(), ObjectError> {
        let mut slot = self.registered.lock().unwrap();
        if slot.contains_key(provider.kind()) {
            return Err(ObjectError::AlreadyExists);
        }
        slot.insert(provider.kind().into(), provider);
        Ok(())
    }
    fn create(&self, kind: &str, data: ObjectData) -> Result<ObjectVersion, ObjectError> {
        let id = ObjectId {
            kind: kind.into(),
            random: self.next_id.fetch_add(1, Ordering::Relaxed) as u128,
        };
        let version = self.with(kind, |p| p.create(&id, data))?;
        Ok(ObjectVersion { id, version })
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.with(&id.kind, |p| p.read(id, version))
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.with(&id.kind, |p| {
            if let Some(edit) = self.intervening.lock().unwrap().take() {
                p.update(id, edit)?;
            }
            p.update(id, data)
        })
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.with(&id.kind, |p| p.delete(id))
    }
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.with(kind, |p| p.list())
    }
}

fn setup() -> (ContextService, Arc<TestObjects>, Arc<TestStore>) {
    let objects = Arc::new(TestObjects::default());
    let store = Arc::new(TestStore::default());
    let contexts = ContextService::install(objects.clone(), store.clone()).unwrap();
    (contexts, objects, store)
}

fn text(value: &str) -> Part {
    Part::Text(value.into())
}

fn sealed_blocks(store: &TestStore) -> usize {
    store
        .blocks
        .lock()
        .unwrap()
        .values()
        .filter(|bytes| bytes.starts_with(b"S"))
        .count()
}

#[test]
fn appends_write_one_new_fragment_and_a_bounded_root_without_loading_the_prefix() {
    let (contexts, objects, store) = setup();
    let id = contexts.create(SegmentKind::Model).unwrap();
    let parts: Vec<_> = (0..64).map(|n| Part::Bytes(vec![n; 256])).collect();
    let mut blocks = 0;
    for (n, part) in parts.iter().enumerate() {
        contexts.append(&id, part.clone()).unwrap();
        let record = objects.read(&id, None).unwrap();
        assert!(record.data.bytes.len() < 112);
        assert_eq!(
            committed_size(store.as_ref(), &record.revision).unwrap(),
            (1, (n + 1) * 256)
        );
        let next = store.blocks.lock().unwrap().len();
        assert_eq!(next - blocks, if n == 0 { 2 } else { 1 });
        blocks = next;
    }
    assert_eq!(store.block_reads.load(Ordering::Relaxed), 0);
    let prefix = objects.read(&id, Some(4)).unwrap();
    assert_eq!(
        contexts.view_record(&prefix, &[0]).unwrap().segments,
        [Segment::Open(open(SegmentKind::Model, parts[..3].to_vec()))]
    );
    let expected = Body::from(open(SegmentKind::Model, parts)).bytes().unwrap();
    let hash = contexts.seal(&id, SegmentKind::User).unwrap();
    assert_eq!(store.get_block(hash).unwrap(), expected);
}

#[test]
fn borrowed_text_appends_match_the_existing_edit_format() {
    for n in [0, 127, 128, u128::MAX] {
        let owner = ObjectId {
            kind: "模型".into(),
            random: n,
        };
        for text in ["", "hello", "开"] {
            let append = format::TextAppend {
                owner: (&owner.kind, n),
                text,
            };
            let data = append.encode().unwrap();
            let canonical = Request::AppendOutput(owner.clone(), StoredPart::Text(text.into()))
                .encode()
                .unwrap();
            assert_eq!(data, canonical);
            let borrowed = format::TextAppend::read(&canonical).unwrap();
            assert_eq!(borrowed.owner, append.owner);
            assert_eq!(borrowed.text, text);
            let mut trailing = canonical;
            trailing.bytes.push(0);
            assert!(format::TextAppend::read(&trailing).is_none());
        }
    }
}

#[test]
fn small_outputs_publish_every_version_and_share_completed_text_blocks() {
    let (ctx, objects, store) = setup();
    let id = ctx.create(SegmentKind::Model).unwrap();
    let writer = ObjectId {
        kind: "model".into(),
        random: 31,
    };
    ctx.begin_output(&id, &writer).unwrap();
    let mut version = objects.read(&id, None).unwrap().revision.version;
    let mut expected = Vec::new();
    let mut snapshots = Vec::new();
    let mut visible = 0;
    for n in 0..256 {
        let value = ["é", "", "🦀", "ab"][n % 4];
        let part = text(value);
        expected.push(part.clone());
        ctx.append_output(&id, &writer, part).unwrap();
        version += 1;
        visible += value.len();
        let latest = objects.read(&id, None).unwrap();
        assert_eq!(latest.revision.version, version);
        assert_eq!(
            committed_size(store.as_ref(), &latest.revision).unwrap(),
            (1, visible)
        );
        if n == 0 || n % 63 == 0 || n == 255 {
            snapshots.push((latest, expected.len()));
        }
    }
    assert_eq!(store.block_reads.load(Ordering::Relaxed), 0);
    let blocks = store.blocks.lock().unwrap();
    assert_eq!(
        blocks
            .values()
            .filter(|b| b.starts_with(b"T"))
            .count(),
        3
    );
    assert!(!blocks.values().any(|b| b.starts_with(b"P")));
    drop(blocks);
    for (record, count) in snapshots {
        assert_eq!(
            ctx.view_record(&record, &[0]).unwrap().segments,
            [Segment::Open(open(
                SegmentKind::Model,
                expected[..count].to_vec()
            ))]
        );
    }
    let hash = ctx.seal(&id, SegmentKind::Tool).unwrap();
    assert_eq!(ctx.resolve(hash).unwrap().parts, expected);
}

#[test]
fn rollover_failure_and_fork_keep_request_ownership_and_exact_part_boundaries() {
    let (ctx, objects, store) = setup();
    let id = ctx.create(SegmentKind::Model).unwrap();
    let a = ObjectId {
        kind: "model".into(),
        random: 1,
    };
    let b = ObjectId {
        kind: "model".into(),
        random: 2,
    };
    ctx.begin_output(&id, &a).unwrap();
    ctx.begin_output(&id, &b).unwrap();
    let full = text(&"a".repeat(255));
    ctx.append_output(&id, &a, full.clone()).unwrap();
    let before = objects.read(&id, None).unwrap();
    store.fail_write.store(true, Ordering::Relaxed);
    assert_eq!(
        ctx.append_output(&id, &a, text("failed")),
        Err(ObjectError::Storage)
    );
    assert_eq!(objects.read(&id, None).unwrap(), before);
    let child = ctx.fork(&id).unwrap();
    assert_eq!(
        ctx.append_output(&child, &a, text("foreign")),
        Err(ObjectError::NotFound)
    );

    ctx.append_output(&id, &a, text("roll over")).unwrap();
    let rolled = objects.read(&id, None).unwrap();
    store.fail_write.store(true, Ordering::Relaxed);
    assert_eq!(
        ctx.append_output(&id, &a, text("failed")),
        Err(ObjectError::Storage)
    );
    assert_eq!(objects.read(&id, None).unwrap(), rolled);
    ctx.append_output(&id, &b, text("保留")).unwrap();
    let large = text(&"x".repeat(256));
    ctx.append_output(&id, &b, large.clone()).unwrap();
    ctx.append_output(&id, &a, text("")).unwrap();
    ctx.rollback_output(&id, &a).unwrap();
    assert_eq!(
        ctx.view(&id, &[0]).unwrap().segments,
        [Segment::Open(open(
            SegmentKind::Model,
            vec![text("保留"), large]
        ))]
    );
    // Reusing the request ID in the child only owns new output in the child.
    ctx.begin_output(&child, &a).unwrap();
    ctx.append_output(&child, &a, text("child")).unwrap();
    ctx.rollback_output(&child, &a).unwrap();
    assert_eq!(
        ctx.view(&child, &[0]).unwrap().segments,
        [Segment::Open(open(SegmentKind::Model, vec![full]))]
    );
}

#[test]
fn rollback_edits_only_the_request_across_seals_and_concurrent_appends() {
    let (ctx, _, _) = setup();
    let id = ctx.create(SegmentKind::Model).unwrap();
    let a = ObjectId {
        kind: "model".into(),
        random: 1,
    };
    let b = ObjectId {
        random: 2,
        ..a.clone()
    };
    ctx.begin_output(&id, &a).unwrap();
    ctx.begin_output(&id, &b).unwrap();
    ctx.append_output(&id, &a, text("discard")).unwrap();
    ctx.append(&id, text("keep")).unwrap();
    ctx.append_output(&id, &b, text("other")).unwrap();
    let original = ctx.seal(&id, SegmentKind::Model).unwrap();
    ctx.append_output(&id, &a, text("discard tail")).unwrap();
    thread::scope(|s| {
        s.spawn(|| ctx.append(&id, text("parallel")).unwrap());
        s.spawn(|| ctx.rollback_output(&id, &a).unwrap());
    });
    let view = ctx.view(&id, &[0, 1]).unwrap();
    let Segment::Sealed { hash, .. } = view.segments[0] else {
        panic!()
    };
    assert_eq!(
        ctx.resolve(hash).unwrap().parts,
        [text("keep"), text("other")]
    );
    assert_eq!(ctx.resolve(original).unwrap().parts.len(), 3);
    assert_eq!(
        view.segments[1],
        Segment::Open(open(SegmentKind::Model, vec![text("parallel")]))
    );
    ctx.rollback_output(&id, &b).unwrap();
    ctx.append_output(&id, &a, text("retried")).unwrap();
    ctx.commit_output(&id, &a).unwrap();
    assert_eq!(ctx.rollback_output(&id, &a), Err(ObjectError::NotFound));
    let view = ctx.view(&id, &[0, 1]).unwrap();
    let Segment::Sealed { hash, .. } = view.segments[0] else {
        panic!()
    };
    assert_eq!(ctx.resolve(hash).unwrap().parts, [text("keep")]);
    assert_eq!(
        view.segments[1],
        Segment::Open(open(
            SegmentKind::Model,
            vec![text("parallel"), text("retried")]
        ))
    );
}

#[test]
fn rollback_rereads_only_sealed_bodies_with_output_from_the_request() {
    let (ctx, objects, store) = setup();
    let id = ctx.create(SegmentKind::System).unwrap();
    ctx.append(&id, Part::Bytes(vec![7; 9626])).unwrap();
    let shared = ctx.seal(&id, SegmentKind::Model).unwrap();
    let history: Vec<_> = (0..20)
        .map(|n| open(SegmentKind::Tool, vec![Part::Bytes(vec![n; 8])]))
        .collect();
    ctx.append_history(&id, &history).unwrap();

    let request = ObjectId {
        kind: "model".into(),
        random: 1,
    };
    let other = ObjectId {
        random: 2,
        ..request.clone()
    };
    ctx.begin_output(&id, &request).unwrap();
    ctx.begin_output(&id, &other).unwrap();
    ctx.append_output(&id, &request, text("123")).unwrap();
    ctx.append_output(&id, &other, text("keep")).unwrap();
    let prior = ctx.seal(&id, SegmentKind::Model).unwrap();
    ctx.append_output(&id, &request, text("tail")).unwrap();
    let old = objects.read(&id, None).unwrap();
    let before = committed_size(store.as_ref(), &old.revision).unwrap();

    // The unrelated system payload is unavailable to the rollback. Its
    // descriptor and the original revision remain readable.
    let system_bytes = store.blocks.lock().unwrap().remove(&shared).unwrap();
    ctx.rollback_output(&id, &request).unwrap();
    ctx.rollback_output(&id, &request).unwrap();
    let new = objects.read(&id, None).unwrap();
    assert_eq!(
        committed_size(store.as_ref(), &new.revision).unwrap(),
        (before.0, before.1 - 7)
    );
    assert_eq!(
        committed_size(store.as_ref(), &old.revision).unwrap(),
        before
    );
    let view = ctx.view(&id, &[0, 21, 22]).unwrap();
    assert_eq!(view.segments[0], sealed(SegmentKind::System, shared));
    let Segment::Sealed { hash, .. } = view.segments[1] else {
        panic!()
    };
    assert_eq!(ctx.resolve(hash).unwrap().parts, [text("keep")]);
    assert_eq!(
        view.segments[2],
        Segment::Open(open(SegmentKind::Model, vec![]))
    );
    assert_eq!(
        ctx.resolve(prior).unwrap().parts,
        [text("123"), text("keep")]
    );
    ctx.rollback_output(&id, &other).unwrap();

    ctx.append_output(&id, &request, text("open only")).unwrap();
    ctx.rollback_output(&id, &request).unwrap();
    ctx.commit_output(&id, &request).unwrap();
    store.blocks.lock().unwrap().insert(shared, system_bytes);
}

#[test]
fn paged_history_preserves_output_offsets_and_reads_only_descriptor_pages_for_views() {
    let (ctx, objects, store) = setup();
    let id = ctx.create(SegmentKind::Model).unwrap();
    let request = ObjectId {
        kind: "request".into(),
        random: 11,
    };
    ctx.begin_output(&id, &request).unwrap();
    ctx.append_output(&id, &request, text("retry")).unwrap();
    let history: Vec<_> = (0..66)
        .map(|n| OpenSegment {
            kind: SegmentKind::Model,
            parts: vec![Part::Bytes(vec![n; 10])],
        })
        .collect();
    ctx.append_history(&id, &history).unwrap();
    let old = objects.read(&id, None).unwrap();
    let before_view = store.block_reads.load(Ordering::Relaxed);
    let reads = || store.block_reads.load(Ordering::Relaxed) - before_view;
    assert_eq!(
        committed_size(store.as_ref(), &old.revision).unwrap(),
        (67, 665)
    );
    assert_eq!(reads(), 0);
    assert_eq!(ctx.view_record(&old, &[66, 65]).unwrap().segments.len(), 2);
    assert_eq!(reads(), 0);
    let view = ctx.view_record(&old, &[0, 40, 0, 65, 66]).unwrap();
    assert_eq!(view.segments[0], view.segments[2]);
    assert!(reads() <= 4);
    ctx.rollback_output(&id, &request).unwrap();
    let Segment::Open(tail) = ctx.view(&id, &[66]).unwrap().segments.pop().unwrap() else {
        panic!()
    };
    assert!(tail.parts.is_empty());
    let child = ctx.fork(&id).unwrap();
    assert_eq!(
        ctx.view(&child, &[0, 65]).unwrap().segments,
        [view.segments[0].clone(), view.segments[3].clone()]
    );
}

#[test]
fn an_old_flat_history_remains_readable_across_its_first_paged_append() {
    let (ctx, objects, store) = setup();
    let body = Body::from(OpenSegment {
        kind: SegmentKind::System,
        parts: vec![text("prefix")],
    });
    let hash = store.put_block(&body.bytes().unwrap()).unwrap();
    let old = Request::Manifest(Manifest {
        sealed: vec![Sealed {
            kind: SegmentKind::System,
            hash: hash.0,
        }],
        open: Body::empty(SegmentKind::User),
    })
    .encode()
    .unwrap();
    let rev = objects.create(KIND, old).unwrap();
    ctx.append(&rev.id, text("new")).unwrap();
    let current = objects.read(&rev.id, None).unwrap();
    assert_eq!(committed_size(store.as_ref(), &rev).unwrap(), (2, 6));
    assert_eq!(
        committed_size(store.as_ref(), &current.revision).unwrap(),
        (2, 9)
    );
    assert_eq!(
        ctx.view_record(&objects.read(&rev.id, Some(rev.version)).unwrap(), &[0])
            .unwrap()
            .segments,
        ctx.view_record(&current, &[0]).unwrap().segments
    );
}
fn open(kind: SegmentKind, parts: Vec<Part>) -> OpenSegment {
    OpenSegment { kind, parts }
}
fn sealed(kind: SegmentKind, hash: ContentHash) -> Segment {
    Segment::Sealed { kind, hash }
}

#[test]
fn budget_keeps_cached_prefix_recent_history_and_mandatory_parts_in_manifest_order() {
    use iface_context::ByteEstimate;
    let (contexts, _, _) = setup();
    let id = contexts.create(SegmentKind::System).unwrap();
    for (s, next) in [
        ("rule", SegmentKind::User),
        ("question", SegmentKind::Model),
        ("old", SegmentKind::Tool),
        ("more", SegmentKind::Tool),
    ] {
        contexts.append(&id, text(s)).unwrap();
        contexts.seal(&id, next).unwrap();
    }
    contexts.append(&id, Part::Object(id.clone())).unwrap();
    contexts.seal(&id, SegmentKind::Model).unwrap();
    contexts.append(&id, text("last")).unwrap();
    let snapshot = contexts.snapshot(&id).unwrap();
    let budget = snapshot.bytes() - 7;
    let result = contexts.assemble(&id, budget, 2, &ByteEstimate).unwrap();
    assert_eq!(result.omitted, [2, 3]);
    assert_eq!(result.estimated_tokens, budget);
    assert_eq!(result.view, contexts.view(&id, &[0, 1, 4, 5]).unwrap());
    struct PerSegment;
    impl TokenEstimator for PerSegment {
        fn tokens(&self, _: &OpenSegment) -> usize {
            1
        }
    }
    let tiny = contexts.assemble(&id, 0, usize::MAX, &PerSegment).unwrap();
    assert_eq!(tiny.view, contexts.view(&id, &[1, 4]).unwrap());
    assert_eq!(tiny.estimated_tokens, 2);
    assert_eq!(tiny.omitted, [0, 2, 3, 5]);
    assert!(
        contexts
            .assemble(&id, 6, 2, &PerSegment)
            .unwrap()
            .omitted
            .is_empty()
    );
}

#[test]
fn sealed_readers_share_the_decoded_body_and_report_materialized_bytes() {
    for shared in [true, false] {
        let (ctx, _, store) = setup();
        let ctx = ctx.with_shared_reads(shared);
        let parent = ctx.create(SegmentKind::System).unwrap();
        ctx.append(&parent, Part::Text("prefix".into())).unwrap();
        let hash = ctx.seal(&parent, SegmentKind::User).unwrap();
        let before_reads = store.block_reads.load(Ordering::Relaxed);
        let first = ctx.read_sealed(hash).unwrap();
        let second = ctx.read_sealed(hash).unwrap();
        assert_eq!((first.shared, second.shared), (shared, shared));
        assert_eq!(Arc::ptr_eq(&first.body, &second.body), shared);
        assert_eq!(
            (first.copied_bytes, second.copied_bytes),
            (6, if shared { 0 } else { 6 })
        );
        assert_eq!(
            store.block_reads.load(Ordering::Relaxed) - before_reads,
            if shared { 0 } else { 2 }
        );
    }
}

#[test]
fn private_forks_keep_canonical_names_and_read_the_child_revision() {
    let (ctx, _, store) = setup();
    let ctx = ctx.with_shared_reads(false);
    let parent = ctx.create(SegmentKind::System).unwrap();
    ctx.append(&parent, text("shared instructions")).unwrap();
    let hash = ctx.seal(&parent, SegmentKind::User).unwrap();
    let encoded = store.get_block(hash).unwrap();
    let child = ctx.fork(&parent).unwrap();
    ctx.append(&child, text("private tail")).unwrap();
    let grandchild = ctx.fork(&child).unwrap();
    assert_eq!(ctx.private_fork_bytes(), 2 * encoded.len() as u64);
    let a = store.read(&child, None).unwrap();
    let b = store.read(&grandchild, None).unwrap();
    assert_ne!(a.data.bytes, b.data.bytes);
    for data in [&a.data, &b.data] {
        let (_, Some(private)) = private::split(&data.bytes).unwrap() else {
            panic!("missing private record");
        };
        assert!(private.ends_with(&encoded));
    }
    assert_eq!(
        ctx.resolve(hash).unwrap().parts,
        [text("shared instructions")]
    );
    // The public resolver and the version-owned read deliberately have
    // different backing. An unavailable canonical block cannot serve this read.
    store.blocks.lock().unwrap().remove(&hash);
    for id in [&child, &grandchild] {
        let pin = ctx.snapshot_pinned(id).unwrap();
        assert!(matches!(pin.segments[0].segment, Segment::Sealed { hash: h, .. } if h == hash));
        assert_eq!(
            pin.private_body(hash).unwrap().parts,
            [text("shared instructions")]
        );
        assert!(
            matches!(&pin.segments[1].segment, Segment::Open(tail) if tail.parts == [text("private tail")])
        );
    }
    store.fail_write.store(true, Ordering::Relaxed);
    assert!(ctx.fork(&child).is_err());
    assert_eq!(ctx.private_fork_bytes(), 2 * encoded.len() as u64);
}

#[test]
fn fork_shares_sealed_hashes_and_copies_the_open_tail_without_reading_blocks() {
    let (contexts, objects, store) = setup();
    let parent = contexts.create(SegmentKind::System).unwrap();
    contexts.append(&parent, text("A")).unwrap();
    let system = contexts.seal(&parent, SegmentKind::User).unwrap();
    contexts.append(&parent, text("question")).unwrap();
    let before_fork = store.block_reads.load(Ordering::Relaxed);
    let child = contexts.fork(&parent).unwrap();
    assert_ne!(child, parent);
    assert_eq!(store.block_reads.load(Ordering::Relaxed), before_fork);
    let shared = contexts.view(&parent, &[0, 1]).unwrap();
    assert_eq!(
        contexts.view(&child, &[0, 1]).unwrap().segments,
        shared.segments
    );
    contexts.append(&parent, text("parent")).unwrap();
    contexts.append(&child, text("child")).unwrap();
    for (id, suffix) in [(&parent, "parent"), (&child, "child")] {
        assert_eq!(
            contexts.view(id, &[0, 1]).unwrap().segments,
            vec![
                sealed(SegmentKind::System, system),
                Segment::Open(open(
                    SegmentKind::User,
                    vec![text("question"), text(suffix)]
                )),
            ]
        );
    }
    let same = contexts.create(SegmentKind::System).unwrap();
    contexts.append(&same, text("A")).unwrap();
    assert_eq!(contexts.seal(&same, SegmentKind::Tool), Ok(system));
    assert_eq!(sealed_blocks(&store), 1);
    assert_eq!(
        store.get_block(system).unwrap(),
        b"S\x00\x01\x00\x01A"
    );
    objects.delete(&parent).unwrap();
    assert_eq!(
        contexts.resolve(system).unwrap(),
        open(SegmentKind::System, vec![text("A")])
    );
    assert_eq!(
        contexts.view(&child, &[0]).unwrap().segments,
        vec![sealed(SegmentKind::System, system)]
    );
}

#[test]
fn sealing_preserves_roles_part_boundaries_and_full_object_ids() {
    let (contexts, _, _) = setup();
    let object = ObjectId {
        kind: "展示".into(),
        random: u128::MAX,
    };
    let parts = vec![
        text("α"),
        Part::Bytes(vec![0, 255]),
        Part::Object(object.clone()),
    ];
    let mut hashes = Vec::new();
    for kind in [
        SegmentKind::System,
        SegmentKind::User,
        SegmentKind::Model,
        SegmentKind::Tool,
        SegmentKind::Reference,
    ] {
        let id = contexts.create(kind).unwrap();
        for part in &parts {
            contexts.append(&id, part.clone()).unwrap();
        }
        let hash = contexts.seal(&id, SegmentKind::User).unwrap();
        assert_eq!(contexts.resolve(hash).unwrap(), open(kind, parts.clone()));
        assert!(!hashes.contains(&hash));
        hashes.push(hash);
    }
    for parts in [
        vec![text("ab"), text("c")],
        vec![text("a"), text("bc")],
        vec![text("abc")],
        vec![Part::Bytes(b"abc".to_vec())],
        vec![Part::Object(object.clone())],
        vec![Part::Object(ObjectId {
            kind: "agent".into(),
            ..object
        })],
    ] {
        let id = contexts.create(SegmentKind::Tool).unwrap();
        for part in parts {
            contexts.append(&id, part).unwrap();
        }
        let hash = contexts.seal(&id, SegmentKind::Tool).unwrap();
        assert!(!hashes.contains(&hash));
        hashes.push(hash);
    }
}

#[test]
fn view_uses_the_requested_order_and_stops_the_stable_prefix_at_the_first_open_segment() {
    let (contexts, _, _) = setup();
    let id = contexts.create(SegmentKind::System).unwrap();
    let first = contexts.seal(&id, SegmentKind::User).unwrap();
    let second = contexts.seal(&id, SegmentKind::Model).unwrap();
    let tail = Segment::Open(open(SegmentKind::Model, vec![]));
    let first = sealed(SegmentKind::System, first);
    let second = sealed(SegmentKind::User, second);
    for (order, expected, prefix) in [
        (
            vec![1, 0, 2, 1],
            vec![second.clone(), first.clone(), tail.clone(), second.clone()],
            2,
        ),
        (vec![2, 0], vec![tail, first.clone()], 0),
        (vec![0, 1, 0], vec![first.clone(), second, first], 3),
        (vec![], vec![], 0),
    ] {
        let view = contexts.view(&id, &order).unwrap();
        assert_eq!(view.context, id);
        assert_eq!(view.segments, expected);
        assert_eq!(view.stable_prefix_len(), prefix);
    }
    assert_eq!(contexts.view(&id, &[3]), Err(ObjectError::InvalidData));
}

#[test]
fn compression_replaces_only_the_selected_range_and_keeps_one_open_tail() {
    let (contexts, objects, _) = setup();
    let id = contexts.create(SegmentKind::System).unwrap();
    contexts.append(&id, text("policy")).unwrap();
    let first = contexts.seal(&id, SegmentKind::Tool).unwrap();
    contexts.append(&id, text("observation")).unwrap();
    let second = contexts.seal(&id, SegmentKind::Model).unwrap();
    contexts.append(&id, text("answer")).unwrap();
    let child = contexts.fork(&id).unwrap();
    let original = contexts.view(&child, &[0, 1, 2]).unwrap();
    let summary = open(SegmentKind::Tool, vec![text("summary")]);
    contexts
        .compress_with(&id, 0, 2, &|inputs| {
            assert_eq!(inputs[1].parts, [text("observation")]);
            Ok(summary.clone())
        })
        .unwrap();
    let view = contexts.view(&id, &[0, 1]).unwrap();
    let Segment::Sealed {
        kind: SegmentKind::Tool,
        hash,
    } = view.segments[0]
    else {
        panic!("expected sealed summary")
    };
    assert_eq!(contexts.resolve(hash).unwrap(), summary);
    assert_eq!(contexts.originals(&id, 0).unwrap(), [first, second]);
    assert_eq!(contexts.resolve(first).unwrap().parts, [text("policy")]);
    assert_eq!(
        view.segments[1],
        Segment::Open(open(SegmentKind::Model, vec![text("answer")]))
    );
    let revision = objects.read(&id, None).unwrap().revision;
    for (first, count) in [(0, 0), (2, 1), (1, 2), (usize::MAX, 2)] {
        assert_eq!(
            contexts.compress(&id, first, count, summary.clone()),
            Err(ObjectError::InvalidData)
        );
    }
    assert_eq!(objects.read(&id, None).unwrap().revision, revision);
    contexts.compress(&id, 0, 2, summary).unwrap();
    let sources = contexts.originals(&id, 0).unwrap();
    assert_eq!(sources[0], hash);
    assert_eq!(
        contexts.block_originals(sources[0]).unwrap(),
        [first, second]
    );
    assert_eq!(
        contexts.resolve(sources[1]).unwrap().parts,
        [text("answer")]
    );
    contexts.append(&id, text("more")).unwrap();
    assert_eq!(
        contexts.view(&id, &[0]).unwrap().segments,
        vec![Segment::Open(open(
            SegmentKind::Tool,
            vec![text("summary"), text("more")]
        ))]
    );
    assert_eq!(contexts.view(&child, &[0, 1, 2]).unwrap(), original);
}

#[test]
fn compression_rejects_protected_ranges_and_stale_summaries() {
    let (contexts, _, _) = setup();
    let id = contexts.create(SegmentKind::User).unwrap();
    contexts.append(&id, text("verbatim")).unwrap();
    contexts.seal(&id, SegmentKind::Tool).unwrap();
    contexts.append(&id, Part::Object(id.clone())).unwrap();
    contexts.seal(&id, SegmentKind::Model).unwrap();
    let summary = open(SegmentKind::Model, vec![text("summary")]);
    let before = contexts.snapshot(&id).unwrap();
    for (first, count) in [(0, 1), (1, 1), (1, 2)] {
        assert_eq!(
            contexts.compress(&id, first, count, summary.clone()),
            Err(ObjectError::InvalidData)
        );
    }
    assert_eq!(before, contexts.snapshot(&id).unwrap());
    contexts.append(&id, text("concurrent write")).unwrap();
    assert_eq!(
        contexts.compress_at_version(&id, before.version, 2, 1, summary),
        Err(ObjectError::Conflict)
    );
    assert!(contexts.originals(&id, 2).unwrap().is_empty());
}

#[test]
fn seal_retries_the_observed_revision_and_manifest_write_failures_leave_the_open_tail() {
    let (contexts, objects, store) = setup();
    let id = contexts.create(SegmentKind::User).unwrap();
    contexts.append(&id, text("initial")).unwrap();
    *objects.intervening.lock().unwrap() =
        Some(Request::Append(text("racing").into()).encode().unwrap());
    let hash = contexts.seal(&id, SegmentKind::Model).unwrap();
    assert_eq!(sealed_blocks(&store), 1);
    assert_eq!(
        contexts.resolve(hash).unwrap(),
        open(SegmentKind::User, vec![text("initial"), text("racing")])
    );
    contexts.append(&id, text("result")).unwrap();
    store.fail_write.store(true, Ordering::Relaxed);
    assert_eq!(
        contexts.seal(&id, SegmentKind::Tool),
        Err(ObjectError::Storage)
    );
    assert_eq!(
        contexts.view(&id, &[1]).unwrap().segments,
        vec![Segment::Open(open(
            SegmentKind::Model,
            vec![text("result")]
        ))]
    );
    contexts.seal(&id, SegmentKind::Tool).unwrap();
    assert_eq!(sealed_blocks(&store), 2);
}

#[test]
fn concurrent_appends_preserve_every_part_and_objects_expose_the_same_version() {
    let (contexts, objects, _) = setup();
    let id = contexts.create(SegmentKind::Reference).unwrap();
    thread::scope(|scope| {
        for value in 0..16 {
            let (contexts, id) = (&contexts, &id);
            scope.spawn(move || contexts.append(id, Part::Bytes(vec![value])).unwrap());
        }
    });
    let target = ObjectId {
        kind: "agent".into(),
        random: 71,
    };
    contexts.append(&id, Part::Object(target.clone())).unwrap();
    let record = objects.read(&id, None).unwrap();
    assert_eq!(record.revision.version, 18);
    assert_eq!(record.data.references[0].target, target);
    let view = contexts.view(&id, &[0]).unwrap();
    let Segment::Open(open) = &view.segments[0] else {
        panic!("expected open tail")
    };
    let mut values: Vec<_> = open
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Bytes(b) => Some(b[0]),
            _ => None,
        })
        .collect();
    values.sort_unstable();
    assert_eq!(values, (0..16).collect::<Vec<_>>());
    assert_eq!(
        contexts.append(&target, text("wrong type")),
        Err(ObjectError::UnknownType)
    );
}

#[test]
fn context_usage_reports_sealed_kind_and_open_tail_without_materializing_views() {
    let (contexts, _, _) = setup();
    let id = contexts.create(SegmentKind::User).unwrap();
    contexts.append(&id, text("question")).unwrap();
    contexts.seal(&id, SegmentKind::Model).unwrap();
    contexts.append(&id, text("answer")).unwrap();

    let usage = contexts.context_usage(&id).unwrap();
    assert_eq!(usage.segments.len(), 2);
    assert_eq!(usage.segments[0].kind, SegmentKind::User);
    assert!(usage.segments[0].sealed);
    assert!(usage.segments[0].bytes >= "question".len());
    assert_eq!(usage.segments[1].kind, SegmentKind::Model);
    assert!(!usage.segments[1].sealed);
    assert_eq!(usage.segments[1].bytes, "answer".len());
}
