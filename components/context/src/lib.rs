#![no_std]
#![forbid(unsafe_code)]

//! Context manifests are versioned objects with one open tail. Sealed bodies
//! use the object store's immutable block namespace. The registry calls the
//! type provider in admission order, so concurrent appends see the latest tail.

extern crate alloc;

mod format;
mod private;
use agent_base::sha256::{Digest, Sha256};
use alloc::collections::BTreeSet;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use format::{
    Body, Head, History, Manifest, OpenHead, Outputs, PendingBlockPins, Request, Sealed, StoredPart,
};
use iface_context::ResolvedSegment;
use iface_context::{
    BudgetedView, ContextView, Contexts, OpenSegment, Part, PinnedSnapshot, Segment, SegmentInfo,
    SegmentKind, Snapshot, TokenEstimator,
};
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
    Objects, TypeProvider, Version, VersionHandle,
};

use iface_context::CONTEXT_KIND as KIND;
use iface_context::SCRATCH_KIND;

/// Use the exact committed revision, including writes through the generic object interface.
pub fn committed_size(
    store: &dyn ObjectStore,
    at: &ObjectVersion,
) -> Result<(usize, usize), ObjectError> {
    check_id(&at.id)?;
    let data = store.read_for_paging(at)?.data;
    let state = match Request::decode(&data)? {
        Request::Open(log) => return Ok((log.segments, log.bytes)),
        Request::Head(head, _) => {
            return Ok((
                head.count + 1,
                head.sealed_bytes + head.open.visible_bytes(),
            ));
        }
        Request::Manifest(state) => state,
        _ => return Err(ObjectError::InvalidData),
    };
    let mut bytes = state.open.visible_bytes();
    for sealed in &state.sealed {
        let body = Body::from_bytes(&store.get_block(ContentHash(sealed.hash))?)?;
        bytes += body.visible_bytes();
    }
    Ok((state.sealed.len() + 1, bytes))
}

fn check_id(id: &ObjectId) -> Result<(), ObjectError> {
    if id.kind != KIND && id.kind != SCRATCH_KIND {
        return Err(ObjectError::UnknownType);
    }
    Ok(())
}

struct ContextType {
    kind: &'static str,
    store: Arc<dyn ObjectStore>,
    copies: Arc<CopyPolicy>,
}

struct CopyPolicy {
    shared: AtomicBool,
    fork_bytes: AtomicU64,
}

struct ContextBlockLease(Arc<dyn ObjectStore>);

impl Drop for ContextBlockLease {
    fn drop(&mut self) {
        self.0.collect_after_version_release();
    }
}

impl ContextType {
    fn rollback(
        &self,
        mut head: Head,
        outputs: &mut Outputs,
        request: &ObjectId,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<Head, ObjectError> {
        let positions = core::mem::take(outputs.get_mut(request).ok_or(ObjectError::NotFound)?);
        if positions.is_empty() {
            return Ok(head);
        }
        if !positions.windows(2).all(|pair| pair[0] < pair[1])
            || positions
                .last()
                .is_some_and(|&(segment, _)| segment > head.count)
        {
            return Err(ObjectError::InvalidData);
        }
        let open = positions.partition_point(|&(segment, _)| segment < head.count);
        Self::remove_parts(&mut head.open, &positions[open..])?;
        if open != 0 {
            let mut sealed_bytes = head.sealed_bytes;
            let store = self.store.as_ref();
            let mut state = head.materialize(store)?;
            for group in positions[..open].chunk_by(|a, b| a.0 == b.0) {
                let entry = state
                    .sealed
                    .get_mut(group[0].0)
                    .ok_or(ObjectError::InvalidData)?;
                let mut body = Body::from_bytes(&store.get_block(ContentHash(entry.hash))?)?;
                if body.kind != entry.kind {
                    return Err(ObjectError::InvalidData);
                }
                let removed = Self::remove_parts(&mut body, group)?;
                sealed_bytes = sealed_bytes
                    .checked_sub(removed)
                    .ok_or(ObjectError::InvalidData)?;
                *entry = self.seal(&body, pending_blocks)?;
            }
            head = Head::from_revised_directory(store, state, sealed_bytes, pending_blocks)?;
        }
        for group in positions.chunk_by(|a, b| a.0 == b.0) {
            for (index, offset) in outputs.values_mut().flatten() {
                if *index == group[0].0 {
                    *offset -= group.partition_point(|&(_, removed)| removed < *offset);
                }
            }
        }
        Ok(head)
    }

    fn remove_parts(body: &mut Body, positions: &[(usize, usize)]) -> Result<usize, ObjectError> {
        if positions.is_empty() {
            return Ok(0);
        }
        if positions
            .last()
            .is_some_and(|&(_, offset)| offset >= body.parts.len())
        {
            return Err(ObjectError::InvalidData);
        }
        let mut remove = positions.iter().map(|&(_, offset)| offset).peekable();
        let mut bytes = 0;
        let mut index = 0;
        body.parts.retain(|part| {
            let owned = remove.next_if_eq(&index).is_some();
            if owned {
                bytes += part.visible_bytes();
            }
            index += 1;
            !owned
        });
        Ok(bytes)
    }

    fn decode_head(
        &self,
        current: Request,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<(Head, Outputs), ObjectError> {
        let store = self.store.as_ref();
        match current {
            Request::Open(log) => log.restore(store),
            Request::Head(head, outputs) => Ok((head, outputs)),
            Request::Manifest(state) => Ok((
                Head::from_manifest(store, state, pending_blocks)?,
                Outputs::new(),
            )),
            _ => Err(ObjectError::InvalidData),
        }
    }

    fn revise_history(
        &self,
        head: Head,
        outputs: &mut Outputs,
        version: Version,
        edit: Request,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<Head, ObjectError> {
        let store = self.store.as_ref();
        let mut state = head.materialize(store)?;
        match edit {
            Request::Compress {
                first,
                count,
                replacement,
            } => self.compress(
                &mut state,
                outputs,
                first,
                count,
                replacement,
                pending_blocks,
            )?,
            Request::CompressAt {
                expected,
                first,
                count,
                replacement,
            } => {
                if expected != version {
                    return Err(ObjectError::Conflict);
                }
                self.compress(
                    &mut state,
                    outputs,
                    first,
                    count,
                    replacement,
                    pending_blocks,
                )?;
            }
            _ => return Err(ObjectError::InvalidData),
        }
        Head::from_manifest(store, state, pending_blocks)
    }

    fn edited_snapshot(
        &self,
        version: Version,
        current: Request,
        edit: Request,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<Request, ObjectError> {
        let store = self.store.as_ref();
        if matches!(edit, Request::Append(_) | Request::AppendOutput(_, _)) {
            let (owner, part) = match edit {
                Request::Append(part) => (None, part),
                Request::AppendOutput(owner, part) => (Some(owner), part),
                _ => unreachable!(),
            };
            let log = match current {
                Request::Open(log) => log,
                other => {
                    let (head, outputs) = self.decode_head(other, pending_blocks)?;
                    if owner.as_ref().is_some_and(|id| !outputs.contains_key(id)) {
                        return Err(ObjectError::NotFound);
                    }
                    OpenHead::new(store, head, outputs, pending_blocks)?
                }
            };
            return Ok(Request::Open(log.append(
                store,
                owner,
                part,
                pending_blocks,
            )?));
        }
        let (mut head, mut outputs) = self.decode_head(current, pending_blocks)?;
        match edit {
            Request::AppendHistory(bodies) => {
                for (segment, _) in outputs.values_mut().flatten() {
                    if *segment == head.count {
                        *segment += bodies.len();
                    }
                }
                for body in bodies {
                    head.push(
                        store,
                        self.seal(&body, pending_blocks)?,
                        body.visible_bytes(),
                        pending_blocks,
                    )?;
                }
            }
            Request::BeginOutput(request) => {
                outputs.entry(request).or_default();
            }
            Request::CommitOutput(request) => {
                outputs.remove(&request).ok_or(ObjectError::NotFound)?;
            }
            Request::RollbackOutput(request) => {
                head = self.rollback(head, &mut outputs, &request, pending_blocks)?;
            }
            Request::Seal { expected, next } => {
                if expected != version {
                    return Err(ObjectError::Conflict);
                }
                let body = core::mem::replace(&mut head.open, Body::empty(next));
                head.push(
                    store,
                    self.seal(&body, pending_blocks)?,
                    body.visible_bytes(),
                    pending_blocks,
                )?;
            }
            Request::Manifest(snapshot) => {
                if !outputs.is_empty() {
                    return Err(ObjectError::Conflict);
                }
                self.validate(&snapshot)?;
                return Ok(Request::Manifest(snapshot));
            }
            edit => {
                head = self.revise_history(head, &mut outputs, version, edit, pending_blocks)?
            }
        }
        if store.linked_blocks().is_some() {
            // Forks inherit this base. Their first private input changes only
            // the fragment tip and can reuse the prepared sealed directory.
            Ok(Request::Open(OpenHead::new(
                store,
                head,
                outputs,
                pending_blocks,
            )?))
        } else {
            Ok(Request::Head(head, outputs))
        }
    }

    fn seal(
        &self,
        body: &Body,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<Sealed, ObjectError> {
        let (hash, lease) = self.store.put_reclaimable_block_pinned(&body.bytes()?)?;
        pending_blocks.push((hash, lease));
        Ok(Sealed {
            kind: body.kind,
            hash: hash.0,
        })
    }

    /// Validate sealed references when a raw object client supplies a whole
    /// manifest. Fork copies a stored manifest and never resolves its blobs.
    fn validate(&self, state: &Manifest) -> Result<(), ObjectError> {
        for sealed in &state.sealed {
            let bytes = self.store.get_block(ContentHash(sealed.hash))?;
            if Body::from_bytes(&bytes)?.kind != sealed.kind {
                return Err(ObjectError::InvalidData);
            }
        }
        Ok(())
    }

    fn compress(
        &self,
        state: &mut Manifest,
        outputs: &mut Outputs,
        first: usize,
        count: usize,
        mut replacement: Body,
        pending_blocks: &mut PendingBlockPins,
    ) -> Result<(), ObjectError> {
        let end = first.checked_add(count).ok_or(ObjectError::InvalidData)?;
        let total = state.sealed.len() + 1;
        if count == 0 || end > total {
            return Err(ObjectError::InvalidData);
        }
        for (segment, _) in outputs.values_mut().flatten() {
            if (first..end).contains(segment) {
                return Err(ObjectError::Conflict);
            }
            if *segment >= end {
                *segment -= count - 1;
            }
        }
        let mut hashes = Vec::with_capacity(count);
        let sealed_end = end.min(state.sealed.len());
        for sealed in &state.sealed[first..sealed_end] {
            let body = Body::from_bytes(&self.store.get_block(ContentHash(sealed.hash))?)?;
            if OpenSegment::from(body).protected() {
                return Err(ObjectError::InvalidData);
            }
            hashes.push(sealed.hash);
        }
        if end == total {
            if OpenSegment::from(state.open.clone()).protected() {
                return Err(ObjectError::InvalidData);
            }
            hashes.push(self.seal(&state.open, pending_blocks)?.hash);
        }
        replacement.parts.push(StoredPart::Originals(hashes));
        if end == total {
            // Replacing a range that includes the tail supplies the new open tail.
            state.sealed.truncate(first);
            state.open = replacement;
        } else {
            let sealed = self.seal(&replacement, pending_blocks)?;
            state.sealed.splice(first..end, [sealed]);
        }
        Ok(())
    }
}

impl TypeProvider for ContextType {
    fn independent_mutations(&self) -> bool {
        true
    }
    fn kind(&self) -> &str {
        self.kind
    }

    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        check_id(id)?;
        self.store.ensure_absent(id)?;
        let mut inherited_roots = None;
        let private = !self.copies.shared.load(Ordering::Relaxed);
        let mut fork_bytes = 0;
        let _source_pin;
        let snapshot = match Request::decode(&data)? {
            Request::Manifest(state) => {
                self.validate(&state)?;
                let public = if private::split(&data.bytes)?.1.is_some() {
                    Request::Manifest(state).encode()?
                } else {
                    data
                };
                if private {
                    let (bodies, _) = private::copy(self.store.as_ref(), &public, &[])?;
                    private::wrap(id.random, public, &bodies)
                } else {
                    public
                }
            }
            Request::Fork(source) => {
                check_id(&source)?;
                let (record, pin) = self.store.read_latest_for_paging_pinned(&source)?;
                _source_pin = pin;
                inherited_roots = Some(self.store.reclaimable_blocks(&record.revision)?);
                let public = match Request::decode(&record.data)? {
                    Request::Open(log) => Request::Open(log.fork()),
                    Request::Head(head, _) => Request::Head(head, Outputs::new()),
                    Request::Manifest(state) => {
                        Request::Manifest(state)
                    }
                    _ => return Err(ObjectError::InvalidData),
                }
                .encode()?;
                if private {
                    let (_, parent) = private::split(&record.data.bytes)?;
                    let (bodies, written) =
                        private::copy(self.store.as_ref(), &public, parent.unwrap_or_default())?;
                    fork_bytes = written;
                    private::wrap(id.random, public, &bodies)
                } else {
                    public
                }
            }
            _ => return Err(ObjectError::InvalidData),
        };
        let roots = match inherited_roots {
            Some(roots) => roots,
            None => Request::decode(&snapshot)?.direct_reclaimable_blocks()?,
        };
        let version = self
            .store
            .write_with_reclaimable_blocks(id, snapshot, &roots)
            .map_err(|error| match error {
                ObjectError::Conflict => ObjectError::AlreadyExists,
                other => other,
            })?;
        if fork_bytes != 0 {
            self.copies
                .fork_bytes
                .fetch_add(fork_bytes, Ordering::Relaxed);
        }
        Ok(version)
    }

    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.store.latest_version(id)
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        check_id(id)?;
        match version {
            Some(version) => self.store.read_for_paging(&ObjectVersion {
                id: id.clone(),
                version,
            }),
            None => self.store.read_latest_for_paging(id),
        }
    }

    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let handle = self.store.retain_version(revision)?;
        Ok(handle.with_lease(Arc::new(ContextBlockLease(self.store.clone()))))
    }

    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        check_id(id)?;
        if let Some(append) = format::TextAppend::read(&data)
            && let Some(version) = self
                .store
                .try_revise_bytes(id, &mut |previous| format::extend_record(previous, &append))?
        {
            return Ok(version);
        }
        let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
        let edit = Request::decode(&data)?;
        let append_only = matches!(edit, Request::Append(_) | Request::AppendOutput(_, _));
        let current = Request::decode(&record.data)?;
        let mut inherited = BTreeSet::new();
        if append_only {
            if let Request::Open(log) = &current {
                inherited.extend(self.store.reclaimable_blocks(&record.revision)?);
                // Keep the roots of the current revision as the stream advances. New
                // fragments retain their predecessor through the store edge.
                if self.store.linked_blocks().is_some()
                    && let Some(tip) = log.tip()
                {
                    inherited.remove(&tip);
                }
            } else if self.store.linked_blocks().is_none() {
                inherited.extend(self.store.reclaimable_blocks(&record.revision)?);
            }
        }
        let mut pending_blocks = Vec::new();
        let result = (|| {
            let next_request =
                self.edited_snapshot(record.revision.version, current, edit, &mut pending_blocks)?;
            let roots = if append_only {
                if self.store.linked_blocks().is_none() {
                    // Appending to a supplied manifest can also stage directory pages.
                    inherited.extend(pending_blocks.iter().map(|(hash, _)| *hash));
                }
                inherited.extend(next_request.direct_reclaimable_blocks()?);
                inherited.into_iter().collect()
            } else if self.store.linked_blocks().is_some()
                && matches!(next_request, Request::Open(_))
            {
                next_request.direct_reclaimable_blocks()?
            } else {
                next_request.reclaimable_blocks(self.store.as_ref())?
            };
            let mut next = if matches!(next_request, Request::Manifest(_))
                && private::split(&data.bytes)?.1.is_none()
            {
                data
            } else {
                next_request.encode()?
            };
            if let (_, Some(previous)) = private::split(&record.data.bytes)? {
                let revised;
                let bodies = if append_only {
                    previous
                } else {
                    revised = private::copy(self.store.as_ref(), &next, previous)?.0;
                    &revised
                };
                next = private::wrap(id.random, next, bodies);
            }
            self.store.write_with_reclaimable_blocks(id, next, &roots)
        })();
        drop(pending_blocks);
        self.store.collect_reclaimable_blocks();
        result
    }

    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        check_id(id)?;
        self.store.delete(id)?;
        self.store.collect_reclaimable_blocks();
        Ok(())
    }

    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.store.list(self.kind)
    }
}

pub struct ContextService {
    objects: Arc<dyn Objects>,
    store: Arc<dyn ObjectStore>,
    share: bool,
    copies: Arc<CopyPolicy>,
}

impl ContextService {
    pub fn install(
        objects: Arc<dyn Objects>,
        store: Arc<dyn ObjectStore>,
    ) -> Result<Self, ObjectError> {
        let copies = Arc::new(CopyPolicy {
            shared: AtomicBool::new(true),
            fork_bytes: AtomicU64::new(0),
        });
        objects.register(Box::new(ContextType {
            kind: KIND,
            store: store.clone(),
            copies: copies.clone(),
        }))?;
        objects.register(Box::new(ContextType {
            kind: SCRATCH_KIND,
            store: store.clone(),
            copies: copies.clone(),
        }))?;
        Ok(Self {
            objects,
            store,
            share: true,
            copies,
        })
    }
    pub fn with_shared_reads(mut self, enabled: bool) -> Self {
        self.share = enabled;
        self.copies.shared.store(enabled, Ordering::Relaxed);
        self
    }

    fn create_context(
        &self,
        object_kind: &str,
        kind: SegmentKind,
    ) -> Result<ObjectId, ObjectError> {
        let state = Manifest {
            sealed: Vec::new(),
            open: Body::empty(kind),
        };
        Ok(self
            .objects
            .create(object_kind, Request::Manifest(state).encode()?)?
            .id)
    }

    fn edit(&self, id: &ObjectId, request: Request) -> Result<(), ObjectError> {
        let caller = match &request {
            Request::BeginOutput(r)
            | Request::AppendOutput(r, _)
            | Request::RollbackOutput(r)
            | Request::CommitOutput(r) => Some(r),
            _ => None,
        };
        self.apply_edit(id, caller, || request.encode())
    }

    fn apply_edit(
        &self,
        id: &ObjectId,
        caller: Option<&ObjectId>,
        encode: impl FnOnce() -> Result<ObjectData, ObjectError>,
    ) -> Result<(), ObjectError> {
        let probe = self.store.commit_probe().and_then(|p| p.turns());
        let _edit = iface_object::TurnSpan::start(probe, "context", id, caller);
        check_id(id)?;
        self.objects.update(id, encode()?)?;
        Ok(())
    }

    fn latest(&self, id: &ObjectId) -> Result<(Version, Manifest, VersionHandle), ObjectError> {
        check_id(id)?;
        let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
        Ok((
            record.revision.version,
            Manifest::from_record(&record.data, self.store.as_ref())?,
            _pin,
        ))
    }

    fn prepared(
        &self,
        id: &ObjectId,
    ) -> Result<
        (
            VersionHandle,
            Arc<History>,
            OpenSegment,
            Option<private::Bodies>,
        ),
        ObjectError,
    > {
        check_id(id)?;
        let mut decoded = None;
        let pin = self.store.visit_latest_for_paging_pinned(id, &mut |data| {
            let private = private::split(&data.bytes)?
                .1
                .map(private::materialize)
                .transpose()?;
            decoded = Some((Request::decode(data)?, private));
            Ok(())
        })?;
        let (request, private) = decoded.ok_or(ObjectError::InvalidData)?;
        let (history, tail) = request.prepare(
            self.store.as_ref(),
            self.share && private.is_none(),
            &|hash| {
                if let Some(bodies) = &private {
                    let body = bodies.get(&hash).ok_or(ObjectError::InvalidData)?.clone();
                    Ok(ResolvedSegment {
                        body,
                        copied_bytes: 0,
                        shared: false,
                    })
                } else {
                    self.read_sealed(hash)
                }
            },
        )?;
        Ok((pin, history, tail, private))
    }

    fn inspect(
        &self,
        id: &ObjectId,
        mut visit: impl FnMut(Segment, &OpenSegment),
    ) -> Result<Version, ObjectError> {
        check_id(id)?;
        let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
        let version = record.revision.version;
        let private = private::split(&record.data.bytes)?
            .1
            .map(private::materialize)
            .transpose()?;
        let state = Manifest::from_record(&record.data, self.store.as_ref())?;
        for sealed in state.sealed {
            let hash = ContentHash(sealed.hash);
            let body = if let Some(bodies) = &private {
                bodies.get(&hash).ok_or(ObjectError::InvalidData)?.clone()
            } else {
                self.read_sealed(hash)?.body
            };
            visit(
                Segment::Sealed {
                    kind: sealed.kind,
                    hash,
                },
                &body,
            );
        }
        let tail: OpenSegment = state.open.into();
        visit(Segment::Open(tail.clone()), &tail);
        Ok(version)
    }
}

impl Contexts for ContextService {
    fn create(&self, kind: SegmentKind) -> Result<ObjectId, ObjectError> {
        self.create_context(KIND, kind)
    }
    fn create_scratch(&self, kind: SegmentKind) -> Result<ObjectId, ObjectError> {
        self.create_context(SCRATCH_KIND, kind)
    }

    fn append(&self, id: &ObjectId, part: Part) -> Result<(), ObjectError> {
        self.edit(id, Request::Append(part.into()))
    }

    fn append_history(&self, id: &ObjectId, segments: &[OpenSegment]) -> Result<(), ObjectError> {
        if segments.is_empty() {
            self.objects.read(id, None)?;
            return Ok(());
        }
        self.edit(
            id,
            Request::AppendHistory(segments.iter().cloned().map(Body::from).collect()),
        )
    }
    fn begin_output(&self, id: &ObjectId, request: &ObjectId) -> Result<(), ObjectError> {
        self.edit(id, Request::BeginOutput(request.clone()))
    }
    fn append_output(
        &self,
        id: &ObjectId,
        request: &ObjectId,
        part: Part,
    ) -> Result<(), ObjectError> {
        if let Part::Text(text) = &part {
            let append = format::TextAppend {
                owner: (&request.kind, request.random),
                text,
            };
            return self.apply_edit(id, Some(request), || append.encode());
        }
        self.edit(id, Request::AppendOutput(request.clone(), part.into()))
    }
    fn rollback_output(&self, id: &ObjectId, request: &ObjectId) -> Result<(), ObjectError> {
        self.edit(id, Request::RollbackOutput(request.clone()))
    }
    fn commit_output(&self, id: &ObjectId, request: &ObjectId) -> Result<(), ObjectError> {
        self.edit(id, Request::CommitOutput(request.clone()))
    }

    fn seal(&self, id: &ObjectId, next: SegmentKind) -> Result<ContentHash, ObjectError> {
        let _seal = iface_object::TurnSpan::start(
            self.store.commit_probe().and_then(|p| p.turns()),
            "context",
            id,
            None,
        );
        loop {
            check_id(id)?;
            let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
            let expected = record.revision.version;
            let open = match Request::decode(&record.data)? {
                Request::Open(log) => log.restore(self.store.as_ref())?.0.open,
                Request::Head(head, _) => head.open,
                Request::Manifest(state) => state.open,
                _ => return Err(ObjectError::InvalidData),
            };
            let hash = ContentHash(Sha256::digest(open.bytes()?).into());
            // The version check binds the returned hash to exactly the tail
            // sealed by the provider. Stale attempts write no immutable block.
            match self.edit(id, Request::Seal { expected, next }) {
                Err(ObjectError::Conflict) => continue,
                result => return result.map(|()| hash),
            }
        }
    }

    fn fork(&self, id: &ObjectId) -> Result<ObjectId, ObjectError> {
        check_id(id)?;
        Ok(self
            .objects
            .create(&id.kind, Request::Fork(id.clone()).encode()?)?
            .id)
    }

    fn private_fork_bytes(&self) -> u64 {
        self.copies.fork_bytes.load(Ordering::Relaxed)
    }

    fn view(&self, id: &ObjectId, order: &[usize]) -> Result<ContextView, ObjectError> {
        check_id(id)?;
        let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
        self.view_record(&record, order)
    }

    fn view_record(
        &self,
        record: &ObjectRecord,
        order: &[usize],
    ) -> Result<ContextView, ObjectError> {
        let id = &record.revision.id;
        check_id(id)?;
        let state = match Request::decode(&record.data)? {
            Request::Open(log) => {
                return Ok(ContextView {
                    context: id.clone(),
                    segments: log.select(self.store.as_ref(), order)?,
                });
            }
            Request::Head(head, _) => {
                return Ok(ContextView {
                    context: id.clone(),
                    segments: head.select(self.store.as_ref(), order)?,
                });
            }
            Request::Manifest(state) => state,
            _ => return Err(ObjectError::InvalidData),
        };
        let segments = order
            .iter()
            .map(|&index| state.segment(index))
            .collect::<Result<_, _>>()?;
        Ok(ContextView {
            context: id.clone(),
            segments,
        })
    }

    fn resolve(&self, hash: ContentHash) -> Result<OpenSegment, ObjectError> {
        if let Some(probe) = self.store.commit_probe() {
            probe.count("sealed_body_read", 1);
        }
        Ok(Body::from_bytes(&self.store.get_block(hash)?)?.into())
    }
    fn read_sealed(&self, hash: ContentHash) -> Result<ResolvedSegment, ObjectError> {
        if self.share {
            let block = self.store.shared_block(hash)?;
            let (body, fresh) = block.decode(|bytes| {
                if let Some(probe) = self.store.commit_probe() {
                    probe.count("sealed_body_read", 1);
                }
                Body::from_bytes(bytes).map(OpenSegment::from)
            })?;
            return Ok(ResolvedSegment {
                copied_bytes: if fresh { body.bytes() } else { 0 },
                body,
                shared: true,
            });
        }
        let body = Arc::new(self.resolve(hash)?);
        let copied_bytes = body.bytes();
        Ok(ResolvedSegment {
            body,
            copied_bytes,
            shared: false,
        })
    }

    fn context_usage(&self, id: &ObjectId) -> Result<iface_context::ContextUsage, ObjectError> {
        check_id(id)?;
        let (record, _pin) = self.store.read_latest_for_paging_pinned(id)?;
        let state = Manifest::from_record(&record.data, self.store.as_ref())?;
        let mut segments = Vec::with_capacity(state.sealed.len().saturating_add(1));
        for sealed in state.sealed {
            let hash = ContentHash(sealed.hash);
            let bytes = self.store.get_block(hash)?.len();
            segments.push(iface_context::ContextSegmentUsage {
                kind: sealed.kind,
                sealed: true,
                bytes,
            });
        }
        let open: OpenSegment = state.open.into();
        segments.push(iface_context::ContextSegmentUsage {
            kind: open.kind,
            sealed: false,
            bytes: open.bytes(),
        });
        Ok(iface_context::ContextUsage {
            version: record.revision.version,
            segments,
        })
    }

    fn snapshot_pinned(&self, id: &ObjectId) -> Result<PinnedSnapshot, ObjectError> {
        let (pin, history, tail, private) = self.prepared(id)?;
        let version = pin.revision().version;
        let pin = pin.with_lease(Arc::new(ContextBlockLease(self.store.clone())));
        let mut segments = Vec::with_capacity(history.count + 1);
        segments.extend(history.rows().map(|row| SegmentInfo {
            segment: row.segment(),
            bytes: row.bytes,
            protected: row.protected,
        }));
        segments.push(SegmentInfo {
            bytes: tail.bytes(),
            protected: tail.protected(),
            segment: Segment::Open(tail),
        });
        let snapshot = PinnedSnapshot::with_pin(Snapshot::new(version, segments), pin);
        Ok(match private {
            Some(bodies) => snapshot.with_private_bodies(bodies),
            None => snapshot,
        })
    }

    fn assemble(
        &self,
        id: &ObjectId,
        budget: usize,
        cached_prefix: usize,
        estimator: &dyn TokenEstimator,
    ) -> Result<BudgetedView, ObjectError> {
        let mut rows = Vec::new();
        let mut tokens = 0u128;
        if estimator.counts_bytes() {
            let (_pin, history, tail, _private) = self.prepared(id)?;
            let tail_bytes = tail.bytes();
            tokens = history.bytes as u128 + tail_bytes as u128;
            if tokens <= budget as u128 {
                let mut segments = Vec::with_capacity(history.count + 1);
                segments.extend(history.rows().map(|row| row.segment()));
                segments.push(Segment::Open(tail));
                return Ok(BudgetedView {
                    view: ContextView {
                        context: id.clone(),
                        segments,
                    },
                    omitted: Vec::new(),
                    estimated_tokens: tokens as usize,
                });
            }
            rows.reserve(history.count + 1);
            rows.extend(
                history
                    .rows()
                    .map(|row| (Some(row.segment()), row.protected, row.bytes)),
            );
            let protected = tail.protected();
            rows.push((Some(Segment::Open(tail)), protected, tail_bytes));
        } else {
            self.inspect(id, |segment, body| {
                let cost = estimator.tokens(body);
                tokens += cost as u128;
                rows.push((Some(segment), body.protected(), cost));
            })?;
        }
        let prefix = cached_prefix.min(rows.len() - 1);
        for i in (prefix..rows.len()).chain((0..prefix).rev()) {
            if tokens <= budget as u128 {
                break;
            }
            let (segment, protected, cost) = &mut rows[i];
            if !*protected && *cost != 0 {
                *segment = None;
                tokens -= *cost as u128;
            }
        }
        let mut segments = Vec::new();
        let mut omitted = Vec::new();
        for (i, (segment, _, _)) in rows.into_iter().enumerate() {
            match segment {
                Some(s) => segments.push(s),
                None => omitted.push(i),
            }
        }
        Ok(BudgetedView {
            view: ContextView {
                context: id.clone(),
                segments,
            },
            omitted,
            estimated_tokens: tokens.min(usize::MAX as u128) as usize,
        })
    }

    fn compress(
        &self,
        id: &ObjectId,
        first: usize,
        count: usize,
        replacement: OpenSegment,
    ) -> Result<(), ObjectError> {
        self.edit(
            id,
            Request::Compress {
                first,
                count,
                replacement: replacement.into(),
            },
        )
    }

    fn originals(&self, id: &ObjectId, index: usize) -> Result<Vec<ContentHash>, ObjectError> {
        let (_, state, _pin) = self.latest(id)?;
        if index == state.sealed.len() {
            return Ok(state.open.originals());
        }
        let sealed = state.sealed.get(index).ok_or(ObjectError::InvalidData)?;
        self.block_originals(ContentHash(sealed.hash))
    }

    fn block_originals(&self, hash: ContentHash) -> Result<Vec<ContentHash>, ObjectError> {
        Ok(Body::from_bytes(&self.store.get_block(hash)?)?.originals())
    }

    fn compress_at_version(
        &self,
        id: &ObjectId,
        expected: Version,
        first: usize,
        count: usize,
        replacement: OpenSegment,
    ) -> Result<(), ObjectError> {
        self.edit(
            id,
            Request::CompressAt {
                expected,
                first,
                count,
                replacement: replacement.into(),
            },
        )
    }
}

#[cfg(test)]
mod tests;
