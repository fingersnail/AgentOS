use super::*;
use agent_base::sha256::{Digest, Sha256};
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Weak,
};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_object::{ContentHash, ObjectData, ObjectRecord, VersionHandle};

#[derive(Default)]
struct Versions {
    recent: VecDeque<Arc<ObjectRecord>>,
    index: Vec<Weak<ObjectRecord>>,
}

#[derive(Default)]
struct CollectingStore {
    objects: Mutex<BTreeMap<ObjectId, Versions>>,
    blocks: Mutex<BTreeMap<ContentHash, Vec<u8>>>,
    attachment_bytes_read: Arc<AtomicUsize>,
}

impl CollectingStore {
    fn copy_record(row: &ObjectRecord, attachment_bytes: &AtomicUsize) -> ObjectRecord {
        if row.revision.id.kind == WebType::Attachment.name() {
            attachment_bytes.fetch_add(row.data.bytes.len(), Ordering::Relaxed);
        }
        row.clone()
    }

    fn record(
        &self,
        id: &ObjectId,
        version: Option<u64>,
    ) -> Result<Arc<ObjectRecord>, ObjectError> {
        let objects = self.objects.lock().unwrap();
        let rows = objects.get(id).ok_or(ObjectError::NotFound)?;
        match version {
            None => rows.recent.back().cloned(),
            Some(v) => v
                .checked_sub(1)
                .and_then(|i| rows.index.get(i as usize))
                .and_then(Weak::upgrade),
        }
        .ok_or(ObjectError::NotFound)
    }
}

impl ObjectStore for CollectingStore {
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        let mut objects = self.objects.lock().unwrap();
        let rows = objects.entry(id.clone()).or_default();
        let version = rows.index.len() as u64 + 1;
        let row = Arc::new(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data,
        });
        rows.index.push(Arc::downgrade(&row));
        rows.recent.push_back(row);
        if rows.recent.len() > 2 {
            rows.recent.pop_front();
        }
        Ok(version)
    }
    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        let row = self.record(id, version)?;
        Ok(Self::copy_record(&row, &self.attachment_bytes_read))
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let row = self.record(&revision.id, Some(revision.version))?;
        let attachment_bytes = self.attachment_bytes_read.clone();
        Ok(VersionHandle::new(revision.clone(), move || {
            Ok(Self::copy_record(&row, &attachment_bytes))
        }))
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
            .filter_map(|(_, versions)| versions.recent.back().map(|r| r.revision.clone()))
            .collect())
    }
    fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        let hash = ContentHash(Sha256::digest(bytes).into());
        self.blocks.lock().unwrap().insert(hash, bytes.to_vec());
        Ok(hash)
    }
    fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.blocks
            .lock()
            .unwrap()
            .get(&hash)
            .cloned()
            .ok_or(ObjectError::NotFound)
    }
}

#[test]
fn message_checks_the_exact_attachment_revision_without_reading_its_body() {
    let store = Arc::new(CollectingStore::default());
    let sys = System::mount_store(store.clone(), Arc::new(Kernel::default())).unwrap();
    let records = &sys.records;
    let chat = records.create_conversation().unwrap();
    let attachment = records
        .objects
        .create(WebType::Attachment.name(), format::data(vec![42; 8192], []))
        .unwrap();
    let message = |revision| {
        let original = format::Original {
            conversation: chat.clone(),
            text: "input".into(),
            files: vec![iface_display::MessageFile {
                path: "data".into(),
                mode: None,
                object: Some(revision),
            }],
        };
        records.objects.create(
            WebType::Message.name(),
            format::data(original.bytes().unwrap(), []),
        )
    };
    assert!(message(attachment.clone()).is_ok());
    assert_eq!(store.attachment_bytes_read.load(Ordering::Relaxed), 0);
    assert!(
        message(ObjectVersion {
            id: chat.clone(),
            version: 1
        })
        .is_err()
    );
    assert!(
        message(ObjectVersion {
            version: attachment.version + 1,
            ..attachment.clone()
        })
        .is_err()
    );
    assert_eq!(
        records
            .objects
            .read(&attachment.id, Some(attachment.version))
            .unwrap()
            .data
            .bytes
            .len(),
        8192
    );
    assert_eq!(store.attachment_bytes_read.load(Ordering::Relaxed), 8192);
    records.objects.delete(&attachment.id).unwrap();
    assert!(message(attachment).is_err());
}

#[test]
fn replay_retains_only_published_revisions_and_releases_them_with_the_chat() {
    let store = Arc::new(CollectingStore::default());
    let sys = System::mount_store(store.clone(), Arc::new(Kernel::default())).unwrap();
    let r = &sys.records;
    let chat = r.create_conversation().unwrap();
    let message = r.message(&chat, "work").unwrap();
    let h = handoff(&sys, &message, 1);
    r.handoff(h.clone()).unwrap();
    let pack = |n: u8| r.pack(files(&[n])).unwrap();
    let owner = id("agent", 1);
    let env = id("environment", 2);
    let selected = r.publish(&owner, &env, pack(1), None).unwrap();
    r.select(&chat, selected.revision.clone()).unwrap();
    let display_id = &selected.revision.id;
    let linked = r.publish(&owner, &env, pack(2), Some(display_id)).unwrap();
    let mut previous = None;
    let mut revisions = Vec::new();
    for n in 1..=12 {
        let mut output = text(&alloc::format!("output {n}"));
        if n == 1 {
            output.displays.push(DisplayLink {
                revision: linked.revision.clone(),
                title: "chart".into(),
            });
        }
        let next = r.write_output(previous.as_ref(), output).unwrap();
        if n % 2 == 1 {
            r.project_version(VersionedProjection {
                handoff: h.clone(),
                kind: if n == 11 {
                    ProjectionKind::Reply
                } else {
                    ProjectionKind::Progress
                },
                content: next.clone(),
            })
            .unwrap();
        }
        previous = Some(next.clone());
        revisions.push(next);
    }
    for n in 3..=8 {
        r.publish(&owner, &env, pack(n), Some(display_id)).unwrap();
    }
    assert_eq!(r.current(&chat).unwrap(), Some(selected.clone()));
    assert_eq!(r.asset(&linked.revision, "app.js").unwrap().body, [2]);
    let entries = r.entries(&chat).unwrap();
    let mut projected = Vec::new();
    for entry in entries {
        if let ConversationEntry::Output(p) = entry {
            store.read(&p.content.id, Some(p.content.version)).unwrap();
            assert_eq!(
                r.read_output(&p.content).unwrap().text,
                alloc::format!("output {}", p.content.version)
            );
            projected.push(p.content);
        }
    }
    assert_eq!(
        projected,
        revisions.iter().step_by(2).cloned().collect::<Vec<_>>()
    );
    assert_eq!(r.read_output(&revisions[3]), Err(ObjectError::NotFound));
    assert_eq!(
        r.read_version(&ObjectVersion {
            id: display_id.clone(),
            version: 3
        }),
        Err(ObjectError::NotFound)
    );
    assert_eq!(
        r.snapshot(&chat)
            .unwrap()
            .iter()
            .filter(|u| matches!(u, iface_display::gateway::Update::Projection { .. }))
            .count(),
        6
    );
    for v in 1..=store.latest_version(&chat).unwrap() {
        store.read(&chat, Some(v)).unwrap();
    }
    r.objects.delete(&chat).unwrap();
    assert_eq!(r.read_output(&revisions[0]), Err(ObjectError::NotFound));
    assert_eq!(r.read_version(&linked.revision), Err(ObjectError::NotFound));
}
