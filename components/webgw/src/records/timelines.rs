//! Index of the conversation rows published during this boot.
use super::format::{CHAT, Row, decode};
use iface_display::gateway::Update;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    vec::Vec,
};
use iface_display::RecipientAssignments;
use iface_display::{Handoff, ProjectionKind, VersionedProjection};
use iface_object::{ObjectError, ObjectId, ObjectStore, ObjectVersion, Version, VersionHandle};
use iface_platform::Locked;

struct History {
    rows: ThreadLock<Vec<Arc<Row>>>,
    pins: ThreadLock<BTreeMap<ObjectVersion, VersionHandle>>,
}
impl Default for History {
    fn default() -> Self {
        Self {
            rows: ThreadLock::new(Vec::new()),
            pins: ThreadLock::new(BTreeMap::new()),
        }
    }
}

/// A reconnect pins only the end of the shared append-only history.
pub(super) struct RowCursor {
    history: Arc<History>,
    range: core::ops::Range<usize>,
}

impl Iterator for RowCursor {
    type Item = Arc<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.range.next()?;
        Some(self.history.rows.with(|rows| rows[index].clone()))
    }
}

// These are positions in the conversation's wire-visible history. All peers
// share the index; each peer only needs its covered ranges and current writes.
#[derive(Default)]
struct OutputRows {
    versions: BTreeMap<Version, (u64, VersionedProjection)>,
    reordered: bool,
}

pub(crate) struct WirePosition {
    pub original: u64,
    pub row: Option<u64>,
    revisions: Option<(Version, Arc<ThreadLock<OutputRows>>)>,
}
impl WirePosition {
    pub(crate) fn new(original: u64, row: Option<u64>) -> Self {
        Self {
            original,
            row,
            revisions: None,
        }
    }
    pub(crate) fn obsolete(&self, covered: impl Fn(u64) -> bool) -> bool {
        use core::ops::Bound::{Excluded, Unbounded};
        self.revisions.as_ref().is_some_and(|(version, output)| {
            output.with(|rows| {
                rows.reordered
                    && rows
                        .versions
                        .range((Excluded(*version), Unbounded))
                        .any(|(_, (row, _))| covered(*row))
            })
        })
    }
    pub(crate) fn cover_older(&self, mut mark: impl FnMut(u64) -> bool) {
        if let Some((version, output)) = &self.revisions {
            output.with(|rows| {
                for (_, (row, _)) in rows.versions.range(..version).rev() {
                    if !mark(*row) && !rows.reordered {
                        break;
                    }
                }
            });
        }
    }
}

pub(crate) struct OriginalRows(ThreadLock<BTreeMap<ObjectId, (u64, BTreeSet<Version>)>>);
impl Default for OriginalRows {
    fn default() -> Self {
        Self(ThreadLock::new(BTreeMap::new()))
    }
}
impl OriginalRows {
    pub(crate) fn row(&self, message: &ObjectId) -> Option<u64> {
        self.0.with(|rows| rows.get(message).map(|(row, _)| *row))
    }

    pub(super) fn includes(&self, message: &ObjectVersion) -> bool {
        self.0.with(|rows| {
            rows.get(&message.id)
                .is_some_and(|(_, versions)| versions.contains(&message.version))
        })
    }
}

#[derive(Default)]
struct Assignments {
    total: usize,
    last: u64,
    open: BTreeMap<u64, ObjectId>,
    recent: VecDeque<ObjectId>,
}

#[derive(Default)]
pub(super) struct Chat {
    pub head: Version,
    rows: Arc<History>,
    pub originals: Arc<OriginalRows>,
    wire_rows: u64,
    pub active: BTreeMap<ObjectId, Handoff>,
    handoff_count: u64,
    assignments: BTreeMap<ObjectId, Assignments>,
    pub latest_output: BTreeMap<ObjectId, Version>,
    outputs: BTreeMap<(ObjectId, ObjectId), Arc<ThreadLock<OutputRows>>>,
    pub replied: BTreeSet<ObjectId>,
    pub selected: Option<ObjectVersion>,
    inputs: Vec<ObjectId>,
}

impl Chat {
    pub fn output(&self, p: &VersionedProjection) -> Option<VersionedProjection> {
        self.outputs
            .get(&(p.handoff.message.clone(), p.content.id.clone()))?
            .with(|rows| {
                rows.versions
                    .get(&p.content.version)
                    .map(|(_, p)| p.clone())
            })
    }

    pub fn position(&self, update: &Update) -> Option<WirePosition> {
        let (message, output) = match update {
            Update::Original { message, .. } => (message, None),
            Update::Projection {
                message, output, ..
            } => (message, Some(output)),
            _ => return None,
        };
        let original = self.originals.row(message)?;
        let Some(output) = output else {
            return Some(WirePosition::new(original, Some(original)));
        };
        let revisions = self
            .outputs
            .get(&(message.clone(), output.id.clone()))
            .cloned();
        let row = revisions
            .as_ref()
            .and_then(|rows| rows.with(|r| r.versions.get(&output.version).map(|(row, _)| *row)));
        Some(WirePosition {
            original,
            row,
            revisions: revisions.map(|r| (output.version, r)),
        })
    }
}

#[derive(Default)]
struct Index {
    chats: BTreeMap<ObjectId, Chat>,
    conversations: BTreeMap<ObjectId, (ObjectId, Arc<Row>)>,
    retained: BTreeMap<ObjectVersion, (VersionHandle, usize)>,
    inputs: BTreeMap<ObjectId, (u64, Handoff)>,
}
impl Index {
    fn apply(&mut self, id: &ObjectId, version: Version, row: Row, pins: Vec<VersionHandle>) {
        let chat = self.chats.entry(id.clone()).or_default();
        if version <= chat.head {
            return;
        }
        chat.rows.pins.with(|owned| {
            for pin in pins {
                let revision = pin.revision();
                if let alloc::collections::btree_map::Entry::Vacant(entry) =
                    owned.entry(revision.clone())
                {
                    let (_, owners) = self
                        .retained
                        .entry(revision.clone())
                        .or_insert_with(|| (pin.clone(), 0));
                    *owners += 1;
                    entry.insert(pin);
                }
            }
        });
        chat.head = version;
        let row = Arc::new(row);
        match row.as_ref() {
            Row::Empty => return,
            Row::Original { message, .. } => {
                // Message objects are immutable. The append validator checks
                // the original's conversation before publishing its row.
                self.conversations
                    .insert(message.id.clone(), (id.clone(), row.clone()));
                chat.originals.0.with(|rows| {
                    rows.entry(message.id.clone())
                        .or_insert_with(|| {
                            chat.wire_rows += 1;
                            (chat.wire_rows, BTreeSet::new())
                        })
                        .1
                        .insert(message.version)
                });
            }
            Row::Handoff(link) => {
                if let Some(previous) = chat.active.insert(link.message.clone(), link.clone())
                    && let Some((position, _)) = self.inputs.get(&previous.input)
                    && let Some(load) = chat.assignments.get_mut(&previous.recipient)
                {
                    load.open.remove(position);
                }
                chat.handoff_count += 1;
                let position = chat.handoff_count;
                let load = chat.assignments.entry(link.recipient.clone()).or_default();
                load.total += 1;
                load.last = position;
                if load.recent.len() == RecipientAssignments::RECENT {
                    load.recent.pop_front();
                }
                load.recent.push_back(link.message.clone());
                if !chat.replied.contains(&link.input) {
                    load.open.insert(position, link.input.clone());
                }
                self.inputs
                    .insert(link.input.clone(), (position, link.clone()));
                chat.inputs.push(link.input.clone());
            }
            Row::Output(p) => {
                let latest = chat.latest_output.entry(p.content.id.clone()).or_default();
                *latest = (*latest).max(p.content.version);
                let output = chat
                    .outputs
                    .entry((p.handoff.message.clone(), p.content.id.clone()))
                    .or_insert_with(|| Arc::new(ThreadLock::new(OutputRows::default())));
                output.with(|rows| {
                    rows.reordered |= rows
                        .versions
                        .last_key_value()
                        .is_some_and(|(v, _)| *v > p.content.version);
                    rows.versions.entry(p.content.version).or_insert_with(|| {
                        chat.wire_rows += 1;
                        (chat.wire_rows, p.clone())
                    });
                });
                if p.kind == ProjectionKind::Reply {
                    // Join the worker input to its message without reading the projection.
                    agent_base::timing::mark(
                        "gateway.reply_recorded",
                        p.handoff.input.random as u64,
                        p.handoff.message.random as u64,
                    );
                    chat.replied.insert(p.handoff.input.clone());
                    if let Some((position, link)) = self.inputs.get(&p.handoff.input)
                        && link == &p.handoff
                        && let Some(load) = chat.assignments.get_mut(&link.recipient)
                    {
                        load.open.remove(position);
                    }
                }
            }
            Row::Select(selection) => chat.selected.clone_from(selection),
        }
        chat.rows.rows.with(|rows| rows.push(row));
    }
}

pub struct Timelines(ThreadLock<Index>);
impl Default for Timelines {
    fn default() -> Self {
        Self(ThreadLock::new(Index::default()))
    }
}
impl Timelines {
    pub(super) fn retained(&self, revision: &ObjectVersion) -> Option<VersionHandle> {
        self.0
            .with(|s| s.retained.get(revision).map(|(pin, _)| pin.clone()))
    }
    pub(super) fn apply(
        &self,
        id: &ObjectId,
        version: Version,
        row: Row,
        pins: Vec<VersionHandle>,
    ) {
        self.0.with(|s| s.apply(id, version, row, pins));
    }
    pub(super) fn remove(&self, id: &ObjectId) {
        let old = self.0.with(|s| {
            let chat = s.chats.remove(id)?;
            chat.originals.0.with(|rows| {
                for message in rows.keys() {
                    s.conversations.remove(message);
                }
            });
            for input in &chat.inputs {
                s.inputs.remove(input);
            }
            chat.rows.pins.with(|pins| {
                for revision in pins.keys() {
                    let (_, owners) = s.retained.get_mut(revision).expect("indexed chat pin");
                    *owners -= 1;
                    if *owners == 0 {
                        s.retained.remove(revision);
                    }
                }
            });
            Some(chat)
        });
        drop(old);
    }
    pub(super) fn inspect<T>(
        &self,
        id: &ObjectId,
        f: impl FnOnce(&Chat) -> T,
    ) -> Result<T, ObjectError> {
        self.0
            .with(|s| s.chats.get(id).map(f).ok_or(ObjectError::NotFound))
    }
    pub(super) fn recipient_assignments(
        &self,
        id: &ObjectId,
        recipients: &[ObjectId],
    ) -> Result<BTreeMap<ObjectId, RecipientAssignments>, ObjectError> {
        self.0.with(|index| {
            let chat = index.chats.get(id).ok_or(ObjectError::NotFound)?;
            let mut results = BTreeMap::new();
            for recipient in recipients {
                let Some(load) = chat.assignments.get(recipient) else {
                    continue;
                };
                let mut recent_subjects = Vec::with_capacity(load.recent.len());
                for message in &load.recent {
                    let (_, row) = index
                        .conversations
                        .get(message)
                        .ok_or(ObjectError::InvalidData)?;
                    let Row::Original { text, .. } = row.as_ref() else {
                        return Err(ObjectError::InvalidData);
                    };
                    recent_subjects.push((
                        message.clone(),
                        text.chars()
                            .take(RecipientAssignments::SUBJECT_CHARS)
                            .collect(),
                    ));
                }
                let mut active_inputs: Vec<_> = load
                    .open
                    .values()
                    .rev()
                    .take(RecipientAssignments::RECENT)
                    .cloned()
                    .collect();
                active_inputs.reverse();
                results.insert(
                    recipient.clone(),
                    RecipientAssignments {
                        last_position: load.last,
                        assignment_count: load.total,
                        active_count: load.open.len(),
                        active_inputs,
                        recent_subjects,
                    },
                );
            }
            Ok(results)
        })
    }
    pub(super) fn conversation(&self, message: &ObjectId) -> Option<ObjectId> {
        self.0
            .with(|s| s.conversations.get(message).map(|(chat, _)| chat.clone()))
    }
    pub(super) fn input(&self, id: &ObjectId) -> Option<Handoff> {
        self.0
            .with(|s| s.inputs.get(id).map(|(_, handoff)| handoff.clone()))
    }
    // A reconnect can observe a typed row between the store write and its
    // publication. Catch up from the indexed head; concurrent observations
    // of the same new version are idempotent.
    pub(super) fn refresh(
        &self,
        store: &dyn ObjectStore,
        id: &ObjectId,
    ) -> Result<(), ObjectError> {
        let (indexed, history) = self.inspect(id, |c| (c.head, c.rows.clone()))?;
        let head = store.latest_version(id)?;
        for version in indexed..head {
            let version = version + 1;
            let pin = store.retain_version(&ObjectVersion {
                id: id.clone(),
                version,
            })?;
            let record = pin.read()?;
            let row: Row = decode(CHAT, &record.data.bytes)?;
            let mut pins = row.pin_references(store)?;
            pins.push(pin);
            self.0.with(|index| {
                if !index
                    .chats
                    .get(id)
                    .is_some_and(|c| Arc::ptr_eq(&c.rows, &history))
                {
                    return Err(ObjectError::NotFound);
                }
                index.apply(id, version, row, pins);
                Ok(())
            })?;
        }
        Ok(())
    }
    pub(super) fn prefix(
        &self,
        id: &ObjectId,
    ) -> Result<(RowCursor, Option<ObjectVersion>), ObjectError> {
        self.inspect(id, |chat| {
            let end = chat.rows.rows.with(|rows| rows.len());
            (
                RowCursor {
                    history: chat.rows.clone(),
                    range: 0..end,
                },
                chat.selected.clone(),
            )
        })
    }

    pub(super) fn rows(&self, id: &ObjectId) -> Result<Vec<Row>, ObjectError> {
        // Pin the end of this immutable prefix. Clone row payloads outside
        // the lock, gathering handles in bounded sections for long histories.
        let (history, len) = self.inspect(id, |c| {
            (c.rows.clone(), c.rows.rows.with(|rows| rows.len()))
        })?;
        let mut rows = Vec::with_capacity(len);
        for first in (0..len).step_by(64) {
            let section = history
                .rows
                .with(|rows| rows[first..len.min(first + 64)].to_vec());
            rows.extend(section.into_iter().map(|row| (*row).clone()));
        }
        Ok(rows)
    }
}
