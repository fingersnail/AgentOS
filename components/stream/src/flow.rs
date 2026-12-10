use crate::{EdgeTable, StreamState, edges::{EdgeDelta, index}};
use alloc::{sync::Arc, vec::Vec};
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion, TypeProvider,
    Version, VersionHandle,
};
use iface_platform::Locked;
use agent_base::sync::ThreadLock;
use crate::runtime::submissions::{Admitted, Submissions};

pub(crate) const FLOW_KIND: &str = "stream-flow";

// FLB1 flat manifests contain a checkpoint and up to 31 edits. Stores that
// support links use FLT1 and share immutable index nodes between revisions.
pub(crate) const CHECKPOINT_INTERVAL: usize = 32;
const MANIFEST: &[u8; 4] = b"FLB1";

pub(crate) fn manifest(blocks: &[ContentHash]) -> ObjectData {
    let mut bytes = Vec::with_capacity(MANIFEST.len() + 32 * blocks.len());
    bytes.extend_from_slice(MANIFEST);
    for block in blocks {
        bytes.extend_from_slice(&block.0);
    }
    ObjectData { bytes, references: Vec::new() }
}

fn read_blocks(store: &dyn ObjectStore, hashes: &[u8]) -> Result<ObjectData, ObjectError> {
    let (hashes, remainder) = hashes.as_chunks::<32>();
    if !remainder.is_empty() || hashes.len() > CHECKPOINT_INTERVAL {
        return Err(ObjectError::InvalidData);
    }
    let (first, edits) = hashes.split_first().ok_or(ObjectError::InvalidData)?;
    let mut table = EdgeTable::decode(&store.get_block(ContentHash(*first))?)?;
    for hash in edits {
        table.stage(EdgeDelta::decode(&store.get_block(ContentHash(*hash))?)?);
    }
    Ok(ObjectData { bytes: table.encode(), references: Vec::new() })
}

const INDEX: &[u8; 4] = b"FLT1";

// Publish short edits directly in the revision. When the bounded overlay fills,
// move it into immutable trie nodes. Repeated changes to one exit take one key.
pub(crate) const INLINE_KEYS: usize = 12;

fn indexed_manifest(
    base: ContentHash, root: Option<ContentHash>, tail: &EdgeDelta,
) -> Result<ObjectData, ObjectError> {
    let mut bytes = Vec::with_capacity(69 + tail.len() * 69);
    bytes.extend_from_slice(INDEX);
    bytes.push(u8::from(root.is_some()));
    bytes.extend_from_slice(&base.0);
    if let Some(hash) = root {
        bytes.extend_from_slice(&hash.0);
    }
    if tail.len() != 0 {
        tail.encode_into(0, &mut bytes)?;
    }
    Ok(ObjectData { bytes, references: Vec::new() })
}

fn stored_graph(bytes: &[u8]) -> bool {
    bytes.starts_with(INDEX) || bytes.starts_with(MANIFEST)
}

fn expand(store: &dyn ObjectStore, bytes: &[u8]) -> Result<ObjectData, ObjectError> {
    if let Some(hashes) = bytes.strip_prefix(MANIFEST) {
        return read_blocks(store, hashes);
    }
    let raw = bytes.strip_prefix(INDEX).ok_or(ObjectError::InvalidData)?;
    let (&has_root, raw) = raw.split_first().ok_or(ObjectError::InvalidData)?;
    let (base, raw) = raw.split_first_chunk::<32>().ok_or(ObjectError::InvalidData)?;
    let (root, raw) = match has_root {
        0 => (None, raw),
        1 => {
            let (hash, raw) = raw.split_first_chunk::<32>().ok_or(ObjectError::InvalidData)?;
            (Some(ContentHash(*hash)), raw)
        }
        _ => return Err(ObjectError::InvalidData),
    };
    let mut body = store.get_block(ContentHash(*base))?;
    if root.is_some() || !raw.is_empty() {
        let mut table = EdgeTable::decode(&body)?;
        if let Some(hash) = root {
            index::materialize(store, hash, &mut table)?;
        }
        if !raw.is_empty() {
            table.stage(EdgeDelta::decode(raw)?);
        }
        body = table.encode();
    }
    Ok(ObjectData { bytes: body, references: Vec::new() })
}

#[derive(Clone)]
pub(crate) enum History {
    Flat(Vec<ContentHash>),
    Indexed { base: ContentHash, root: Option<Arc<index::Node>>, tail: Arc<EdgeDelta> },
}

impl History {
    pub(crate) fn new(store: &dyn ObjectStore, initial: &[u8]) -> Self {
        if store.linked_blocks().is_some() {
            Self::Indexed { base: ContentHash::of(initial), root: None, tail: Arc::default() }
        } else {
            Self::Flat(Vec::new())
        }
    }

    pub(crate) fn checkpoint(&self) -> bool {
        matches!(self, Self::Flat(blocks) if blocks.is_empty() || blocks.len() == CHECKPOINT_INTERVAL)
    }

    pub(crate) fn into_spare(self) -> Option<Arc<EdgeDelta>> {
        match self {
            Self::Indexed { tail, .. } if Arc::strong_count(&tail) == 1 => Some(tail),
            _ => None,
        }
    }

    pub(crate) fn write(
        self, store: &dyn ObjectStore, id: &ObjectId, head: u64, delta: &EdgeDelta,
        checkpoint: Option<Vec<u8>>, spare: Option<Arc<EdgeDelta>>,
    ) -> Result<(Self, Version), ObjectError> {
        match self {
            Self::Flat(mut blocks) => {
                let (bytes, mut roots) = if let Some(snapshot) = checkpoint {
                    blocks.clear();
                    let roots = EdgeTable::decode(&snapshot)?.body_hashes().collect::<Vec<_>>();
                    (snapshot, roots)
                } else {
                    let mut roots = store.reclaimable_blocks(&ObjectVersion { id: id.clone(), version: head })?;
                    roots.extend(delta.body_hashes());
                    (delta.encode(head)?, roots)
                };
                let (hash, _pin) = store.put_reclaimable_block_pinned(&bytes)?;
                blocks.push(hash);
                roots.extend(blocks.iter().copied());
                roots.sort_unstable();
                roots.dedup();
                let version = store.write_with_reclaimable_blocks(id, manifest(&blocks), &roots)?;
                Ok((Self::Flat(blocks), version))
            }
            Self::Indexed { base, mut root, tail } => {
                // Only the previous committed tail can be recycled. The current
                // snapshot stays readable if the store rejects this version.
                let mut next = spare.unwrap_or_default();
                let staged = Arc::make_mut(&mut next);
                staged.reset_from(&tail);
                staged.overlay(delta);
                let mut pins = Vec::new();
                if staged.len() > INLINE_KEYS {
                    let linked = store.linked_blocks().ok_or(ObjectError::Unsupported)?;
                    root = Some(index::Node::update(root.as_ref(), core::mem::take(staged), linked, &mut pins)?);
                }
                let hash = root.as_ref().map(|node| node.hash);
                let manifest = indexed_manifest(base, hash, staged)?;
                let roots: smallvec::SmallVec<[ContentHash; 16]> = core::iter::once(base).chain(hash).chain(staged.body_hashes()).collect();
                let version = store.write_with_reclaimable_blocks(id, manifest, &roots)?;
                Ok((Self::Indexed { base, root, tail: next }, version))
            }
        }
    }
}

pub(crate) struct FlowType<L> {
    pub clock: Arc<dyn iface_platform::Clock>,
    pub store: Arc<dyn ObjectStore>,
    pub live: Arc<L>,
    pub submissions: Arc<ThreadLock<Submissions>>,
}

impl<L> FlowType<L> {
    fn admit(&self, hashes: impl Iterator<Item = ContentHash>) -> Result<Admitted, ObjectError> {
        hashes.map(|hash| Submissions::admit(&self.submissions, self.store.as_ref(), hash).map(|pin| (hash, pin))).collect()
    }
}

impl<L: Locked<StreamState> + Send + Sync> TypeProvider for FlowType<L> {
    fn kind(&self) -> &str {
        FLOW_KIND
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        if id.kind != FLOW_KIND || !data.references.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        let bodies: Vec<_> = EdgeTable::decode(&data.bytes)?.body_hashes().collect();
        self.store.ensure_absent(id)?;
        let admitted = self.admit(bodies.iter().copied())?;
        let version = if let Some(linked) = self.store.linked_blocks() {
            let (base, _pin) = linked.put_linked_block_pinned(&data.bytes, &bodies)?;
            self.store.write_with_reclaimable_blocks(id, indexed_manifest(base, None, &EdgeDelta::default())?, &[base])
        } else {
            self.store.write_with_reclaimable_blocks(id, data, &bodies)
        }?;
        Submissions::publish(&self.submissions, &self.store, id, admitted);
        Ok(version)
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        let visible = version.or_else(|| self.live.with(|s| s.published(id)));
        let (mut record, _pin) = match visible {
            Some(version) => self.store.read_for_paging_pinned(&ObjectVersion { id: id.clone(), version })?,
            None => self.store.read_latest_for_paging_pinned(id)?,
        };
        if stored_graph(&record.data.bytes) {
            record.data = expand(self.store.as_ref(), &record.data.bytes)?;
        }
        Ok(record)
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let row = self.store.retain_version(revision)?;
        let record = row.read()?;
        if stored_graph(&record.data.bytes) {
            let bytes = record.data.bytes;
            let store = self.store.clone();
            let revision = revision.clone();
            return Ok(VersionHandle::new(revision.clone(), move || Ok(ObjectRecord {
                revision: revision.clone(),
                data: expand(store.as_ref(), &bytes)?,
            })).with_lease(Arc::new(row)));
        }
        Ok(row)
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        if !data.references.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        let ticket = data
            .bytes
            .as_slice()
            .try_into()
            .map_err(|_| ObjectError::Unsupported)?;
        let change = self
            .live
            .with(|state| state.prepare_graph(id, u64::from_le_bytes(ticket)))?;
        let admitted = self.admit(change.delta.body_hashes())?;
        let version = change.publish(self.store.as_ref(), self.clock.as_ref(), id)?;
        Submissions::publish(&self.submissions, &self.store, id, admitted);
        Ok(version)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.store.delete(id)?;
        drop(self.submissions.with(|s| s.forget(id)));
        self.live.with(|state| state.forget_flow(id));
        Ok(())
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.store.list(FLOW_KIND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_tests::host::HostLock;
    use iface_stream::{Edit, Exit, Target};
    use objstore::MemoryStore;

    #[test]
    fn failed_indexed_write_preserves_the_tail_held_by_another_reader() {
        let store = MemoryStore::new(HostLock::new);
        let fragment = ContentHash::of(b"entry");
        let table = EdgeTable::new(fragment, 1);
        let edge = Exit { fragment, number: 0 };
        let mut previous = EdgeDelta::default();
        table.plan(&mut previous, &Edit::Disconnect { edge, end: true }, |_| None).unwrap();
        let original = previous.encode(0).unwrap();
        let base = ContentHash::of(b"missing graph block");
        let history = History::Indexed { base, root: None, tail: Arc::new(previous) };
        assert!(history.clone().into_spare().is_none());

        let mut change = EdgeDelta::default();
        table.plan(&mut change, &Edit::Disconnect { edge, end: false }, |_| None).unwrap();
        let absent = ObjectId { kind: FLOW_KIND.into(), random: 1 };
        assert!(history.clone().write(&store, &absent, 1, &change, None, Some(Arc::default())).is_err());
        assert_eq!(history.into_spare().unwrap().encode(0).unwrap(), original);
    }

    #[test]
    fn flat_manifests_still_replay_in_publication_order() {
        let store = MemoryStore::new(HostLock::new);
        let entry = ContentHash::of(b"entry");
        let table = EdgeTable::new(entry, 1);
        let edge = Exit { fragment: entry, number: 0 };
        let mut delta = EdgeDelta::default();
        table.plan(&mut delta, &Edit::Disconnect { edge, end: true }, |_| None).unwrap();
        let (base, _base_pin) = store.put_reclaimable_block_pinned(&table.encode()).unwrap();
        let (edit, _edit_pin) = store.put_reclaimable_block_pinned(&delta.encode(1).unwrap()).unwrap();
        let data = expand(&store, &manifest(&[base, edit]).bytes).unwrap();
        assert_eq!(EdgeTable::decode(&data.bytes).unwrap().target(edge), Ok(Target::End));
    }
}
