//! Each flow owns its edge table. Code hashes and the associated exit counts
//! are immutable. Edits stage in order; a boundary makes the batch visible.

mod changes;
pub(crate) mod index;
use changes::Changes;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use iface_object::{ContentHash, ObjectError};
use iface_stream::{Edit, Exit, StreamError, Target};

#[derive(Clone, Debug)]
pub struct EdgeTable {
    entry: ContentHash,
    members: BTreeMap<ContentHash, u64>,
    edges: BTreeMap<Exit, StagedTarget>,
    batch: u64,
    pending: bool,
}

#[derive(Clone, Debug)]
struct StagedTarget {
    batch: u64,
    previous: Option<Target>,
    projected: Target,
}

impl StagedTarget {
    fn published(target: Target) -> Self {
        Self {
            batch: 0,
            previous: None,
            projected: target,
        }
    }
}

/// The projected changes made by a single accepted provider operation. Each
/// newly admitted exit has a row, so replay is bounded by the record size.
#[derive(Clone, Default)]
pub(crate) struct EdgeDelta {
    members: Changes<ContentHash, ()>,
    targets: Changes<Exit, Target>,
}

impl EdgeDelta {
    pub(crate) fn body_hashes(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.members.keys().copied()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn changed_sources(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.targets.keys().map(|exit| exit.fragment)
    }

    pub(crate) fn len(&self) -> usize {
        self.members.len() + self.targets.len()
    }

    pub(crate) fn reset_from(&mut self, prior: &Self) {
        self.members.reset_from(&prior.members);
        self.targets.reset_from(&prior.targets);
    }

    pub(crate) fn overlay(&mut self, newer: &Self) {
        for &hash in newer.members.keys() { self.members.insert(hash, ()); }
        for (&edge, &target) in newer.targets.iter() { self.targets.insert(edge, target); }
    }

    fn target(&self, table: &EdgeTable, edge: Exit) -> Result<Target, StreamError> {
        self.targets
            .get(&edge)
            .copied()
            .map_or_else(|| table.projected(edge), Ok)
    }

    pub(crate) fn admit(&mut self, table: &EdgeTable, hash: ContentHash, count: u32) {
        if !table.members.contains_key(&hash) && self.members.insert(hash, ()).is_none() {
            for number in 0..count {
                self.targets.insert(
                    Exit {
                        fragment: hash,
                        number,
                    },
                    Target::Open,
                );
            }
        }
    }

    pub(crate) fn encode(&self, base: u64) -> Result<Vec<u8>, ObjectError> {
        let mut bytes = Vec::with_capacity(16 + self.members.len() * 32 + self.targets.len() * 69);
        self.encode_into(base, &mut bytes)?;
        Ok(bytes)
    }

    pub(crate) fn encode_into(&self, base: u64, bytes: &mut Vec<u8>) -> Result<(), ObjectError> {
        let count = u32::try_from(self.members.len()).map_err(|_| ObjectError::InvalidData)?;
        bytes.extend_from_slice(b"FLD1");
        bytes.extend_from_slice(&base.to_le_bytes());
        bytes.extend_from_slice(&count.to_le_bytes());
        for hash in self.members.keys() {
            bytes.extend_from_slice(&hash.0);
        }
        for (edge, target) in self.targets.iter() {
            bytes.extend_from_slice(&edge.fragment.0);
            bytes.extend_from_slice(&edge.number.to_le_bytes());
            encode_target(bytes, *target);
        }
        Ok(())
    }

    pub(crate) fn decode(mut bytes: &[u8]) -> Result<Self, ObjectError> {
        if &take::<4>(&mut bytes)? != b"FLD1" {
            return Err(ObjectError::InvalidData);
        }
        take::<8>(&mut bytes)?; // Base version in FLD1; the manifest orders the blocks.
        let mut delta = Self::default();
        for _ in 0..u32::from_le_bytes(take(&mut bytes)?) {
            if delta.members.insert(ContentHash(take(&mut bytes)?), ()).is_some() {
                return Err(ObjectError::InvalidData);
            }
        }
        while !bytes.is_empty() {
            let edge = Exit {
                fragment: ContentHash(take(&mut bytes)?),
                number: u32::from_le_bytes(take(&mut bytes)?),
            };
            if delta
                .targets
                .insert(edge, decode_target(&mut bytes)?)
                .is_some()
            {
                return Err(ObjectError::InvalidData);
            }
        }
        Ok(delta)
    }
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], ObjectError> {
    let (v, rest) = input.split_first_chunk().ok_or(ObjectError::InvalidData)?;
    *input = rest;
    Ok(*v)
}

fn encode_target(bytes: &mut Vec<u8>, target: Target) {
    match target {
        Target::Open => bytes.push(0),
        Target::End => bytes.push(1),
        Target::Fragment(to) => {
            bytes.push(2);
            bytes.extend_from_slice(&to.0);
        }
    }
}

fn decode_target(bytes: &mut &[u8]) -> Result<Target, ObjectError> {
    match take::<1>(bytes)?[0] {
        0 => Ok(Target::Open),
        1 => Ok(Target::End),
        2 => Ok(Target::Fragment(ContentHash(take(bytes)?))),
        _ => Err(ObjectError::InvalidData),
    }
}

impl EdgeTable {
    pub(crate) fn body_hashes(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.members.keys().copied()
    }

    pub fn new(entry: ContentHash, exits: u32) -> Self {
        Self {
            entry,
            members: BTreeMap::from([(entry, 0)]),
            edges: (0..exits)
                .map(|number| {
                    (
                        Exit {
                            fragment: entry,
                            number,
                        },
                        StagedTarget::published(Target::Open),
                    )
                })
                .collect(),
            batch: 1,
            pending: false,
        }
    }

    pub(crate) fn route_sizes(&self) -> (usize, usize) {
        (self.members.len(), self.edges.len())
    }

    pub fn entry(&self) -> ContentHash {
        self.entry
    }

    pub fn contains(&self, fragment: ContentHash) -> bool {
        self.members
            .get(&fragment)
            .is_some_and(|&batch| batch != self.batch)
    }

    pub fn target(&self, edge: Exit) -> Result<Target, StreamError> {
        self.edges
            .get(&edge)
            .and_then(|row| {
                if row.batch == self.batch {
                    row.previous
                } else {
                    Some(row.projected)
                }
            })
            .ok_or(StreamError::InvalidEdge)
    }

    fn projected(&self, edge: Exit) -> Result<Target, StreamError> {
        self.edges
            .get(&edge)
            .map(|row| row.projected)
            .ok_or(StreamError::InvalidEdge)
    }

    /// Admit an edit against all preceding edits, without changing the edge
    /// visible to a running fragment. Validation finishes before any mutation.
    pub fn enqueue(
        &mut self,
        edit: &Edit,
        exits_of: impl Fn(ContentHash) -> Option<u32>,
    ) -> Result<(), StreamError> {
        let mut delta = EdgeDelta::default();
        self.plan(&mut delta, edit, exits_of)?;
        self.stage(delta);
        Ok(())
    }

    pub(crate) fn plan(
        &self,
        delta: &mut EdgeDelta,
        edit: &Edit,
        exits_of: impl Fn(ContentHash) -> Option<u32>,
    ) -> Result<(), StreamError> {
        let (edge, to, onward) = match *edit {
            Edit::Append { edge, fragment } => {
                if delta.target(self, edge)? != Target::Open {
                    return Err(StreamError::Conflict);
                }
                (edge, Target::Fragment(fragment), None)
            }
            Edit::Replace { edge, fragment } => (edge, Target::Fragment(fragment), None),
            Edit::Redirect { edge, target } => {
                if !self.members.contains_key(&target) && delta.members.get(&target).is_none() {
                    return Err(StreamError::UnknownObject);
                }
                (edge, Target::Fragment(target), None)
            }
            Edit::Insert {
                edge,
                fragment,
                onward_exit,
            } => {
                let onward = Exit {
                    fragment,
                    number: onward_exit,
                };
                if onward == edge {
                    return Err(StreamError::InvalidEdge);
                }
                (edge, Target::Fragment(fragment), Some(onward))
            }
            Edit::Disconnect { edge, end } => {
                (edge, if end { Target::End } else { Target::Open }, None)
            }
        };
        let previous = delta.target(self, edge)?;
        if let Target::Fragment(fragment) = to {
            let count = exits_of(fragment).ok_or(StreamError::UnknownObject)?;
            if let Some(onward) = onward {
                if onward.number >= count {
                    return Err(StreamError::InvalidEdge);
                }
                // Reusing a content hash also reuses its named exits. Inserting
                // must not redirect an unrelated path out of that fragment.
                if let Ok(target) = delta.target(self, onward)
                    && target != Target::Open
                    && target != previous
                {
                    return Err(StreamError::Conflict);
                }
            }
            delta.admit(self, fragment, count);
            if let Some(onward) = onward {
                delta.targets.insert(onward, previous);
            }
        }
        delta.targets.insert(edge, to);
        Ok(())
    }

    pub(crate) fn stage(&mut self, delta: EdgeDelta) {
        self.pending |= !delta.is_empty();
        for &hash in delta.members.keys() {
            self.members.entry(hash).or_insert(self.batch);
        }
        for (&edge, &target) in delta.targets.iter() {
            let row = self.edges.entry(edge).or_insert(StagedTarget {
                batch: self.batch,
                previous: None,
                projected: target,
            });
            if row.batch != self.batch {
                row.previous = Some(row.projected);
                row.batch = self.batch;
            }
            row.projected = target;
        }
    }

    pub(crate) fn edits_pending(&self) -> bool {
        self.pending
    }

    pub fn apply_boundary(&mut self) {
        if !self.pending {
            return;
        }
        // Rows already carry both their old target and the FIFO projection.
        // Changing the epoch exposes every accepted edit at this one boundary.
        if self.batch == u64::MAX {
            self.members.values_mut().for_each(|batch| *batch = 0);
            self.edges.values_mut().for_each(|row| row.batch = 0);
            self.batch = 0;
        }
        self.batch += 1;
        self.pending = false;
    }

    /// Encode the accepted edits, including those queued for the next boundary.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = b"FLW1".to_vec();
        bytes.extend_from_slice(&self.entry.0);
        for &hash in self.members.keys() {
            bytes.extend_from_slice(&hash.0);
            let from = Exit {
                fragment: hash,
                number: 0,
            };
            let to = Exit {
                fragment: hash,
                number: u32::MAX,
            };
            let length_at = bytes.len();
            bytes.extend_from_slice(&0u32.to_le_bytes());
            let mut count = 0u32;
            for (_, row) in self.edges.range(from..=to) {
                count += 1;
                encode_target(&mut bytes, row.projected);
            }
            bytes[length_at..length_at + 4].copy_from_slice(&count.to_le_bytes());
        }
        bytes
    }

    pub(crate) fn decode(mut bytes: &[u8]) -> Result<Self, ObjectError> {
        if &take::<4>(&mut bytes)? != b"FLW1" {
            return Err(ObjectError::InvalidData);
        }
        let entry = ContentHash(take(&mut bytes)?);
        let mut graph = Self::new(entry, 0);
        graph.members.clear();
        while !bytes.is_empty() {
            let fragment = ContentHash(take(&mut bytes)?);
            if graph.members.insert(fragment, 0).is_some() {
                return Err(ObjectError::InvalidData);
            }
            for number in 0..u32::from_le_bytes(take(&mut bytes)?) {
                let target = decode_target(&mut bytes)?;
                graph
                    .edges
                    .insert(Exit { fragment, number }, StagedTarget::published(target));
            }
        }
        if !graph.contains(entry)
            || graph
                .edges
                .values()
                .any(|row| matches!(row.projected, Target::Fragment(h) if !graph.contains(h)))
        {
            return Err(ObjectError::InvalidData);
        }
        Ok(graph)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u8) -> ContentHash {
        ContentHash([n; 32])
    }
    fn edge(n: u8) -> Exit {
        Exit {
            fragment: h(n),
            number: 0,
        }
    }
    fn count(h: ContentHash) -> Option<u32> {
        (h.0[0] < 5).then_some(1)
    }

    #[test]
    fn edits_see_fifo_projection_and_only_become_visible_at_boundary() {
        let mut edges = EdgeTable::new(h(0), 1);
        let append = Edit::Append {
            edge: edge(0),
            fragment: h(1),
        };
        edges.enqueue(&append, count).unwrap();
        assert_eq!(edges.enqueue(&append, count), Err(StreamError::Conflict));
        edges
            .enqueue(
                &Edit::Replace {
                    edge: edge(0),
                    fragment: h(2),
                },
                count,
            )
            .unwrap();
        edges
            .enqueue(
                &Edit::Insert {
                    edge: edge(0),
                    fragment: h(3),
                    onward_exit: 0,
                },
                count,
            )
            .unwrap();
        edges
            .enqueue(
                &Edit::Redirect {
                    edge: edge(2),
                    target: h(1),
                },
                count,
            )
            .unwrap();
        edges
            .enqueue(
                &Edit::Disconnect {
                    edge: edge(1),
                    end: true,
                },
                count,
            )
            .unwrap();
        assert_eq!(edges.target(edge(0)), Ok(Target::Open));
        assert_eq!(edges.target(edge(3)), Err(StreamError::InvalidEdge));
        edges.apply_boundary();
        for (from, to) in [(0, 3), (3, 2), (2, 1)] {
            assert_eq!(edges.target(edge(from)), Ok(Target::Fragment(h(to))));
        }
        assert_eq!(edges.target(edge(1)), Ok(Target::End));
        edges
            .enqueue(
                &Edit::Disconnect {
                    edge: edge(1),
                    end: false,
                },
                count,
            )
            .unwrap();
        edges.apply_boundary();
        assert_eq!(edges.target(edge(1)), Ok(Target::Open));
    }

    #[test]
    fn rejected_insertion_or_unknown_target_leaves_both_edges_intact() {
        let mut edges = EdgeTable::new(h(0), 1);
        for change in [
            Edit::Insert {
                edge: edge(0),
                fragment: h(1),
                onward_exit: 1,
            },
            Edit::Insert {
                edge: edge(0),
                fragment: h(0),
                onward_exit: 0,
            },
            Edit::Replace {
                edge: edge(0),
                fragment: h(7),
            },
            Edit::Redirect {
                edge: edge(0),
                target: h(1),
            },
        ] {
            assert!(edges.enqueue(&change, count).is_err());
        }
        edges.apply_boundary();
        assert!(!edges.contains(h(1)));
        assert_eq!(edges.target(edge(0)), Ok(Target::Open));
    }
}
