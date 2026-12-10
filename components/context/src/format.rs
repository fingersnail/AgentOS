//! Each sealed hash covers the block type, semantic kind and ordered typed parts.
//! New context revisions link immutable pages of kind/hash descriptors.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_context::{OpenSegment, Part, Segment, SegmentKind};
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectStore, Reference, ReferenceKind, Version,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

mod prepared;
mod text_run;
pub(crate) use prepared::History;
use text_run::{TEXT_LIMIT, TextRun};
pub(crate) use text_run::{TextAppend, extend_record};

// Block tags participate in the content hash and separate payload types.
const DIRECTORY_BLOCK: &[u8] = b"D";
const OPEN_BASE: &[u8] = b"O";
const PART_LINK: &[u8] = b"P";
const SEGMENT_FORMAT: &[u8; 1] = b"S";
const CONTEXT_WITH_TEXT: &[u8; 1] = b"R";
const TEXT_BLOCK: &[u8; 1] = b"T";
pub(crate) type PendingBlockPins = Vec<(ContentHash, Arc<dyn core::any::Any + Send + Sync>)>;

fn put_pending_block(
    store: &dyn ObjectStore,
    bytes: &[u8],
    pending: &mut PendingBlockPins,
) -> Result<ContentHash, ObjectError> {
    let (hash, pin) = store.put_reclaimable_block_pinned(bytes)?;
    pending.push((hash, pin));
    Ok(hash)
}

fn pack<T: Serialize>(format: &[u8], value: &T) -> Result<Vec<u8>, ObjectError> {
    postcard::to_extend(value, format.to_vec()).map_err(|_| ObjectError::InvalidData)
}

fn unpack<T: DeserializeOwned>(format: &[u8], bytes: &[u8]) -> Result<T, ObjectError> {
    let body = bytes
        .strip_prefix(format)
        .ok_or(ObjectError::InvalidData)?;
    decode_exact(body)
}

fn decode_exact<T: DeserializeOwned>(body: &[u8]) -> Result<T, ObjectError> {
    let (value, rest) = postcard::take_from_bytes(body).map_err(|_| ObjectError::InvalidData)?;
    if !rest.is_empty() {
        return Err(ObjectError::InvalidData);
    }
    Ok(value)
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "ObjectId")]
struct IdEncoding {
    kind: iface_object::ObjectKind,
    random: u128,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "SegmentKind")]
enum KindEncoding {
    System,
    User,
    Model,
    Tool,
    Reference,
}

// Summaries also retain the ordered hashes of their source segments.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) enum StoredPart {
    Text(String),
    Bytes(Vec<u8>),
    Object(#[serde(with = "IdEncoding")] ObjectId),
    Originals(Vec<[u8; 32]>),
}

impl From<Part> for StoredPart {
    fn from(part: Part) -> Self {
        match part {
            Part::Text(value) => Self::Text(value),
            Part::Bytes(value) => Self::Bytes(value),
            Part::Object(value) => Self::Object(value),
        }
    }
}

impl StoredPart {
    pub(super) fn visible_bytes(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Bytes(bytes) => bytes.len(),
            Self::Object(id) => id.kind.len() + 33,
            Self::Originals(_) => 0,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Body {
    #[serde(with = "KindEncoding")]
    pub kind: SegmentKind,
    pub parts: Vec<StoredPart>,
}

impl Body {
    pub fn visible_bytes(&self) -> usize {
        self.parts.iter().map(StoredPart::visible_bytes).sum()
    }

    pub fn originals(&self) -> Vec<ContentHash> {
        self.parts
            .iter()
            .find_map(|part| match part {
                StoredPart::Originals(hashes) => {
                    Some(hashes.iter().copied().map(ContentHash).collect())
                }
                _ => None,
            })
            .unwrap_or_default()
    }
    pub fn empty(kind: SegmentKind) -> Self {
        Self {
            kind,
            parts: Vec::new(),
        }
    }

    pub fn bytes(&self) -> Result<Vec<u8>, ObjectError> {
        pack(SEGMENT_FORMAT, self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        unpack(SEGMENT_FORMAT, bytes)
    }

    fn references(&self) -> Vec<Reference> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                StoredPart::Object(id) => Some(Reference {
                    target: id.clone(),
                    kind: ReferenceKind::Ordinary,
                }),
                _ => None,
            })
            .collect()
    }
}

impl From<OpenSegment> for Body {
    fn from(open: OpenSegment) -> Self {
        Self {
            kind: open.kind,
            parts: open.parts.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<Body> for OpenSegment {
    fn from(body: Body) -> Self {
        Self {
            kind: body.kind,
            parts: body
                .parts
                .into_iter()
                .filter_map(|part| match part {
                    StoredPart::Text(v) => Some(Part::Text(v)),
                    StoredPart::Bytes(v) => Some(Part::Bytes(v)),
                    StoredPart::Object(v) => Some(Part::Object(v)),
                    StoredPart::Originals(_) => None,
                })
                .collect(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Sealed {
    #[serde(with = "KindEncoding")]
    pub kind: SegmentKind,
    pub hash: [u8; 32],
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Manifest {
    pub sealed: Vec<Sealed>,
    pub open: Body,
}

impl Manifest {
    pub fn segment(&self, index: usize) -> Result<Segment, ObjectError> {
        if index == self.sealed.len() {
            return Ok(Segment::Open(self.open.clone().into()));
        }
        let segment = self.sealed.get(index).ok_or(ObjectError::InvalidData)?;
        Ok(Segment::Sealed {
            kind: segment.kind,
            hash: ContentHash(segment.hash),
        })
    }

    pub fn from_record(data: &ObjectData, store: &dyn ObjectStore) -> Result<Self, ObjectError> {
        match Request::decode(data)? {
            Request::Head(head, _) => head.materialize(store),
            Request::Open(log) => log.restore(store)?.0.materialize(store),
            Request::Manifest(manifest) => Ok(manifest),
            _ => Err(ObjectError::InvalidData),
        }
    }
}

// A head keeps at most one page of recent descriptors. Completed pages have
// stable content hashes and survive forks and subsequent appends without copying.
const PAGE_ENTRIES: usize = 16;

#[derive(Deserialize, Serialize)]
struct Page {
    previous: Option<[u8; 32]>,
    entries: Vec<Sealed>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Head {
    page: Page,
    pub count: usize,
    pub sealed_bytes: usize,
    pub open: Body,
}

impl Head {
    fn empty(open: Body) -> Self {
        Self {
            page: Page {
                previous: None,
                entries: Vec::new(),
            },
            count: 0,
            sealed_bytes: 0,
            open,
        }
    }

    pub fn push(
        &mut self,
        store: &dyn ObjectStore,
        entry: Sealed,
        bytes: usize,
        pending: &mut PendingBlockPins,
    ) -> Result<(), ObjectError> {
        self.push_descriptor(store, entry, pending)?;
        self.sealed_bytes = self
            .sealed_bytes
            .checked_add(bytes)
            .ok_or(ObjectError::Exhausted)?;
        Ok(())
    }

    fn push_descriptor(
        &mut self,
        store: &dyn ObjectStore,
        entry: Sealed,
        pending: &mut PendingBlockPins,
    ) -> Result<(), ObjectError> {
        if self.page.entries.len() == PAGE_ENTRIES {
            let hash = put_pending_block(store, &pack(DIRECTORY_BLOCK, &self.page)?, pending)?;
            self.page = Page {
                previous: Some(hash.0),
                entries: Vec::new(),
            };
        }
        self.count = self.count.checked_add(1).ok_or(ObjectError::Exhausted)?;
        self.page.entries.push(entry);
        Ok(())
    }

    // The prior head already validated the bodies. Rollback changes only
    // descriptors whose payload lost parts and supplies their exact byte delta.
    pub fn from_revised_directory(
        store: &dyn ObjectStore,
        manifest: Manifest,
        sealed_bytes: usize,
        pending: &mut PendingBlockPins,
    ) -> Result<Self, ObjectError> {
        let mut head = Self::empty(manifest.open);
        head.sealed_bytes = sealed_bytes;
        for entry in manifest.sealed {
            head.push_descriptor(store, entry, pending)?;
        }
        Ok(head)
    }

    pub fn from_manifest(
        store: &dyn ObjectStore,
        manifest: Manifest,
        pending: &mut PendingBlockPins,
    ) -> Result<Self, ObjectError> {
        let mut head = Self::empty(manifest.open);
        for entry in manifest.sealed {
            let body = Body::from_bytes(&store.get_block(ContentHash(entry.hash))?)?;
            if body.kind != entry.kind {
                return Err(ObjectError::InvalidData);
            }
            head.push(store, entry, body.visible_bytes(), pending)?;
        }
        Ok(head)
    }

    pub fn select(
        self,
        store: &dyn ObjectStore,
        order: &[usize],
    ) -> Result<Vec<Segment>, ObjectError> {
        let first = self
            .count
            .checked_sub(self.page.entries.len())
            .ok_or(ObjectError::InvalidData)?;
        if order.iter().all(|&i| i >= first) {
            let page = Manifest {
                sealed: self.page.entries,
                open: self.open,
            };
            return order.iter().map(|&i| page.segment(i - first)).collect();
        }
        let state = self.materialize(store)?;
        order.iter().map(|&i| state.segment(i)).collect()
    }

    pub fn materialize(self, store: &dyn ObjectStore) -> Result<Manifest, ObjectError> {
        let mut page = self.page;
        let mut remaining = self.count;
        let mut pages = Vec::new();
        loop {
            if page.entries.len() > PAGE_ENTRIES {
                return Err(ObjectError::InvalidData);
            }
            remaining = remaining
                .checked_sub(page.entries.len())
                .ok_or(ObjectError::InvalidData)?;
            pages.push(page.entries);
            match (page.previous, remaining) {
                (None, 0) => break,
                (Some(hash), n) if n >= PAGE_ENTRIES => {
                    page = unpack(DIRECTORY_BLOCK, &store.get_block(ContentHash(hash))?)?;
                    if page.entries.len() != PAGE_ENTRIES {
                        return Err(ObjectError::InvalidData);
                    }
                }
                _ => return Err(ObjectError::InvalidData),
            }
        }
        Ok(Manifest {
            sealed: pages.into_iter().rev().flatten().collect(),
            open: self.open,
        })
    }

    fn reclaimable_blocks(
        &self,
        store: &dyn ObjectStore,
        roots: &mut BTreeSet<ContentHash>,
    ) -> Result<(), ObjectError> {
        roots.extend(
            self.page
                .entries
                .iter()
                .map(|entry| ContentHash(entry.hash)),
        );
        let mut remaining = self.count.saturating_sub(self.page.entries.len());
        let mut previous = self.page.previous;
        while let Some(hash) = previous {
            if remaining < PAGE_ENTRIES {
                return Err(ObjectError::InvalidData);
            }
            let hash = ContentHash(hash);
            roots.insert(hash);
            let page: Page = unpack(DIRECTORY_BLOCK, &store.get_block(hash)?)?;
            if page.entries.len() != PAGE_ENTRIES {
                return Err(ObjectError::InvalidData);
            }
            roots.extend(page.entries.iter().map(|entry| ContentHash(entry.hash)));
            remaining -= page.entries.len();
            previous = page.previous;
        }
        if remaining != 0 {
            return Err(ObjectError::InvalidData);
        }
        Ok(())
    }
}

/// Type-specific edits pass through Objects::update so the registry serializes
/// mutations and emits the same versioned change events as for other objects.
pub(crate) type Outputs = BTreeMap<ObjectId, Vec<(usize, usize)>>;

/// A revision shares its immutable base and prior appends. Only the new part
/// and the new root enter the journal. The generic object record carries the
/// ordinary references from all open parts, in their original order.
#[derive(Deserialize, Serialize)]
pub(crate) struct OpenHead {
    base: [u8; 32],
    tip: Option<[u8; 32]>,
    // Number of immutable links, excluding the text kept in this revision.
    appended: usize,
    #[serde(skip)]
    tail: Option<TextRun>,
    pub segments: usize,
    pub bytes: usize,
    owners: Vec<ObjectId>,
    #[serde(skip)]
    references: Vec<Reference>,
}

#[derive(Deserialize, Serialize)]
struct Fragment {
    previous: Option<[u8; 32]>,
    owner: Option<ObjectId>,
    part: StoredPart,
}

enum Link {
    Part(Fragment),
    Text(Option<[u8; 32]>, TextRun),
}

impl Link {
    fn read(store: &dyn ObjectStore, hash: ContentHash) -> Result<Self, ObjectError> {
        let bytes = store.get_block(hash)?;
        if let Some(body) = bytes.strip_prefix(TEXT_BLOCK) {
            let (previous, run) = TextRun::decode_link(body)?;
            Ok(Self::Text(previous, run))
        } else {
            Ok(Self::Part(unpack(PART_LINK, &bytes)?))
        }
    }

    fn previous(&self) -> Option<[u8; 32]> {
        match self {
            Self::Part(fragment) => fragment.previous,
            Self::Text(previous, _) => *previous,
        }
    }
}

impl OpenHead {
    pub fn new(
        store: &dyn ObjectStore,
        head: Head,
        outputs: Outputs,
        pending: &mut PendingBlockPins,
    ) -> Result<Self, ObjectError> {
        let bytes = pack(OPEN_BASE, &(&head, &outputs))?;
        let base = if let Some(linked) = store.linked_blocks() {
            // The base is immutable for this stream. Register its directory
            // closure once, including directories made from an older manifest.
            let mut roots = BTreeSet::new();
            head.reclaimable_blocks(store, &mut roots)?;
            let (hash, pin) =
                linked.put_linked_block_pinned(&bytes, &roots.into_iter().collect::<Vec<_>>())?;
            pending.push((hash, pin));
            hash
        } else {
            put_pending_block(store, &bytes, pending)?
        };
        Ok(Self {
            segments: head.count.checked_add(1).ok_or(ObjectError::Exhausted)?,
            bytes: head
                .sealed_bytes
                .checked_add(head.open.visible_bytes())
                .ok_or(ObjectError::Exhausted)?,
            references: head.open.references(),
            owners: outputs.keys().cloned().collect(),
            base: base.0,
            tip: None,
            appended: 0,
            tail: None,
        })
    }

    pub fn append(
        mut self,
        store: &dyn ObjectStore,
        owner: Option<ObjectId>,
        part: StoredPart,
        pending: &mut PendingBlockPins,
    ) -> Result<Self, ObjectError> {
        if owner
            .as_ref()
            .is_some_and(|id| self.owners.binary_search(id).is_err())
        {
            return Err(ObjectError::NotFound);
        }
        self.bytes = self
            .bytes
            .checked_add(part.visible_bytes())
            .ok_or(ObjectError::Exhausted)?;
        if let StoredPart::Object(id) = &part {
            self.references.push(Reference {
                target: id.clone(),
                kind: ReferenceKind::Ordinary,
            });
        }
        match (owner, part) {
            (Some(owner), StoredPart::Text(text)) if text.len() < TEXT_LIMIT => {
                if self
                    .tail
                    .as_ref()
                    .is_some_and(|run| !run.fits(&owner, &text))
                {
                    self.flush_text(store, pending)?;
                }
                self.tail
                    .get_or_insert_with(|| TextRun::new(owner))
                    .push(&text);
            }
            (owner, part) => {
                self.flush_text(store, pending)?;
                let delta = Fragment {
                    previous: self.tip,
                    owner,
                    part,
                };
                self.link(store, &pack(PART_LINK, &delta)?, pending)?;
            }
        }
        Ok(self)
    }

    fn flush_text(
        &mut self,
        store: &dyn ObjectStore,
        pending: &mut PendingBlockPins,
    ) -> Result<(), ObjectError> {
        if let Some(run) = self.tail.take() {
            self.link(store, &run.encode_link(self.tip)?, pending)?;
        }
        Ok(())
    }

    fn link(
        &mut self,
        store: &dyn ObjectStore,
        bytes: &[u8],
        pending: &mut PendingBlockPins,
    ) -> Result<(), ObjectError> {
        self.appended = self.appended.checked_add(1).ok_or(ObjectError::Exhausted)?;
        let hash = if let Some(linked) = store.linked_blocks() {
            let (hash, pin) =
                linked.put_linked_block_pinned(bytes, self.tip.map(ContentHash).as_slice())?;
            pending.push((hash, pin));
            hash
        } else {
            put_pending_block(store, bytes, pending)?
        };
        self.tip = Some(hash.0);
        Ok(())
    }

    pub fn tip(&self) -> Option<ContentHash> {
        self.tip.map(ContentHash)
    }

    pub fn fork(mut self) -> Self {
        self.owners.clear();
        if let Some(run) = &mut self.tail {
            run.owner = None;
        }
        self
    }

    fn base(&self, store: &dyn ObjectStore) -> Result<(Head, Outputs), ObjectError> {
        unpack(OPEN_BASE, &store.get_block(ContentHash(self.base))?)
    }

    fn reclaimable_blocks(
        &self,
        store: &dyn ObjectStore,
        roots: &mut BTreeSet<ContentHash>,
    ) -> Result<(), ObjectError> {
        let base = ContentHash(self.base);
        roots.insert(base);
        self.base(store)?.0.reclaimable_blocks(store, roots)?;
        let mut tip = self.tip;
        let mut count = 0;
        while let Some(hash) = tip {
            if count == self.appended {
                return Err(ObjectError::InvalidData);
            }
            let hash = ContentHash(hash);
            roots.insert(hash);
            tip = Link::read(store, hash)?.previous();
            count += 1;
        }
        if count != self.appended {
            return Err(ObjectError::InvalidData);
        }
        Ok(())
    }

    pub fn select(
        self,
        store: &dyn ObjectStore,
        order: &[usize],
    ) -> Result<Vec<Segment>, ObjectError> {
        // A view of sealed history needs only the immutable directory.
        if order
            .iter()
            .all(|&i| Some(i) != self.segments.checked_sub(1))
        {
            return self.base(store)?.0.select(store, order);
        }
        self.restore(store)?.0.select(store, order)
    }

    pub fn restore(self, store: &dyn ObjectStore) -> Result<(Head, Outputs), ObjectError> {
        let (mut head, mut outputs) = self.base(store)?;
        self.replay(
            store,
            head.count,
            head.sealed_bytes,
            &mut head.open,
            &mut outputs,
        )?;
        Ok((head, outputs))
    }

    fn replay(
        &self,
        store: &dyn ObjectStore,
        count: usize,
        sealed_bytes: usize,
        open: &mut Body,
        outputs: &mut Outputs,
    ) -> Result<(), ObjectError> {
        outputs.retain(|owner, _| self.owners.binary_search(owner).is_ok());
        if outputs.len() != self.owners.len() || count.checked_add(1) != Some(self.segments) {
            return Err(ObjectError::InvalidData);
        }
        let mut tip = self.tip;
        let mut fragments = Vec::new();
        while let Some(hash) = tip {
            if fragments.len() == self.appended {
                return Err(ObjectError::InvalidData);
            }
            let fragment = Link::read(store, ContentHash(hash))?;
            tip = fragment.previous();
            fragments.push(fragment);
        }
        if fragments.len() != self.appended {
            return Err(ObjectError::InvalidData);
        }
        for fragment in fragments.into_iter().rev() {
            match fragment {
                Link::Part(fragment) => {
                    if let Some(offsets) =
                        fragment.owner.as_ref().and_then(|id| outputs.get_mut(id))
                    {
                        offsets.push((count, open.parts.len()));
                    }
                    open.parts.push(fragment.part);
                }
                Link::Text(_, run) => run.replay(count, open, outputs)?,
            }
        }
        if let Some(run) = &self.tail {
            run.replay(count, open, outputs)?;
        }
        if open.references() != self.references
            || sealed_bytes.checked_add(open.visible_bytes()) != Some(self.bytes)
        {
            return Err(ObjectError::InvalidData);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    Manifest(Manifest),
    Fork(#[serde(with = "IdEncoding")] ObjectId),
    Append(StoredPart),
    Seal {
        expected: Version,
        #[serde(with = "KindEncoding")]
        next: SegmentKind,
    },
    Compress {
        first: usize,
        count: usize,
        replacement: Body,
    },
    CompressAt {
        expected: Version,
        first: usize,
        count: usize,
        replacement: Body,
    },
    BeginOutput(ObjectId),
    AppendOutput(ObjectId, StoredPart),
    RollbackOutput(ObjectId),
    CommitOutput(ObjectId),
    AppendHistory(Vec<Body>),
    Head(Head, Outputs),
    Open(OpenHead),
}

impl Request {
    /// Roots directly named by this snapshot. An updater combines these with
    /// its prior revision's roots for append-only edits, avoiding reads of the
    /// immutable prefix. Replacing history still uses the full graph walk.
    pub(crate) fn direct_reclaimable_blocks(&self) -> Result<Vec<ContentHash>, ObjectError> {
        let mut roots = BTreeSet::new();
        match self {
            Self::Manifest(state) => {
                roots.extend(state.sealed.iter().map(|entry| ContentHash(entry.hash)));
            }
            Self::Head(head, _) => {
                roots.extend(
                    head.page
                        .entries
                        .iter()
                        .map(|entry| ContentHash(entry.hash)),
                );
                roots.extend(head.page.previous.map(ContentHash));
            }
            Self::Open(log) => {
                roots.insert(ContentHash(log.base));
                roots.extend(log.tip.map(ContentHash));
            }
            _ => return Err(ObjectError::InvalidData),
        }
        Ok(roots.into_iter().collect())
    }

    pub(crate) fn reclaimable_blocks(
        &self,
        store: &dyn ObjectStore,
    ) -> Result<Vec<ContentHash>, ObjectError> {
        let mut roots = BTreeSet::new();
        match self {
            Self::Manifest(state) => {
                roots.extend(state.sealed.iter().map(|entry| ContentHash(entry.hash)));
            }
            Self::Head(head, _) => head.reclaimable_blocks(store, &mut roots)?,
            Self::Open(log) => log.reclaimable_blocks(store, &mut roots)?,
            _ => return Err(ObjectError::InvalidData),
        }
        Ok(roots.into_iter().collect())
    }

    fn references(&self) -> Vec<Reference> {
        match self {
            Self::Manifest(state) => state.open.references(),
            Self::Head(head, _) => head.open.references(),
            Self::Open(log) => log.references.clone(),
            _ => Vec::new(),
        }
    }

    pub fn encode(&self) -> Result<ObjectData, ObjectError> {
        let bytes = if let Self::Open(log) = self
            && let Some(tail) = &log.tail
        {
            log.encode_text(tail)?
        } else {
            postcard::to_allocvec(self).map_err(|_| ObjectError::InvalidData)?
        };
        Ok(ObjectData {
            bytes,
            references: self.references(),
        })
    }

    pub fn decode(data: &ObjectData) -> Result<Self, ObjectError> {
        let (bytes, _) = super::private::split(&data.bytes)?;
        let mut request = if let Some(body) = bytes.strip_prefix(CONTEXT_WITH_TEXT) {
            Self::Open(OpenHead::decode_text(body)?)
        } else {
            decode_exact(bytes)?
        };
        if let Self::Open(log) = &mut request {
            if data
                .references
                .iter()
                .any(|r| r.kind != ReferenceKind::Ordinary)
            {
                return Err(ObjectError::InvalidData);
            }
            log.references.clone_from(&data.references);
        } else if request.references() != data.references {
            return Err(ObjectError::InvalidData);
        }
        Ok(request)
    }
}
