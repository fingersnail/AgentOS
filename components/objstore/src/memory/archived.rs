//! Record backing for idle identities and durable subscription revisions. The
//! store lock covers selecting and installing revisions, never block-device I/O.
use super::*;
use crate::{
    SwapBlock,
    swap_area::{decode_data, encode_bytes},
};

#[derive(Clone)]
pub(super) struct ParkedRecord {
    backing: Arc<dyn SwapBlock>,
    pub(super) bytes: usize,
}

impl ParkedRecord {
    pub(super) fn same_extent(&self, other: &Self) -> bool {
        self.bytes == other.bytes && Arc::ptr_eq(&self.backing, &other.backing)
    }
}

// One small decoded description shared by identical cold records. It is never
// installed as a version pin and never keeps any extent alive after deletion.
pub(super) struct RecentIdentity {
    hash: ContentHash,
    backing: Weak<dyn SwapBlock>,
    decoded: Option<VerifiedIdentity>,
}

struct VerifiedIdentity {
    data: Arc<SharedData>,
    preview: Arc<MemoryVersion>,
}

impl VerifiedIdentity {
    fn new(data: ObjectData) -> Self {
        let data = Arc::new(SharedData::new(data));
        let preview = Arc::new(MemoryVersion {
            retirement: Default::default(),
            payload: MemoryPayload::SharedBytes(data.clone()),
            reclaimable_blocks: Vec::new(),
        });
        Self { data, preview }
    }
}

impl RecentIdentity {
    fn matches(&self, record: &ParkedRecord) -> bool {
        // The weak handle keeps the allocation address reserved.
        core::ptr::addr_eq(self.backing.as_ptr(), Arc::as_ptr(&record.backing))
    }

    pub(super) fn cached(&self, record: &ParkedRecord) -> Option<Arc<MemoryVersion>> {
        if self.matches(record) {
            self.decoded.as_ref().map(|d| d.preview.clone())
        } else {
            None
        }
    }
}

pub(super) enum RowFault {
    Image(Option<Version>, bool),
    Record(Version, ParkedRecord),
}

impl<L: Locked<MemoryState> + Send + Sync> MemoryStore<L> {
    pub(super) fn resolve_row_fault(
        &self,
        id: &ObjectId,
        fault: RowFault,
    ) -> Result<(), ObjectError> {
        match fault {
            RowFault::Image(v, writers) => self.page_in_if_swapped(id, v, writers),
            RowFault::Record(v, record) => self.restore_parked(id, v, &record, false).map(drop),
        }
    }

    pub(super) fn restore_parked(
        &self,
        id: &ObjectId,
        version: Version,
        record: &ParkedRecord,
        latest: bool,
    ) -> Result<Option<Arc<MemoryVersion>>, ObjectError> {
        let mask = histories::bit(id);
        let cacheable = id.kind == "agent" && record.bytes <= 4096;
        if cacheable {
            let hit = self.with_graph(mask, |state| {
                let Some(bytes) = state
                    .recent_identity
                    .as_ref()
                    .filter(|hint| hint.matches(record))
                    .and_then(|hint| hint.decoded.as_ref())
                    .map(|decoded| decoded.data.clone())
                else {
                    return Ok(None);
                };
                Self::attach_parked(
                    state,
                    id,
                    version,
                    record,
                    latest,
                    MemoryPayload::SharedBytes(bytes),
                )
            })?;
            if hit.is_some() {
                return Ok(hit);
            }
        }
        let bytes = record.backing.read()?;
        let mut raw: &[u8] = &bytes;
        let data = decode_data(&mut raw)?;
        if !raw.is_empty() {
            return Err(ObjectError::Storage);
        }
        self.with_graph(mask, |state| {
            let payload = if cacheable
                && let Some(hint) = &mut state.recent_identity
                && hint.matches(record)
            {
                let decoded = hint
                    .decoded
                    .get_or_insert_with(|| VerifiedIdentity::new(data));
                MemoryPayload::SharedBytes(decoded.data.clone())
            } else {
                MemoryPayload::Bytes(data)
            };
            Self::attach_parked(state, id, version, record, latest, payload)
        })
    }

    fn attach_parked(
        state: &mut MemoryState,
        id: &ObjectId,
        version: Version,
        record: &ParkedRecord,
        latest: bool,
        payload: MemoryPayload,
    ) -> Result<Option<Arc<MemoryVersion>>, ObjectError> {
        let history = state
            .histories
            .get_mut(id)
            .filter(|h| !h.deleted)
            .ok_or(ObjectError::NotFound)?;
        let current = version == history.next_version;
        if latest && !current {
            return Ok(None);
        }
        let Some(row) = history
            .versions
            .iter_mut()
            .find(|row| row.version == version)
        else {
            return Ok(None);
        };
        if row.cold.is_some()
            || !row
                .parked
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(&r.backing, &record.backing))
        {
            return Ok(None);
        }
        if let Some(value) = &row.resident {
            return Ok(Some(value.clone()));
        }
        // Equal bodies can be shared, while retirement observes only pins of
        // this object's own revision.
        let value = row.data.upgrade().unwrap_or_else(|| {
            Arc::new(MemoryVersion {
                retirement: Default::default(),
                payload,
                reclaimable_blocks: Vec::new(),
            })
        });
        if id.kind == "agent" && current {
            Self::change_references(&mut state.resident_references, NO_REFERENCES, value.reference_parts());
        }
        row.data = Arc::downgrade(&value);
        row.resident = Some(value.clone());
        Ok(Some(value))
    }

    pub(super) fn park_records(
        &self,
        id: &ObjectId,
        keep_latest: bool,
    ) -> Result<usize, ObjectError> {
        let Some(backend) = self.state.with(|state| state.block_swap.clone()) else {
            return Ok(0);
        };
        let snapshot = self.row(id).with(|s| {
            if let Some(bytes) = s.histories.archived_bytes(id) {
                return Ok(Err(bytes));
            }
            let history = s
                .histories
                .hot(id)
                .filter(|h| !h.deleted)
                .ok_or(ObjectError::NotFound)?;
            let mut pending = Vec::new();
            for row in &history.versions {
                if (!keep_latest || row.version != history.next_version)
                    && row.parked.is_none()
                    && row.cold.is_none()
                    && let Some(v) = row.data.upgrade()
                    && v.reclaimable_blocks.is_empty()
                    && !matches!(v.payload, MemoryPayload::Pages(_))
                {
                    pending.push((row.version, v));
                }
            }
            Ok(Ok((history.next_version, s.gc_enabled, pending)))
        })?;
        let (revision, gc, pending) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(bytes) => return Ok(bytes),
        };
        let mut saved = Vec::new();
        let mut writes = Vec::new();
        let mut versions = Vec::new();
        for (v, data) in pending {
            if gc
                && v < revision.saturating_sub(1)
                && data.has_parked_record()
            {
                continue;
            }
            let Some(body) = data.payload.bytes() else {
                unreachable!()
            };
            let mut bytes = Vec::new();
            encode_bytes(&mut bytes, body, data.reference_parts())?;
            let len = bytes.len();
            let hash = (id.kind == "agent").then(|| ContentHash::of(&bytes));
            let existing = hash.and_then(|hash| {
                self.state.with(|s| {
                    let hint = s.recent_identity.as_ref()?;
                    if hint.hash == hash {
                        hint.backing.upgrade()
                    } else {
                        None
                    }
                })
            });
            if let Some(backing) = existing {
                saved.push((
                    v,
                    Arc::downgrade(&data),
                    ParkedRecord {
                        backing,
                        bytes: len,
                    },
                ));
            } else {
                versions.push((v, Arc::downgrade(&data), len, hash));
                writes.push(ResidentBlock::from_owned(bytes)?);
            }
        }
        if !writes.is_empty() {
            let slots = backend.save_records(&writes)?;
            if slots.len() != writes.len() {
                return Err(ObjectError::Storage);
            }
            for ((v, source, bytes, hash), backing) in versions.into_iter().zip(slots) {
                if let Some(hash) = hash {
                    self.state.with(|s| {
                        s.recent_identity = Some(RecentIdentity {
                            hash,
                            backing: Arc::downgrade(&backing),
                            decoded: None,
                        })
                    });
                }
                saved.push((v, source, ParkedRecord { backing, bytes }));
            }
        }
        self.with_graph(histories::bit(id), |s| {
            let h = s
                .histories
                .get_mut(id)
                .filter(|h| !h.deleted)
                .ok_or(ObjectError::NotFound)?;
            // An id deleted and recreated during I/O can have the same version number.
            // Only install backing for the exact immutable revision we encoded.
            if h.next_version != revision
                || saved.iter().any(|(v, source, _)| {
                    h.row(Some(*v))
                        .is_none_or(|row| !Weak::ptr_eq(&row.data, source))
                })
            {
                return Err(ObjectError::Conflict);
            }
            for (v, pin, record) in saved {
                if gc && v < revision.saturating_sub(1) {
                    if let Some(pin) = pin.upgrade() { pin.hold_record(&s.releases, record); }
                    continue;
                }
                if let Some(row) = h.versions.iter_mut().find(|r| r.version == v) {
                    row.parked.get_or_insert(record);
                }
            }
            let mut bytes = 0;
            for row in &mut h.versions {
                let Some(parked) = &row.parked else { continue };
                bytes += parked.bytes;
                if row.cold.is_some() || (keep_latest && row.version == revision) {
                    continue;
                }
                if row.version == revision {
                    h.generation.invalidate();
                }
                if id.kind == "agent"
                    && row.version == revision
                    && let Some(head) = &row.resident
                {
                    Self::change_references(&mut s.resident_references, head.reference_parts(), NO_REFERENCES);
                }
                row.resident = None;
                if row.data.strong_count() == 0 {
                    row.data = Weak::new();
                }
            }
            s.histories.pack(id);
            Ok(bytes)
        })
    }
}
