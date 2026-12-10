use super::{MemoryHistory, MemoryState, MemoryVersionRow, ParkedRecord};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Weak,
};
use core::mem;
use iface_object::{ObjectId, Version};
use iface_platform::Locked;

pub(super) const SHARDS: usize = 16;
pub(super) type Mask = u16;
pub(super) const ALL: Mask = Mask::MAX;

pub(super) fn index(id: &ObjectId) -> usize {
    ((id.random ^ (id.random >> 64)) as usize) & (SHARDS - 1)
}

pub(super) fn bit(id: &ObjectId) -> Mask {
    1 << index(id)
}

type Archive = (Version, ParkedRecord);

pub(super) enum StoredHistory {
    Full(MemoryHistory),
    One(Archive),
    Several(Box<[Archive]>),
}

pub(super) enum Row<'a> {
    Full(&'a MemoryVersionRow),
    Archived(MemoryVersionRow),
}

impl core::ops::Deref for Row<'_> {
    type Target = MemoryVersionRow;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Full(r) => r,
            Self::Archived(r) => r,
        }
    }
}

impl StoredHistory {
    fn archived(&self) -> &[Archive] {
        match self {
            Self::One(row) => core::slice::from_ref(row),
            Self::Several(rows) => rows,
            Self::Full(_) => &[],
        }
    }

    fn unpack((version, record): &Archive) -> MemoryVersionRow {
        MemoryVersionRow {
            version: *version,
            data: Weak::new(),
            resident: None,
            cold: None,
            parked: Some(record.clone()),
        }
    }

    pub(super) fn row(&self, version: Option<Version>) -> Option<Row<'_>> {
        if let Self::Full(history) = self {
            return history.row(version).map(Row::Full);
        }
        let rows = self.archived();
        let record = match version {
            None => rows.last()?,
            Some(v) => &rows[rows.binary_search_by_key(&v, |r| r.0).ok()?],
        };
        Some(Row::Archived(Self::unpack(record)))
    }

    pub(super) fn head(&self) -> Option<Version> {
        match self {
            Self::Full(h) => (!h.deleted && h.next_version != 0).then_some(h.next_version),
            _ => self.archived().last().map(|r| r.0),
        }
    }

    fn expand(&mut self) -> &mut MemoryHistory {
        if !matches!(self, Self::Full(_)) {
            *self = Self::Full(MemoryHistory {
                next_version: self.head().expect("nonempty archive"),
                versions: self.archived().iter().map(Self::unpack).collect(),
                deleted: false,
                generation: Default::default(),
            });
        }
        let Self::Full(h) = self else { unreachable!() };
        h
    }

    // A parked row with a live VersionHandle must keep its weak identity.
    // Rows backed by an Agent image also retain the owner and block graph.
    fn pack(&mut self) {
        let Self::Full(h) = self else { return };
        if h.deleted
            || h.versions
                .last()
                .is_none_or(|r| r.version != h.next_version)
            || !h.versions.iter().all(|r| {
                r.parked.is_some()
                    && r.resident.is_none()
                    && r.cold.is_none()
                    && r.data.strong_count() == 0
            })
        {
            return;
        }
        let mut archives = mem::take(&mut h.versions)
            .into_iter()
            .map(|row| (row.version, row.parked.expect("verified record")));
        *self = if archives.len() == 1 {
            Self::One(archives.next().unwrap())
        } else {
            Self::Several(archives.collect())
        };
    }
    pub(super) fn usage(&self) -> (usize, usize) {
        let extra = match self {
            Self::Full(h) => h.versions.capacity() * size_of::<MemoryVersionRow>(),
            Self::One(_) => 0,
            Self::Several(rows) => core::mem::size_of_val(&**rows),
        };
        (
            size_of::<u128>() + size_of::<Self>() + extra,
            self.archived().len(),
        )
    }
}

// Intern a kind once per shard. The full 128-bit identity is still the key
// within that kind, including for types registered after boot.
#[derive(Default)]
struct Table {
    kinds: BTreeMap<String, BTreeMap<u128, StoredHistory>>,
    common_agents: Option<Box<IdenticalAgents>>,
}

// Archived identities can point at the same revision on disk. Store that
// revision once on each shard while retaining a distinct key for every agent.
struct IdenticalAgents {
    row: StoredHistory,
    members: BTreeSet<u128>,
}

impl Table {
    fn detach(&mut self, id: &ObjectId) -> Option<Archive> {
        if id.kind != "agent" {
            return None;
        }
        let agents = self.common_agents.as_mut()?;
        if !agents.members.remove(&id.random) {
            return None;
        }
        let row = agents.row.archived()[0].clone();
        if agents.members.is_empty() {
            self.common_agents = None;
        }
        Some(row)
    }

    fn private_rows(&mut self, kind: &str) -> &mut BTreeMap<u128, StoredHistory> {
        if !self.kinds.contains_key(kind) {
            self.kinds.insert(kind.into(), BTreeMap::new());
        }
        self.kinds.get_mut(kind).unwrap()
    }

    fn materialize(&mut self, id: &ObjectId) {
        if let Some(archive) = self.detach(id) {
            self.private_rows(&id.kind)
                .insert(id.random, StoredHistory::One(archive));
        }
    }

    fn remove_private(&mut self, id: &ObjectId) {
        if let Some(rows) = self.kinds.get_mut(id.kind.as_str()) {
            rows.remove(&id.random);
            if rows.is_empty() {
                self.kinds.remove(id.kind.as_str());
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Histories([Table; SHARDS]);

impl Histories {
    pub(super) fn stored(&self, id: &ObjectId) -> Option<&StoredHistory> {
        let table = &self.0[index(id)];
        if id.kind == "agent"
            && let Some(agents) = &table.common_agents
            && agents.members.contains(&id.random)
        {
            return Some(&agents.row);
        }
        table.kinds.get(id.kind.as_str())?.get(&id.random)
    }
    pub(super) fn hot(&self, id: &ObjectId) -> Option<&MemoryHistory> {
        match self.0[index(id)].kinds.get(id.kind.as_str())?.get(&id.random)? {
            StoredHistory::Full(history) => Some(history),
            _ => None,
        }
    }
    pub(super) fn row(&self, id: &ObjectId, version: Option<Version>) -> Option<Row<'_>> {
        let stored = self.stored(id)?;
        stored.head()?;
        stored.row(version)
    }
    pub(super) fn get_mut(&mut self, id: &ObjectId) -> Option<&mut MemoryHistory> {
        let table = &mut self.0[index(id)];
        table.materialize(id);
        Some(table.kinds.get_mut(id.kind.as_str())?.get_mut(&id.random)?.expand())
    }
    pub(super) fn get_or_create(&mut self, id: &ObjectId) -> &mut MemoryHistory {
        let table = &mut self.0[index(id)];
        table.materialize(id);
        table
            .private_rows(&id.kind)
            .entry(id.random)
            .or_insert_with(|| StoredHistory::Full(MemoryHistory::default()))
            .expand()
    }
    pub(super) fn pack(&mut self, id: &ObjectId) {
        let table = &mut self.0[index(id)];
        let Some(row) = table
            .kinds
            .get_mut(id.kind.as_str())
            .and_then(|rows| rows.get_mut(&id.random))
        else {
            return;
        };
        row.pack();
        if id.kind != "agent" {
            return;
        }
        let StoredHistory::One(archive) = row else {
            return;
        };
        let agents = table.common_agents.get_or_insert_with(|| {
            Box::new(IdenticalAgents {
                row: StoredHistory::One(archive.clone()),
                members: BTreeSet::new(),
            })
        });
        let template = &agents.row.archived()[0];
        if template.0 == archive.0 && template.1.same_extent(&archive.1) {
            agents.members.insert(id.random);
            table.remove_private(id);
        }
    }
    pub(super) fn archived_bytes(&self, id: &ObjectId) -> Option<usize> {
        let stored = self.stored(id)?;
        if matches!(stored, StoredHistory::Full(_)) {
            return None;
        }
        Some(stored.archived().iter().map(|r| r.1.bytes).sum())
    }
    pub(super) fn remove(&mut self, id: &ObjectId) {
        let table = &mut self.0[index(id)];
        if table.detach(id).is_none() {
            table.remove_private(id);
        }
    }
    pub(super) fn kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = (u128, Version)> + 'a {
        self.0.iter().flat_map(move |table| {
            let own = table
                .kinds
                .get(kind)
                .into_iter()
                .flatten()
                .filter_map(|(&id, history)| Some((id, history.head()?)));
            let shared = table
                .common_agents
                .iter()
                .filter(move |_| kind == "agent")
                .flat_map(|agents| {
                    agents
                        .members
                        .iter()
                        .map(|&id| (id, agents.row.archived()[0].0))
                });
            own.chain(shared)
        })
    }

    pub(super) fn shared_agents_usage(&self) -> (usize, usize) {
        self.0.iter().filter_map(|t| t.common_agents.as_ref()).fold(
            (0, 0),
            |(versions, bytes), agents| {
                let members = agents.members.len();
                (
                    versions + members,
                    bytes + size_of::<IdenticalAgents>() + members * size_of::<u128>(),
                )
            },
        )
    }

    // Attribute shared payloads to the first owning kind in object order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &StoredHistory, usize)> {
        let mut cursors = self.0.each_ref().map(|table| {
            table
                .kinds
                .iter()
                .flat_map(|(kind, rows)| {
                    rows.iter().enumerate().map(move |(i, (n, h))| {
                        (
                            (kind.as_str(), *n),
                            h,
                            if i == 0 {
                                kind.capacity() + size_of::<String>() + size_of_val(rows)
                            } else {
                                0
                            },
                        )
                    })
                })
                .peekable()
        });
        core::iter::from_fn(move || {
            let best = cursors
                .iter_mut()
                .enumerate()
                .filter_map(|(i, c)| c.peek().map(|r| (r.0, i)))
                .min()?
                .1;
            let ((kind, _), row, bytes) = cursors[best].next()?;
            Some((kind, row, bytes))
        })
    }
}

// The coordinator serializes graph changes. It borrows just the participating
// version tables in index order. A one-object operation holding a shard never
// acquires the coordinator or invokes a page-in handler.
pub(super) fn transaction<T, F: FnOnce(&mut MemoryState) -> T, L: Locked<MemoryState>>(
    shards: &[L],
    state: &mut MemoryState,
    mask: Mask,
    op: F,
) -> T {
    if mask == 0 || shards.is_empty() {
        return op(state);
    }
    let i = mask.trailing_zeros() as usize;
    shards[i].with(|shard| {
        let mut borrowed = Borrowed { state, shard, i };
        borrowed.exchange();
        transaction(shards, borrowed.state, mask & (mask - 1), op)
    })
}

struct Borrowed<'a> {
    state: &'a mut MemoryState,
    shard: &'a mut MemoryState,
    i: usize,
}

impl Borrowed<'_> {
    fn exchange(&mut self) {
        mem::swap(
            &mut self.state.histories.0[self.i],
            &mut self.shard.histories.0[self.i],
        );
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        self.exchange();
    }
}
