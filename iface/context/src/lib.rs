#![no_std]
#![forbid(unsafe_code)]

//! Ordered open and content-addressed sealed context segments.

extern crate alloc;

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectRecord};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SegmentKind {
    System,
    User,
    Model,
    Tool,
    Reference,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Part {
    Text(String),
    Bytes(Vec<u8>),
    Object(ObjectId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenSegment {
    pub kind: SegmentKind,
    pub parts: Vec<Part>,
}

/// A read-only materialization of a sealed content hash. Copied bytes count
/// payload materialized by this read, including a first fill of a shared body.
pub struct ResolvedSegment {
    pub body: Arc<OpenSegment>,
    pub copied_bytes: usize,
    pub shared: bool,
}

impl OpenSegment {
    /// A typed reference in the current manifest is live for retention purposes.
    pub fn protected(&self) -> bool {
        self.kind == SegmentKind::User || self.parts.iter().any(|p| matches!(p, Part::Object(_)))
    }

    pub fn bytes(&self) -> usize {
        self.parts
            .iter()
            .map(|part| match part {
                Part::Text(s) => s.len(),
                Part::Bytes(b) => b.len(),
                Part::Object(id) => id.kind.len() + 33, // kind, separator, 32 hex digits
            })
            .sum()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Segment {
    Sealed {
        kind: SegmentKind,
        hash: ContentHash,
    },
    Open(OpenSegment),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextView {
    pub context: ObjectId,
    pub segments: Vec<Segment>,
}

impl ContextView {
    pub fn stable_prefix_len(&self) -> usize {
        self.segments
            .iter()
            .take_while(|s| matches!(s, Segment::Sealed { .. }))
            .count()
    }
}

pub trait TokenEstimator {
    fn tokens(&self, segment: &OpenSegment) -> usize;

    /// True when every segment costs exactly its logical byte length.
    fn counts_bytes(&self) -> bool {
        false
    }
}

pub type Summarizer<'a> = dyn Fn(&[OpenSegment]) -> Result<OpenSegment, ObjectError> + 'a;

/// Conservative default when the model tokenizer is unavailable.
pub struct ByteEstimate;
impl TokenEstimator for ByteEstimate {
    fn tokens(&self, segment: &OpenSegment) -> usize {
        segment.bytes()
    }

    fn counts_bytes(&self) -> bool {
        true
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetedView {
    pub view: ContextView,
    /// Source indices in manifest order.
    pub omitted: Vec<usize>,
    /// May exceed the budget when the mandatory parts alone exceed it.
    pub estimated_tokens: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentInfo {
    pub segment: Segment,
    pub bytes: usize,
    pub protected: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub version: iface_object::Version,
    pub segments: Vec<SegmentInfo>,
}

/// Segment metadata for diagnostics that must not materialize sealed bodies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextUsage {
    pub version: iface_object::Version,
    pub segments: Vec<ContextSegmentUsage>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextSegmentUsage {
    pub kind: SegmentKind,
    pub sealed: bool,
    /// Stored block length for sealed segments, logical payload length if open.
    pub bytes: usize,
}

impl Snapshot {
    pub fn new(version: iface_object::Version, segments: Vec<SegmentInfo>) -> Self {
        Self { version, segments }
    }

    pub fn bytes(&self) -> usize {
        self.segments.iter().map(|s| s.bytes).sum()
    }
}

/// Segment metadata and a lease on the exact revision it describes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedSnapshot {
    pub snapshot: Snapshot,
    _pin: iface_object::VersionHandle,
    private: Option<Arc<BTreeMap<ContentHash, Arc<OpenSegment>>>>,
}

impl PinnedSnapshot {
    pub fn with_pin(snapshot: Snapshot, pin: iface_object::VersionHandle) -> Self {
        Self {
            snapshot,
            _pin: pin,
            private: None,
        }
    }

    /// A fork with sharing disabled owns these bodies at the pinned revision.
    pub fn with_private_bodies(mut self, bodies: BTreeMap<ContentHash, Arc<OpenSegment>>) -> Self {
        self.private = Some(Arc::new(bodies));
        self
    }

    pub fn private_body(&self, hash: ContentHash) -> Option<&OpenSegment> {
        self.private.as_ref()?.get(&hash).map(Arc::as_ref)
    }

    pub fn has_private_bodies(&self) -> bool {
        self.private.is_some()
    }
}

impl core::ops::Deref for PinnedSnapshot {
    type Target = Snapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

pub trait Contexts: Send + Sync {
    fn create(&self, kind: SegmentKind) -> Result<ObjectId, ObjectError>;
    /// A private, short-lived context with a distinct source type for event routing.
    fn create_scratch(&self, _kind: SegmentKind) -> Result<ObjectId, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn append(&self, id: &ObjectId, part: Part) -> Result<(), ObjectError>;
    /// Insert completed segments immediately before the open tail in one object revision.
    fn append_history(&self, _id: &ObjectId, _segments: &[OpenSegment]) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Enroll a model request. Its chunks are visible in arrival order alongside ordinary appends.
    fn begin_output(&self, _context: &ObjectId, _request: &ObjectId) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn append_output(
        &self,
        _context: &ObjectId,
        _request: &ObjectId,
        _part: Part,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Remove this request's chunks. The same request can append a new attempt.
    fn rollback_output(&self, _context: &ObjectId, _request: &ObjectId) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Keep the visible chunks and release their association with this request.
    fn commit_output(&self, _context: &ObjectId, _request: &ObjectId) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn seal(&self, id: &ObjectId, next: SegmentKind) -> Result<ContentHash, ObjectError>;
    /// Seal the open segment and start its successor. The caller only observes
    /// the committed transition. Use `seal` when the content hash is needed.
    fn advance(&self, id: &ObjectId, next: SegmentKind) -> Result<(), ObjectError> {
        self.seal(id, next).map(|_| ())
    }
    fn fork(&self, id: &ObjectId) -> Result<ObjectId, ObjectError>;
    /// Encoded sealed body bytes committed into private children by fork and derive.
    fn private_fork_bytes(&self) -> u64 {
        0
    }
    fn view(&self, id: &ObjectId, order: &[usize]) -> Result<ContextView, ObjectError>;
    /// Assemble from an already paged revision, even if a newer revision exists.
    fn view_record(
        &self,
        _record: &ObjectRecord,
        _order: &[usize],
    ) -> Result<ContextView, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn snapshot(&self, id: &ObjectId) -> Result<Snapshot, ObjectError> {
        self.snapshot_pinned(id).map(|pinned| pinned.snapshot)
    }
    /// Count segment kinds without resolving or caching sealed segment bodies.
    fn context_usage(&self, _id: &ObjectId) -> Result<ContextUsage, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Keep the exact revision available while the caller uses its segments.
    fn snapshot_pinned(&self, _id: &ObjectId) -> Result<PinnedSnapshot, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Reserve `cached_prefix` leading sealed segments when possible. Shed the oldest
    /// optional history after that prefix first, then shorten the prefix from its end.
    fn assemble(
        &self,
        _id: &ObjectId,
        _budget: usize,
        _cached_prefix: usize,
        _estimator: &dyn TokenEstimator,
    ) -> Result<BudgetedView, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn resolve(&self, hash: ContentHash) -> Result<OpenSegment, ObjectError>;
    fn read_sealed(&self, hash: ContentHash) -> Result<ResolvedSegment, ObjectError> {
        let body = self.resolve(hash)?;
        Ok(ResolvedSegment {
            copied_bytes: body.bytes(),
            body: Arc::new(body),
            shared: false,
        })
    }
    /// Immediate source hashes in replacement order, including the archived open tail.
    fn originals(&self, _id: &ObjectId, _index: usize) -> Result<Vec<ContentHash>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn block_originals(&self, _hash: ContentHash) -> Result<Vec<ContentHash>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn compress(
        &self,
        id: &ObjectId,
        first: usize,
        count: usize,
        replacement: OpenSegment,
    ) -> Result<(), ObjectError>;
    /// Apply an asynchronous summary only to the observed revision.
    fn compress_at_version(
        &self,
        _id: &ObjectId,
        _expected: iface_object::Version,
        _first: usize,
        _count: usize,
        _replacement: OpenSegment,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }

    fn compress_with(
        &self,
        id: &ObjectId,
        first: usize,
        count: usize,
        summarize: &Summarizer<'_>,
    ) -> Result<(), ObjectError> {
        let snapshot = self.snapshot(id)?;
        let end = first.checked_add(count).ok_or(ObjectError::InvalidData)?;
        let range = snapshot
            .segments
            .get(first..end)
            .ok_or(ObjectError::InvalidData)?;
        if range.is_empty() || range.iter().any(|s| s.protected) {
            return Err(ObjectError::InvalidData);
        }
        let originals = range
            .iter()
            .map(|s| match &s.segment {
                Segment::Sealed { hash, .. } => self.resolve(*hash),
                Segment::Open(body) => Ok(body.clone()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let replacement = summarize(&originals)?;
        self.compress_at_version(id, snapshot.version, first, count, replacement)
    }
}

pub const SCRATCH_KIND: &str = "context-scratch";
pub const CONTEXT_KIND: &str = "context";
pub const CONTEXT_GROWTH: &str = "context.growth";
