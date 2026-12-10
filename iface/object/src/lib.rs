#![no_std]
#![feature(allocator_ext, clone_from_ref)]
#![forbid(unsafe_code)]

//! Object identity, lifecycle, storage and type-provider protocol.

extern crate alloc;
#[cfg(test)]
extern crate std;

mod commit;
mod kind;
pub use kind::ObjectKind;
#[cfg(feature = "content-hash")]
mod hash;
#[cfg(feature = "content-hash")]
pub use hash::{ContentHasher, install_sha256};
mod block;
pub use block::{LinkedBlocks, ResidentBlock};
mod pages;
pub use commit::{CommitProbe, CommitSpan, TurnProbe, TurnSpan};
#[cfg(feature = "domain-page-allocator")]
pub use pages::install_region_page_allocator;
pub use pages::{
    AtomicOperand, AtomicPageAdmission, AtomicPageStep, LeaseWrite, PAGE_SIZE, PageRecord,
    PageReplacement, PageUpdateMetrics, ReadOnlyPage, RegionLease, RegionPage, RegionPageAllocator,
    RegionPages, RegionReadCredential, WeakRegionPages,
};

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct ObjectId {
    pub kind: ObjectKind,
    pub random: u128,
}

impl core::fmt::Display for ObjectId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}_{:032x}", self.kind, self.random)
    }
}

impl ObjectId {
    /// Copy this identity when allocation failure must be reported to its caller.
    pub fn try_clone(&self) -> Result<Self, ObjectError> {
        Ok(Self { kind: self.kind.try_clone().map_err(|_| ObjectError::OutOfMemory)?, random: self.random })
    }

    /// Allocate a random identity from a complete 128-bit platform entropy sample.
    pub fn generate(
        kind: &str,
        entropy: &dyn iface_platform::Entropy,
    ) -> Result<Self, iface_platform::PlatformError> {
        let mut bytes = [0; 16];
        entropy.fill(&mut bytes)?;
        Ok(Self {
            kind: kind.into(),
            random: u128::from_le_bytes(bytes),
        })
    }

    /// Parse a kind and a 32-digit hexadecimal suffix separated by the last underscore.
    pub fn parse(text: &str) -> Option<Self> {
        let (kind, digits) = text.rsplit_once('_')?;
        if kind.is_empty() || digits.len() != 32 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            kind: kind.into(),
            random: u128::from_str_radix(digits, 16).ok()?,
        })
    }
}

#[cfg(test)]
mod id_tests {
    use super::ObjectId;
    use alloc::string::ToString;

    #[test]
    fn generated_id_uses_the_whole_little_endian_sample() {
        struct Sequence;
        impl iface_platform::Entropy for Sequence {
            fn fill(&self, bytes: &mut [u8]) -> Result<(), iface_platform::PlatformError> {
                assert_eq!(bytes.len(), 16);
                for (i, byte) in bytes.iter_mut().enumerate() {
                    *byte = i as u8;
                }
                Ok(())
            }
        }
        let id = ObjectId::generate("sample", &Sequence).unwrap();
        assert_eq!(id.to_string(), "sample_0f0e0d0c0b0a09080706050403020100");
        let hash = super::ContentHash(core::array::from_fn(|i| i as u8));
        assert_eq!(
            hash.to_string(),
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        );
    }

    #[test]
    fn object_id_text_round_trip() {
        let id = ObjectId {
            kind: "work_item".into(),
            random: 0xabcd,
        };
        assert_eq!(id.to_string(), "work_item_0000000000000000000000000000abcd");
        assert_eq!(ObjectId::parse(&id.to_string()), Some(id.clone()));
        assert_eq!(
            ObjectId::parse("work_item_0000000000000000000000000000ABcD"),
            Some(id)
        );
    }

    #[test]
    fn object_id_requires_kind_separator_and_fixed_hex_digits() {
        for text in [
            "_00000000000000000000000000000000",
            "00000000000000000000000000000000",
            "k_0",
            "k_000000000000000000000000000000000",
            "k_+0000000000000000000000000000000",
            "k_z0000000000000000000000000000000",
        ] {
            assert_eq!(ObjectId::parse(text), None, "{text}");
        }
    }
}

/// SHA-256 of the immutable bytes.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContentHash(pub [u8; 32]);

impl core::fmt::Display for ContentHash {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

pub type Version = u64;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct ObjectVersion {
    pub id: ObjectId,
    pub version: Version,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceKind {
    Ordinary,
    Strong,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reference {
    pub target: ObjectId,
    pub kind: ReferenceKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectData {
    pub bytes: Vec<u8>,
    pub references: Vec<Reference>,
}

impl ObjectData {
    /// Materialize a private record without modifying its source on failure.
    pub fn try_copy(bytes: &[u8], references: &[Reference]) -> Result<Self, ObjectError> {
        Self::try_copy_parts(bytes, &[], references)
    }

    pub fn try_copy_parts(bytes: &[u8], prefix: &[Reference], suffix: &[Reference]) -> Result<Self, ObjectError> {
        let mut data = Vec::new();
        data.try_reserve_exact(bytes.len()).map_err(|_| ObjectError::OutOfMemory)?;
        data.extend_from_slice(bytes);
        Ok(Self { bytes: data, references: Self::try_copy_reference_parts(prefix, suffix)? })
    }

    pub fn try_copy_references(source: &[Reference]) -> Result<Vec<Reference>, ObjectError> {
        Self::try_copy_reference_parts(&[], source)
    }

    pub fn try_copy_reference_parts(prefix: &[Reference], suffix: &[Reference]) -> Result<Vec<Reference>, ObjectError> {
        let mut references = Vec::new();
        let len = prefix.len().checked_add(suffix.len()).ok_or(ObjectError::Exhausted)?;
        references.try_reserve_exact(len).map_err(|_| ObjectError::OutOfMemory)?;
        for reference in prefix.iter().chain(suffix) {
            references.push(Reference { kind: reference.kind, target: reference.target.try_clone()? });
        }
        Ok(references)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectRecord {
    pub revision: ObjectVersion,
    pub data: ObjectData,
}

type PinAction = dyn Fn(&ObjectVersion, &mut dyn FnMut(Arc<dyn core::any::Any + Send + Sync>) -> bool) -> bool
    + Send
    + Sync;

/// A weak reference to one provider revision. Upgrading holds its payload for
/// the duration of an activity. Retired revisions cannot start a new pin.
pub struct WeakVersion {
    pub revision: ObjectVersion,
    pin: Box<PinAction>,
}

impl WeakVersion {
    pub fn new(
        revision: ObjectVersion,
        pin: impl Fn(
            &ObjectVersion,
            &mut dyn FnMut(Arc<dyn core::any::Any + Send + Sync>) -> bool,
        ) -> bool
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            revision,
            pin: Box::new(pin),
        }
    }

    pub fn retained_bytes(&self) -> usize {
        core::mem::size_of_val(self.pin.as_ref()) + self.revision.id.kind.capacity()
    }

    /// Providers perform a bounded residency/current-version check without waiting.
    pub fn try_with_pin(
        &self,
        mut accept: impl FnMut(Arc<dyn core::any::Any + Send + Sync>) -> bool,
    ) -> bool {
        (self.pin)(&self.revision, &mut accept)
    }
}

/// Runtime callback used by volatile stores to fault a cold object back in
/// through one of the Agent images that contains it.
pub type PageInHandler = Arc<dyn Fn(&ObjectId) -> Result<(), ObjectError> + Send + Sync>;

/// An RAII pin that keeps one immutable object version readable. Cloning the
/// handle extends the pin; dropping the final clone releases it.
#[derive(Clone)]
pub struct VersionHandle {
    revision: ObjectVersion,
    read: alloc::sync::Arc<dyn Fn() -> Result<ObjectRecord, ObjectError> + Send + Sync>,
    // Type-specific leases can retain resources reachable from this version.
    lease: Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>>,
}

impl core::fmt::Debug for VersionHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("VersionHandle")
            .field(&self.revision)
            .finish()
    }
}

impl PartialEq for VersionHandle {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

impl Eq for VersionHandle {}

impl VersionHandle {
    /// Construct a handle whose closure reads the retained immutable revision.
    /// Store implementations should capture their native version pin here.
    pub fn new(
        revision: ObjectVersion,
        read: impl Fn() -> Result<ObjectRecord, ObjectError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            revision,
            read: alloc::sync::Arc::new(read),
            lease: None,
        }
    }

    /// Tie additional resources to the lifetime of this version pin.
    pub fn with_lease(mut self, lease: alloc::sync::Arc<dyn core::any::Any + Send + Sync>) -> Self {
        self.lease = Some(match self.lease.take() {
            Some(previous) => Arc::new((previous, lease)),
            None => lease,
        });
        self
    }

    fn snapshot(record: ObjectRecord) -> Self {
        let revision = record.revision.clone();
        Self::new(revision, move || Ok(record.clone()))
    }

    pub fn revision(&self) -> &ObjectVersion {
        &self.revision
    }

    pub fn read(&self) -> Result<ObjectRecord, ObjectError> {
        (self.read)()
    }
}

/// Optional census for an in-memory object store. `bytes` counts retained
/// object payload buffers, reference buffers, row-key strings, history-vector
/// buffers, unique region-page payloads and content-block buffers; allocator
/// and index-node overhead is excluded.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StoreUsage {
    pub versions: usize,
    pub blocks: usize,
    /// Bytes held by content-addressed blocks, reported separately because
    /// blocks are shared and do not have a single owning object kind.
    pub block_bytes: usize,
    pub bytes: usize,
    pub by_kind: Vec<StoreKindUsage>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StoreKindUsage {
    pub kind: alloc::string::String,
    pub versions: usize,
    pub bytes: usize,
    /// Content block capacity reachable from versions of this kind. A shared
    /// block is attributed once, to the first referencing kind in object order.
    pub block_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    Created,
    Updated,
    Deleted,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectChange {
    pub revision: ObjectVersion,
    pub kind: ChangeKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectError {
    NotFound,
    UnknownType,
    AlreadyExists,
    InvalidData,
    Conflict,
    Exhausted,
    Storage,
    Unsupported,
    /// The allocator could not supply memory for this operation.
    OutOfMemory,
}

/// Platform scheduling for a shared storage submission. A notification can race
/// registration. A waiter checks the generation again before suspending.
pub trait CompletionWait: Send + Sync {
    /// Diagnose submission from a non-sleepable context before reserving a
    /// ticket. Wait diagnostics identify the caller that requests submission.
    #[cfg(debug_assertions)]
    #[track_caller]
    fn assert_can_wait(&self) {}
    fn wait(&self, generation: &core::sync::atomic::AtomicU64, observed: u64);
    /// A FIFO waiter can register for its own ticket. Schedulers with only a
    /// generation notification recheck the queue after each advancement.
    fn wait_turn(&self, generation: &core::sync::atomic::AtomicU64, observed: u64, _ticket: u64) {
        self.wait(generation, observed);
    }
    fn notify(&self);
    /// The counter was advanced before this call. A scheduler can wake only
    /// carriers that registered for the corresponding submission or FIFO.
    fn notify_generation(&self, _generation: &core::sync::atomic::AtomicU64) {
        self.notify();
    }
}

/// An owned source of immutable bytes. Every call borrows the same contents
/// for the lifetime of the owner, including when a store later evicts a revision.
pub trait ImmutableRegionBytes: Send + Sync {
    fn as_bytes(&self) -> &[u8];
    /// Immutable leading references shared by revisions of this body.
    fn reference_prefix(&self) -> &[Reference] { &[] }
}

pub trait ObjectStore: Send + Sync {
    /// Back readable immutable revisions on the paging medium. A repeated
    /// request reports the logical bytes already backed. A memory-only store
    /// can retain the revisions and return zero.
    fn park_versions(&self, _id: &ObjectId) -> Result<usize, ObjectError> {
        Ok(0)
    }

    /// Return a point-in-time census when the implementation can measure its
    /// resident object data. Persistent stores may leave this unsupported.
    fn store_usage(&self) -> Option<StoreUsage> {
        None
    }
    fn commit_probe(&self) -> Option<&dyn CommitProbe> {
        None
    }
    /// Within one mounted store, equal stamps guarantee unchanged latest revisions,
    /// including their availability. Providers without a stamp validate each ID.
    fn revision_epoch(&self) -> Option<u64> {
        None
    }
    /// Connect direct object reads to the runtime pager. Persistent providers
    /// and stores without cold placeholders may ignore this callback.
    fn set_page_in_handler(&self, _handler: PageInHandler) {}
    /// Load a pinned revision for a working set. Implementations may reuse an
    /// immutable value already verified or written under this version.
    fn read_for_paging(&self, revision: &ObjectVersion) -> Result<ObjectRecord, ObjectError> {
        self.read(&revision.id, Some(revision.version))
    }
    /// Select and load the current immutable revision on a cold page-in.
    fn read_latest_for_paging(&self, id: &ObjectId) -> Result<ObjectRecord, ObjectError> {
        self.read_for_paging(&ObjectVersion {
            id: id.clone(),
            version: self.latest_version(id)?,
        })
    }
    /// Read and retain one exact paging revision. Volatile stores should do
    /// both under the same lock so collection cannot remove its blocks between
    /// the read and the retain. The fallback supports stores without collection.
    fn read_for_paging_pinned(
        &self,
        revision: &ObjectVersion,
    ) -> Result<(ObjectRecord, VersionHandle), ObjectError> {
        let record = self.read_for_paging(revision)?;
        let pin = self.retain_version(&record.revision)?;
        Ok((record, pin))
    }
    /// Select, read, and retain the current immutable revision for page-in.
    fn read_latest_for_paging_pinned(
        &self,
        id: &ObjectId,
    ) -> Result<(ObjectRecord, VersionHandle), ObjectError> {
        let revision = ObjectVersion {
            id: id.clone(),
            version: self.latest_version(id)?,
        };
        self.read_for_paging_pinned(&revision)
    }
    /// Visit the data of the selected current revision and retain that same revision.
    /// A successful read calls the visitor exactly once, outside store locks.
    fn visit_latest_for_paging_pinned(
        &self,
        id: &ObjectId,
        visit: &mut dyn FnMut(&ObjectData) -> Result<(), ObjectError>,
    ) -> Result<VersionHandle, ObjectError> {
        let (record, pin) = self.read_latest_for_paging_pinned(id)?;
        visit(&record.data)?;
        Ok(pin)
    }
    /// Read current revisions in the requested order. An implementation may issue
    /// independent disk reads together. A failed batch publishes no partial result.
    fn read_paging_batch(&self, ids: &[ObjectId]) -> Result<Vec<ObjectRecord>, ObjectError> {
        ids.iter()
            .map(|id| self.read_latest_for_paging(id))
            .collect()
    }
    /// Keep exact agent/context revisions readable while a resident pager image
    /// refers to them. Stores without native pins may snapshot the image.
    fn pin_paging_image(&self, image: &AgentImage) -> Result<AgentImage, ObjectError> {
        Ok(image.clone())
    }
    /// Detach reclaimable blocks before persisting an image to swap.
    fn prepare_page_out_image(&self, image: &AgentImage) -> Result<AgentImage, ObjectError> {
        Ok(image.clone())
    }
    /// Replace resident agent/context payloads with cold placeholders.
    fn page_out_image(&self, _image: &AgentImage) -> Result<(), ObjectError> {
        Ok(())
    }
    /// Restore placeholder payloads and blocks before installing a swapped image.
    fn restore_page_in_image(&self, _image: &AgentImage) -> Result<(), ObjectError> {
        Ok(())
    }
    /// Capture both resident revisions for this owner. Stores can revoke either
    /// row before a revision or paging transition without invalidating other images.
    fn paging_generation(&self, _image: &AgentImage) -> Option<ImageGeneration> {
        None
    }
    /// Read both current revisions entirely from verified resident data.
    /// The resolver only inspects the supplied row. A miss falls back to I/O.
    fn cached_paging_image(
        &self,
        _owner: &ObjectId,
        _context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<AgentImage> {
        None
    }
    /// A byte-addressable provider can persist a large body as immutable pages.
    #[cfg_attr(debug_assertions, track_caller)]
    fn write_region(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.write(id, data)
    }
    /// Write a normal region revision backed by an immutable owner. A store
    /// may retain the owner until eviction. The swap record must contain the
    /// actual bytes followed by the complete reference list so it can outlive
    /// that owner. The list consists of the owner's prefix and the given suffix.
    fn write_immutable_region(
        &self,
        id: &ObjectId,
        source: Arc<dyn ImmutableRegionBytes>,
        references: Vec<Reference>,
    ) -> Result<Version, ObjectError> {
        let mut data = ObjectData::try_copy(source.as_bytes(), source.reference_prefix())?;
        if data.references.is_empty() {
            data.references = references;
        } else {
            data.references.try_reserve_exact(references.len()).map_err(|_| ObjectError::OutOfMemory)?;
            data.references.extend(references);
        }
        self.write_region(id, data)
    }
    /// Publish an immutable revision when its provider also retains the same
    /// ownership links. Stores that take a private copy keep their usual format.
    fn write_immutable_region_shared(
        &self,
        id: &ObjectId,
        source: Arc<dyn ImmutableRegionBytes>,
        references: Arc<Vec<Reference>>,
    ) -> Result<Version, ObjectError> {
        let references = match Arc::try_unwrap(references) {
            Ok(owned) => owned,
            Err(shared) => ObjectData::try_copy_references(&shared)?,
        };
        self.write_immutable_region(id, source, references)
    }
    /// Inspect an exact region revision. Direct bytes have no source. A
    /// descriptor contains one ordinary reference and an eight-byte version.
    /// Unsupported providers leave descriptor decoding to the caller.
    fn region_source(&self, _revision: &ObjectVersion) -> Result<Option<ObjectVersion>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn read_pages(&self, _revision: &ObjectVersion) -> Result<PageRecord, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Stage one version from frozen pages. The source identifies reusable
    /// pages, possibly from a different object in a trial environment.
    #[cfg_attr(debug_assertions, track_caller)]
    fn replace_pages(
        &self,
        _target: &ObjectVersion,
        _source: &ObjectVersion,
        _data: &PageRecord,
    ) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Stage frozen replacements at strictly increasing page indices. Unlisted
    /// pages retain the bytes of the source revision. Providers without a page
    /// digest index can consume the complete materialized view.
    #[cfg_attr(debug_assertions, track_caller)]
    fn replace_dirty_pages(
        &self,
        target: &ObjectVersion,
        source: &ObjectVersion,
        data: &PageRecord,
        _dirty: &[usize],
    ) -> Result<Version, ObjectError> {
        self.replace_pages(target, source, data)
    }
    /// Append all replacements or none. The caller confirms this prefix once.
    fn replace_page_group(&self, updates: &[PageReplacement<'_>]) -> Result<(), ObjectError> {
        match updates {
            [] => Ok(()),
            [u] => self
                .replace_dirty_pages(u.target, u.source, u.data, u.dirty)
                .map(|_| ()),
            _ => Err(ObjectError::Unsupported),
        }
    }
    /// Atomically tombstone a group of live IDs.
    #[cfg_attr(debug_assertions, track_caller)]
    fn delete_many(&self, ids: &[ObjectId]) -> Result<(), ObjectError> {
        match ids {
            [] => Ok(()),
            [id] => self.delete(id),
            _ => Err(ObjectError::Unsupported),
        }
    }
    fn atomic_writes(&self) -> Option<&dyn AtomicWrites> {
        None
    }
    #[cfg_attr(debug_assertions, track_caller)]
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError>;
    /// Store a version that owns immutable blocks. Stores with reclamation
    /// support keep these roots alive with the version, including while pinned.
    fn write_with_reclaimable_blocks(
        &self,
        id: &ObjectId,
        data: ObjectData,
        _roots: &[ContentHash],
    ) -> Result<Version, ObjectError> {
        self.write(id, data)
    }
    /// Atomically derive new bytes from the latest revision while retaining its
    /// object references and content-block roots. The callback must be bounded
    /// and must not re-enter the store. An unsupported store or a callback
    /// returning `None` leaves the revision unchanged and permits a normal write.
    fn try_revise_bytes(
        &self,
        _id: &ObjectId,
        _revise: &mut dyn FnMut(&ObjectData) -> Result<Option<Vec<u8>>, ObjectError>,
    ) -> Result<Option<Version>, ObjectError> {
        Ok(None)
    }
    /// Return the immutable content-block roots recorded for one exact
    /// revision. Stores without block reclamation can return an empty list.
    fn reclaimable_blocks(
        &self,
        _revision: &ObjectVersion,
    ) -> Result<Vec<ContentHash>, ObjectError> {
        Ok(Vec::new())
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError>;
    /// Length of the exact stored body, without requiring a private copy of it.
    fn revision_byte_len(&self, revision: &ObjectVersion) -> Result<usize, ObjectError> {
        Ok(self.read(&revision.id, Some(revision.version))?.data.bytes.len())
    }
    /// Pin one exact immutable version. The default keeps a point-in-time
    /// snapshot; stores with native version rows may override it to pin their row.
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let record = self.read(&revision.id, Some(revision.version))?;
        if &record.revision != revision {
            return Err(ObjectError::NotFound);
        }
        Ok(VersionHandle::snapshot(record))
    }
    fn latest_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        Ok(self.read(id, None)?.revision.version)
    }
    /// Check creation eligibility. The subsequent write still has to handle conflicts.
    fn ensure_absent(&self, id: &ObjectId) -> Result<(), ObjectError> {
        match self.latest_version(id) {
            Err(ObjectError::NotFound) => Ok(()),
            Ok(_) => Err(ObjectError::AlreadyExists),
            Err(error) => Err(error),
        }
    }
    #[cfg_attr(debug_assertions, track_caller)]
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError>;
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError>;
    #[cfg_attr(debug_assertions, track_caller)]
    fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError>;
    /// Store a permanent content block, taking ownership of an existing buffer.
    fn put_owned_block(&self, bytes: Vec<u8>) -> Result<ContentHash, ObjectError> {
        self.put_block(&bytes)
    }
    /// Mark a content block as managed by version roots and eligible for GC.
    fn put_reclaimable_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> {
        self.put_block(bytes)
    }
    /// Insert a reclaimable block and keep it out of collection until the
    /// returned lease is dropped. Stores with tracing GC should make the
    /// insertion and pin atomic with respect to collection.
    fn put_reclaimable_block_pinned(
        &self,
        bytes: &[u8],
    ) -> Result<(ContentHash, Arc<dyn core::any::Any + Send + Sync>), ObjectError> {
        Ok((self.put_reclaimable_block(bytes)?, Arc::new(())))
    }
    /// Declare a logical owner of a known content block. Only a newly submitted
    /// body or a current manifest may establish such ownership. Dropping the last
    /// owner immediately closes public admission, independently of physical GC.
    /// A retained historical version keeps bytes readable without declaring an owner.
    fn activate_block_root(
        self: Arc<Self>,
        _hash: ContentHash,
    ) -> Result<Arc<dyn core::any::Any + Send + Sync>, ObjectError>
    where
        Self: 'static,
    {
        Err(ObjectError::Unsupported)
    }
    /// Pin bytes for an operation admitted by a current logical owner. This pin
    /// survives concurrent release through publication, but does not admit any
    /// subsequent lookup. An unknown or expired hash returns NotFound. With an
    /// unsupported store a caller must prove ownership from its own live roots.
    fn pin_active_block(
        &self,
        _hash: ContentHash,
    ) -> Result<Arc<dyn core::any::Any + Send + Sync>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn linked_blocks(&self) -> Option<&dyn LinkedBlocks> {
        None
    }
    /// Reclaim managed blocks that are not reachable from live object versions.
    fn collect_reclaimable_blocks(&self) {}
    /// Service block releases after a retained version handle drops its store
    /// pin. Stores that track last-pin releases can limit work to those notices.
    fn collect_after_version_release(&self) {
        self.collect_reclaimable_blocks();
    }
    /// Service last-pin notices on an idle carrier. Return the number of
    /// consumed notices. A call has bounded work and can leave a backlog.
    fn sweep_pin_releases(&self) -> usize {
        0
    }
    /// Collect after releasing pager pins. Count block allocations from this image
    /// that this call actually removed.
    fn collect_evicted_blocks(&self, _image: &AgentImage) -> usize {
        self.collect_reclaimable_blocks();
        0
    }
    /// Query resident payload size without allocating, faulting in data, or
    /// re-entering component callbacks. An extent alone has zero resident bytes.
    /// None means this provider does not expose residency evidence.
    fn resident_block_bytes(&self, _hash: ContentHash) -> Option<usize> { None }
    /// Resolve a shared immutable allocation, paging it in if necessary.
    fn shared_block(&self, _hash: ContentHash) -> Result<Arc<ResidentBlock>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError>;
    /// Remember the immutable head of an evicted working set for read-ahead.
    /// This optional hint performs no device I/O and pins no data or revision.
    fn note_paging_block(&self, _hash: ContentHash) {}
    /// Fetch an immutable context head during page-in. Stores can keep its
    /// access history independent of reads of the dialogue bodies.
    fn get_paging_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> {
        self.get_block(hash)
    }
    /// Bytes occupied on the mounted volume, including headers and historical records.
    fn allocated_bytes(&self) -> Option<u64> {
        None
    }
}

/// Volatile allocation table for working images evicted to a block device.
/// Implementations keep allocation metadata in RAM; no format, replay, or
/// durability barrier is part of this interface.
pub trait SwapStore: Send + Sync {
    fn write_image(&self, image: &AgentImage) -> Result<usize, ObjectError> {
        self.write_images(&[image])?.into_iter().next().ok_or(ObjectError::Storage)
    }
    /// Submit a batch and return the stored byte count for each image in order.
    fn write_images(&self, images: &[&AgentImage]) -> Result<Vec<usize>, ObjectError>;
    fn read_image(&self, owner: &ObjectId) -> Result<Option<AgentImage>, ObjectError>;
    fn remove_image(&self, owner: &ObjectId) -> Result<(), ObjectError>;
    fn used_bytes(&self) -> usize;
}

/// The manager allocates the ID before delegating creation to its type.
pub trait TypeProvider: Send + Sync {
    /// Prepare a weak pin on the current revision, where the provider supports it.
    fn weak_version(&self, _revision: &ObjectVersion) -> Option<WeakVersion> {
        None
    }

    /// Independent providers may mutate distinct IDs concurrently. A provider
    /// that validates a type-wide invariant keeps exclusive admission to its type.
    fn independent_mutations(&self) -> bool {
        false
    }
    /// This provider commits and reports its own lifecycle through the shared change sink.
    fn reports_changes(&self) -> bool {
        false
    }
    /// Opt in only when arbitrary replacement bytes are valid for this
    /// target and source. A materialized COW descriptor loses its source link.
    fn byte_backing(
        &self,
        _target: &ObjectVersion,
        _source: &ObjectVersion,
    ) -> Option<ByteBacking<'_>> {
        None
    }
    /// Read sealed pages of an exact revision. A typed provider can expose
    /// immutable file contents here while keeping replacement leases disabled.
    fn read_only_pages(&self, revision: &ObjectVersion) -> Result<RegionPages, ObjectError> {
        self.byte_backing(revision, revision)
            .ok_or(ObjectError::Unsupported)?
            .read_pages(revision)
            .map(|record| record.pages)
    }
    fn kind(&self) -> &str;
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError>;
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError>;
    /// Current provider head. Indexed providers can answer without reading the record.
    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.read(id, None).map(|record| record.revision.version)
    }
    /// Pin an exact version while the caller keeps the returned handle.
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let record = self.read(&revision.id, Some(revision.version))?;
        if &record.revision != revision {
            return Err(ObjectError::NotFound);
        }
        Ok(VersionHandle::snapshot(record))
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError>;
    /// Replace only the links following this revision's immutable reference
    /// prefix. Providers validate the new suffix with the same rules as a full write.
    fn replace_reference_suffix(
        &self, _id: &ObjectId, _expected: Version, _references: Vec<Reference>,
    ) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError>;
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError>;
}

/// Weak evidence of one particular writable acquisition. Observing it never pins the lease.
#[derive(Clone, Default)]
pub struct BorrowWatch(alloc::sync::Weak<()>);

impl BorrowWatch {
    pub fn new(lease: &Arc<()>) -> Self {
        Self(Arc::downgrade(lease))
    }
    pub fn released(&self) -> bool {
        self.0.strong_count() == 0
    }
}

pub trait Objects: Send + Sync {
    /// Prepare a weak pin on the current revision, where the provider supports it.
    fn weak_version(&self, _revision: &ObjectVersion) -> Option<WeakVersion> {
        None
    }

    /// Atomically publish the frozen dirty pages for all leases from this manager.
    /// A successful return makes the complete group visible.
    fn commit_page_leases(&self, writes: &mut [LeaseWrite<'_>]) -> Result<(), ObjectError>
    where
        Self: 'static,
    {
        match writes {
            [] => Ok(()),
            [w] => w.lease.commit(w.pages).map(|_| ()),
            _ => Err(ObjectError::Unsupported),
        }
    }
    /// Read the current bytes of an active cohort without publishing a version.
    /// False means that the normal committed backing supplies the read.
    fn read_active_region(
        &self,
        _object: &ObjectId,
        _offset: usize,
        _dst: &mut [u8],
    ) -> Result<bool, ObjectError> {
        Ok(false)
    }

    /// Join the live, word-atomic backing of effective writable regions for one step.
    /// The caller supplies current pins in operand order. Versioned reads remain frozen.
    fn begin_atomic_pages(
        self: Arc<Self>,
        _pins: &[BytePin],
        _holder: Option<&ObjectId>,
    ) -> Result<AtomicPageAdmission, ObjectError>
    where
        Self: 'static,
    {
        Err(ObjectError::Unsupported)
    }

    /// Acquire a shared read or exclusive write lease on behalf of an activity.
    fn borrow_pages_for(
        self: Arc<Self>,
        _pin: &BytePin,
        _holder: &ObjectId,
    ) -> Result<Box<dyn RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        Err(ObjectError::Unsupported)
    }
    /// Reuse a frame's credential when its holder and complete read pin still
    /// match. A miss uses ordinary admission and may issue a new credential.
    /// Writers retain their existing arbitration and publication semantics.
    fn borrow_pages_retained(
        self: Arc<Self>,
        pin: &BytePin,
        holder: &ObjectId,
        cache: &mut Option<Box<dyn RegionReadCredential>>,
    ) -> Result<Box<dyn RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        if let Some(old) = cache.take() {
            old.revoke();
        }
        self.borrow_pages_for(pin, holder)
    }

    /// Reserve a FIFO place after a conflict. The callback may run before this
    /// returns. Retry with borrow_pages_for using the same holder and access mode.
    /// Cancel the reservation if the activity abandons its attempt.
    fn wait_for_pages(
        &self,
        _pin: &BytePin,
        _holder: &ObjectId,
        _wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn cancel_page_wait(&self, _object: &ObjectId, _holder: &ObjectId) {}

    /// Activity currently holding the writable page lease, if one was supplied.
    fn borrow_holder(&self, object: &ObjectId) -> Option<ObjectId> {
        self.watch_borrow(object).map(|(holder, _)| holder)
    }
    fn watch_borrow(&self, _object: &ObjectId) -> Option<(ObjectId, BorrowWatch)> {
        None
    }
    /// Read the immutable page table of a specific region revision.
    fn region_pages(&self, _revision: &ObjectVersion) -> Result<RegionPages, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Hold the current target until release, using the immutable source
    /// already resolved by the environment for an unmaterialized trial region.
    fn borrow_pages(self: Arc<Self>, _pin: &BytePin) -> Result<Box<dyn RegionLease>, ObjectError>
    where
        Self: 'static,
    {
        Err(ObjectError::Unsupported)
    }
    /// Changes already covered by a later notification for the same object.
    fn superseded_notifications(&self) -> u64 { 0 }
    /// Run a sequence of mutations whose change notifications may be grouped.
    fn batch_changes(&self, run: &mut dyn FnMut()) {
        run();
    }
    /// Publish the changes in this notification group in mutation order. The
    /// native service closes nested groups independently on the current carrier.
    fn try_batch_changes(&self, run: &mut dyn FnMut()) -> Result<(), ObjectError> {
        self.batch_changes(run);
        Ok(())
    }
    /// Instrumented executors mark exactly the buffers written, including same-value stores.
    fn with_bytes_tracked(
        &self,
        _pins: &[BytePin],
        _run: &mut dyn FnMut(&mut [&mut [u8]], &mut [bool]),
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Exclusive target revisions, strictly increasing by ID. The callback
    /// runs once outside registry locks. On failure no new bytes are published.
    fn with_bytes(
        &self,
        _pins: &[BytePin],
        _run: &mut dyn FnMut(&mut [&mut [u8]]),
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn register(&self, provider: Box<dyn TypeProvider>) -> Result<(), ObjectError>;
    fn create(&self, kind: &str, data: ObjectData) -> Result<ObjectVersion, ObjectError>;
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError>;
    /// Query the published head using the same visibility as a current read.
    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.read(id, None).map(|record| record.revision.version)
    }
    /// Pin an exact revision for long-lived users such as activities and snapshots.
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let record = self.read(&revision.id, Some(revision.version))?;
        if &record.revision != revision {
            return Err(ObjectError::NotFound);
        }
        Ok(VersionHandle::snapshot(record))
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError>;
    /// Compare and replace inside the same registry admission as ordinary
    /// updates. Implementations without that primitive leave the object intact.
    fn update_if_version(
        &self,
        _id: &ObjectId,
        _expected: Version,
        _data: ObjectData,
    ) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Apply a provider-supported suffix replacement with ordinary mutation
    /// admission, version comparison, and change notification.
    fn replace_reference_suffix(
        &self, _id: &ObjectId, _expected: Version, _references: Vec<Reference>,
    ) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError>;
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError>;
}

/// Logical charges are per Agent. Shared resident bytes are a host-wide count.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AgentResourceUsage {
    pub logical_bytes: usize,
    pub shared_resident_bytes: usize,
    pub unknown_resident_blocks: usize,
}

pub type ResourceCounter = Arc<dyn Fn(&ObjectId) -> AgentResourceUsage + Send + Sync>;

/// Ownership of component resources that live across activities of the same Agent.
pub trait AgentResourceOwners: Send + Sync {
    /// Install at assembly time. Successful deletion invokes each callback once,
    /// in registration order, outside Agent and object-manager critical sections.
    fn on_retirement(&self, release: Arc<dyn Fn(&ObjectId) + Send + Sync>);

    /// Register a read-only accounting callback at assembly time. Queries
    /// snapshot the registered counters and call them outside the registry lock.
    fn register_resource_counter(&self, _counter: ResourceCounter) {}

    /// Check after installing a new resource. If deletion won the race, remove
    /// the resource immediately. Otherwise the registered callback will see it.
    fn is_live(&self, agent: &ObjectId) -> bool;
}

/// Timing of a staged publication group, followed by its successfully published
/// object revisions in commit order. CPU numbers and timestamps come from the
/// same clock as the underlying publication.
pub trait ChangeGroupObserver: Send + Sync {
    fn group(&self, id: u64, start_ns: u64, end_ns: u64, start_cpu: u32, end_cpu: u32);
    fn published(&self, group: u64, order: usize, object: &ObjectId, at_ns: u64);
    fn finished(&self, group: u64, objects: &[ObjectId]);
}

pub trait ChangeSink: Send + Sync {
    fn staged(&self) -> Option<&dyn StagedChanges> {
        None
    }
    fn changed(&self, change: ObjectChange);
    fn changed_with_related(&self, change: ObjectChange, _related: Vec<ObjectId>) {
        self.changed(change);
    }
    /// Defer reentrant listeners while a provider is inside an object registry mutation.
    fn begin_batch(&self) {}
    fn end_batch(&self) {}
}

pub type ChangeNotices<'a> = Vec<Box<dyn FnOnce() + 'a>>;

/// A provider reserves its position while it still owns the object. Publication
/// and recipient callbacks both happen after the provider releases its locks.
pub enum ReservedChange<'a> {
    AfterUnlock(ObjectChange),
    Grouped,
    Publish(Box<dyn FnOnce(&mut ChangeNotices<'a>) + 'a>),
}

/// Stage changes after provider locks are released. An explicit batch keeps them
/// ordered and defers publication until that group ends.
pub trait StagedChanges: Send + Sync {
    fn reserve(&self, change: ObjectChange) -> ReservedChange<'_> {
        ReservedChange::AfterUnlock(change)
    }
    fn superseded_notifications(&self) -> u64 { 0 }
    fn stage(&self, change: ObjectChange, related: Vec<ObjectId>);
    fn begin_group(&self);
    #[cfg_attr(debug_assertions, track_caller)]
    fn end_group(&self) -> Result<(), ObjectError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BytePin {
    pub target: ObjectVersion,
    pub source: ObjectVersion,
    pub write: bool,
}

/// Replace previously admitted in-memory byte objects. The registry excludes
/// concurrent mutation and checks version arithmetic before admission.
pub trait VolatileBytes: Send + Sync {
    fn latest_version(&self, _id: &ObjectId) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn read_pages(&self, _revision: &ObjectVersion) -> Result<PageRecord, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn publish_pages(
        &self,
        _target: &ObjectVersion,
        _data: &PageRecord,
    ) -> Result<Version, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Prepare an infallible page installation while the manager holds the target's
    /// operation turn. Dropping the action before invocation leaves the head intact.
    fn prepare_page_install(
        &self,
        _target: &ObjectVersion,
        _data: &PageRecord,
    ) -> Result<Box<dyn FnOnce() + '_>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Reserve the volatile installation before committing any stored members
    /// of the same group. Legacy writers accept already-admitted byte objects.
    fn prepare_byte_install(
        &self,
        target: &ObjectVersion,
        data: ObjectData,
    ) -> Result<Box<dyn FnOnce() + '_>, ObjectError> {
        let target = ObjectVersion { id: target.id.try_clone()?, version: target.version };
        let install = Box::try_new(move || self.publish_bytes(&target, data))
            .map_err(|_| ObjectError::OutOfMemory)?;
        Ok(install)
    }
    fn publish_bytes(&self, target: &ObjectVersion, data: ObjectData);
}

pub enum ByteBacking<'a> {
    Volatile(&'a dyn VolatileBytes),
    Stored(Arc<dyn ObjectStore>),
}

impl ByteBacking<'_> {
    pub fn read_pages(&self, revision: &ObjectVersion) -> Result<PageRecord, ObjectError> {
        match self {
            Self::Volatile(memory) => memory.read_pages(revision),
            Self::Stored(store) => store.read_pages(revision),
        }
    }
}

/// Each batch becomes visible as a whole in the volatile store.
pub trait AtomicWrites: Send + Sync {
    fn replace_many(&self, updates: Vec<(ObjectVersion, ObjectData)>) -> Result<(), ObjectError>;
}

#[derive(Clone)]
pub struct ImageGeneration {
    agent: Arc<core::sync::atomic::AtomicBool>,
    context: Arc<core::sync::atomic::AtomicBool>,
}

impl ImageGeneration {
    /// Each flag starts true and may only transition to false.
    pub fn new(
        agent: Arc<core::sync::atomic::AtomicBool>,
        context: Arc<core::sync::atomic::AtomicBool>,
    ) -> Self {
        Self { agent, context }
    }

    pub fn is_current(&self) -> bool {
        self.agent.load(core::sync::atomic::Ordering::Acquire)
            && self.context.load(core::sync::atomic::Ordering::Acquire)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct AgentImageRecords {
    pub agent: ObjectRecord,
    pub context: ObjectRecord,
    /// Reclaimable content blocks carried with a swapped image.
    pub blocks: Vec<(ContentHash, Vec<u8>)>,
}

/// Immutable rows shared by the resident cache and its current readers.
pub struct AgentImage {
    records: Arc<AgentImageRecords>,
    // All views of these immutable revisions retain the same native handles.
    leases: Option<Arc<[VersionHandle]>>,
    on_release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl AgentImage {
    pub fn new(agent: ObjectRecord, context: ObjectRecord) -> Self {
        Self {
            records: Arc::new(AgentImageRecords {
                agent,
                context,
                blocks: Vec::new(),
            }),
            leases: None,
            on_release: None,
        }
    }

    /// Attach native object-version pins to a resident pager image.
    pub fn with_version_leases(&self, leases: Vec<VersionHandle>) -> Self {
        Self {
            records: self.records.clone(),
            leases: (!leases.is_empty()).then(|| Arc::from(leases)),
            on_release: None,
        }
    }

    /// Make a detached swap image carrying its reclaimable blocks.
    pub fn with_blocks(&self, blocks: Vec<(ContentHash, Vec<u8>)>) -> Self {
        Self {
            records: Arc::new(AgentImageRecords {
                agent: self.agent.clone(),
                context: self.context.clone(),
                blocks,
            }),
            leases: None,
            on_release: None,
        }
    }

    /// The pager hands out one Arc to this view. Its last reader releases the pin.
    pub fn pinned(&self, on_release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            records: self.records.clone(),
            leases: self.leases.clone(),
            on_release: Some(Box::new(on_release)),
        }
    }
}

impl core::ops::Deref for AgentImage {
    type Target = AgentImageRecords;
    fn deref(&self) -> &Self::Target {
        &self.records
    }
}

// Cloning the value takes an independent snapshot. Cloning its Arc keeps the pin.
impl Clone for AgentImage {
    fn clone(&self) -> Self {
        Self {
            records: self.records.clone(),
            leases: self.leases.clone(),
            on_release: None,
        }
    }
}

impl core::fmt::Debug for AgentImage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.records.fmt(f)
    }
}

impl PartialEq for AgentImage {
    fn eq(&self, other: &Self) -> bool {
        self.records == other.records
    }
}
impl Eq for AgentImage {}

impl Drop for AgentImage {
    fn drop(&mut self) {
        if let Some(release) = self.on_release.take() {
            release();
        }
    }
}

/// Cumulative working-image cache operations and their measured durations.
#[derive(Clone, Copy, Default)]
pub struct PagingTotals {
    pub loads: u64,
    pub load_ns: u64,
    pub evictions: u64,
    pub eviction_ns: u64,
    pub hits: u64,
}

/// Agent-level image policy. The runtime accounts for active turns and keeps
/// the selected context revision pinned until the last image handle is dropped.
pub trait AgentWorkingSet: Send + Sync {
    /// Context selected by this Agent's current description.
    fn context(&self, owner: &ObjectId) -> Result<ObjectId, String>;
    /// Whether the Agent currently has zero active turns.
    fn idle(&self, owner: &ObjectId) -> bool;
    /// Acquire the current image, paging it in on demand.
    fn image(&self, owner: &ObjectId) -> Result<Arc<AgentImage>, String>;
    /// Evict an idle Agent. A concurrent activation or an already cold Agent may yield None.
    fn hibernate(&self, owner: &ObjectId) -> Result<Option<Eviction>, String>;
    /// Reclaim oldest idle images first. A byte target permits reclaiming younger unpinned images.
    fn reclaim(&self, idle_ns: u64, bytes_needed: usize) -> Result<Vec<Eviction>, String>;
}

pub struct Eviction {
    pub agent: ObjectId,
    pub bytes: usize,
    pub duration_ns: u64,
}

pub trait AgentPaging: Send + Sync {
    /// Park an idle identity even when it has never acquired a working image.
    fn park_identity(&self, _agent: &ObjectId) -> Result<usize, ObjectError> {
        Ok(0)
    }

    /// Visit the current resident image under one try-lock. The callback must
    /// finish without blocking. A cold or invalidated row is left for page-in.
    fn try_with_resident(
        &self,
        _owner: &ObjectId,
        _visit: &mut dyn FnMut(&AgentImage) -> bool,
    ) -> bool {
        false
    }

    /// After an image conflict, register once for this activity if replacement is
    /// still waiting for a reader. False means the caller can resume immediately.
    /// A queued callback runs once, in registration order, outside the pager lock.
    fn wait_for_image(
        &self,
        _agent: &ObjectId,
        _activity: &ObjectId,
        _wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<bool, ObjectError> {
        Err(ObjectError::Unsupported)
    }

    /// Optional guest-clock spans shared with the object media and runtime.
    fn paging_probe(&self) -> Option<&dyn CommitProbe> {
        None
    }

    /// Borrow a current resident working image without loading either row.
    /// A miss leaves page-in and any pending cold read to the caller.
    fn resident_image(
        &self,
        _owner: &ObjectId,
        _cpu: u32,
        _context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<Arc<AgentImage>> {
        None
    }

    /// Install an image directly when delivery finds both current rows in
    /// memory. A miss leaves the owner eligible for normal batched page-in.
    fn page_in_cached(
        &self,
        owner: &ObjectId,
        cpu: u32,
        context: &dyn Fn(&ObjectData) -> Result<&ObjectId, ObjectError>,
    ) -> Option<Arc<AgentImage>> {
        self.resident_image(owner, cpu, context)
    }

    /// Resolve the current context from the same Agent revision that enters
    /// the working set. A resolver must only inspect the supplied data.
    fn page_in_resolved(
        &self,
        _agent: &ObjectId,
        _cpu: u32,
        _context: &dyn Fn(&ObjectData) -> Result<ObjectId, ObjectError>,
    ) -> Result<Arc<AgentImage>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Prepare several cold owners together. Supply each installed image immediately
    /// to the host so it can account, or retire, even a partially successful batch.
    fn page_in_batch(
        &self,
        owners: &[ObjectId],
        cpu: u32,
        resolve: &dyn Fn(&ObjectData) -> Result<ObjectId, ObjectError>,
        installed: &mut dyn FnMut(&ObjectId, Arc<AgentImage>),
    ) -> Result<(), ObjectError> {
        for owner in owners {
            installed(owner, self.page_in_resolved(owner, cpu, resolve)?);
        }
        Ok(())
    }
    fn page_in(
        &self,
        agent: &ObjectId,
        context: &ObjectId,
        cpu: u32,
    ) -> Result<Arc<AgentImage>, ObjectError>;
    fn page_out(&self, agent: &ObjectId, cpu: u32) -> Result<(), ObjectError>;
    /// Drop the last working image and its optional read-ahead state after deletion.
    fn discard(&self, agent: &ObjectId, cpu: u32) -> Result<(), ObjectError> {
        self.page_out(agent, cpu)
    }
    /// Evict and report the resident bytes released by this operation.
    fn page_out_bytes(&self, agent: &ObjectId, cpu: u32) -> Result<usize, ObjectError> {
        let bytes = self.resident_bytes(agent);
        self.page_out(agent, cpu)?;
        Ok(bytes)
    }
    /// Page out one bounded group. Results correspond to the input owners.
    /// Implementations with a swap store should coalesce writes within the group.
    fn page_out_batch(&self, agents: &[ObjectId], cpu: u32) -> Vec<Result<usize, ObjectError>> {
        agents
            .iter()
            .map(|agent| self.page_out_bytes(agent, cpu))
            .collect()
    }
    fn resident_bytes(&self, agent: &ObjectId) -> usize;
    /// Owner-specific restore metadata remaining after releasing a working image.
    fn cold_metadata_bytes(&self, _agent: &ObjectId) -> usize {
        0
    }
    /// Aggregate cache counters when the installed pager records them.
    fn paging_totals(&self) -> Option<PagingTotals> {
        None
    }
    /// Total resident Agent images for cache pressure decisions.
    fn total_resident_bytes(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod version_handle_tests {
    use super::*;

    #[test]
    fn independent_image_views_share_and_retain_the_native_version_handles() {
        let revision = ObjectVersion {
            id: ObjectId {
                kind: "context".into(),
                random: 7,
            },
            version: 3,
        };
        let record = ObjectRecord {
            revision: revision.clone(),
            data: ObjectData {
                bytes: Vec::new(),
                references: Vec::new(),
            },
        };
        let backing = Arc::new(());
        let handle = VersionHandle::new(revision, || Err(ObjectError::InvalidData))
            .with_lease(backing.clone());
        let image =
            AgentImage::new(record.clone(), record).with_version_leases(alloc::vec![handle]);
        let views: Vec<_> = (0..256).map(|_| image.pinned(|| {})).collect();
        let last = views[0].clone();
        assert_eq!(Arc::strong_count(&backing), 2);
        drop(image);
        drop(views);
        assert_eq!(Arc::strong_count(&backing), 2);
        drop(last);
        assert_eq!(Arc::strong_count(&backing), 1);
    }

    #[test]
    fn added_leases_live_through_the_last_handle_clone() {
        let revision = ObjectVersion {
            id: ObjectId {
                kind: "row".into(),
                random: 7,
            },
            version: 3,
        };
        let first = Arc::new(());
        let second = Arc::new(());
        let handle = VersionHandle::new(revision.clone(), || Err(ObjectError::InvalidData))
            .with_lease(first.clone());
        let old = handle.clone();
        let retained = handle.with_lease(second.clone());
        let last = retained.clone();
        drop(old);
        drop(retained);
        assert_eq!(last.revision(), &revision);
        assert_eq!(last.read(), Err(ObjectError::InvalidData));
        assert_eq!(
            (Arc::strong_count(&first), Arc::strong_count(&second)),
            (2, 2)
        );
        drop(last);
        assert_eq!(
            (Arc::strong_count(&first), Arc::strong_count(&second)),
            (1, 1)
        );
    }
}
