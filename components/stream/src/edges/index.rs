//! Immutable per-version overlays. A leaf holds at most twelve edited keys. Branches
//! test distinct nibbles of the fragment/exit key, so an edit copies only its paths.
use super::{EdgeDelta, EdgeTable};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::any::Any;
use iface_object::{ContentHash, LinkedBlocks, ObjectError, ObjectStore};

const LEAF_KEYS: usize = 12;
// A 32-byte fragment hash plus a five-byte ordinal (member=0, exit=n+1).
const DIGITS: usize = 74;
const BRANCH: &[u8; 4] = b"FLN1";

type Pins = Vec<Arc<dyn Any + Send + Sync>>;

#[derive(Clone)]
enum Entries {
    Leaf(EdgeDelta),
    Branch(u8, BTreeMap<u8, Arc<Node>>),
}

pub(crate) struct Node {
    pub(crate) hash: ContentHash,
    entries: Entries,
}

fn digit(hash: ContentHash, ordinal: u64, at: usize) -> u8 {
    let index = at / 2;
    let ordinal = ordinal.to_le_bytes();
    // Low-order exit bits distribute the exits of a single fragment too. The
    // suffix preserves the entire ordinal, making this transformation reversible.
    let byte = if index < 32 {
        hash.0[index] ^ ordinal[index % 5]
    } else {
        ordinal[index - 32]
    };
    (byte >> (4 * (at % 2))) & 15
}

impl EdgeDelta {
    fn groups(self, at: u8) -> BTreeMap<u8, Self> {
        let mut groups: BTreeMap<u8, Self> = BTreeMap::new();
        for &hash in self.members.keys() {
            groups
                .entry(digit(hash, 0, at.into()))
                .or_default()
                .members
                .insert(hash, ());
        }
        for (&edge, &target) in self.targets.iter() {
            let tag = digit(edge.fragment, u64::from(edge.number) + 1, at.into());
            groups.entry(tag).or_default().targets.insert(edge, target);
        }
        groups
    }

    fn split_digit(&self) -> Option<u8> {
        if self.members.len() + self.targets.len() <= LEAF_KEYS {
            return None;
        }
        let keys = self.members.keys().map(|h| (*h, 0)).chain(
            self.targets
                .keys()
                .map(|e| (e.fragment, u64::from(e.number) + 1)),
        );
        let first = keys.clone().next()?;
        (0..DIGITS)
            .find(|&at| {
                let tag = digit(first.0, first.1, at);
                keys.clone()
                    .any(|(hash, ordinal)| digit(hash, ordinal, at) != tag)
            })
            .map(|i| i as u8)
    }
}

impl Node {
    pub(crate) fn update(
        previous: Option<&Arc<Node>>,
        mut delta: EdgeDelta,
        store: &dyn LinkedBlocks,
        pins: &mut Pins,
    ) -> Result<Arc<Node>, ObjectError> {
        let (at, mut children) = match previous.map(|n| &n.entries) {
            Some(Entries::Branch(at, children)) => (*at, children.clone()),
            leaf => {
                if let Some(Entries::Leaf(old)) = leaf {
                    let mut merged = old.clone();
                    merged.overlay(&delta);
                    delta = merged;
                }
                let Some(at) = delta.split_digit() else {
                    let bodies: Vec<_> = delta.body_hashes().collect();
                    let (hash, pin) = store.put_linked_block_pinned(&delta.encode(0)?, &bodies)?;
                    pins.push(pin);
                    return Ok(Arc::new(Node {
                        hash,
                        entries: Entries::Leaf(delta),
                    }));
                };
                (at, BTreeMap::new())
            }
        };
        for (tag, part) in delta.groups(at) {
            let child = Self::update(children.get(&tag), part, store, pins)?;
            children.insert(tag, child);
        }
        let mut bytes = Vec::with_capacity(5 + children.len() * 33);
        bytes.extend_from_slice(BRANCH);
        bytes.push(at);
        let mut roots = Vec::with_capacity(children.len());
        for (&tag, child) in &children {
            bytes.push(tag);
            bytes.extend_from_slice(&child.hash.0);
            roots.push(child.hash);
        }
        let (hash, pin) = store.put_linked_block_pinned(&bytes, &roots)?;
        pins.push(pin);
        Ok(Arc::new(Node {
            hash,
            entries: Entries::Branch(at, children),
        }))
    }
}

pub(crate) fn materialize(
    store: &dyn ObjectStore,
    root: ContentHash,
    table: &mut EdgeTable,
) -> Result<(), ObjectError> {
    let mut pending = alloc::vec![(root, 0)];
    while let Some((hash, depth)) = pending.pop() {
        let bytes = store.get_block(hash)?;
        if let Some(branch) = bytes.strip_prefix(BRANCH) {
            let (&at, rows) = branch.split_first().ok_or(ObjectError::InvalidData)?;
            let (rows, tail) = rows.as_chunks::<33>();
            if depth >= DIGITS
                || usize::from(at) >= DIGITS
                || !tail.is_empty()
                || !(2..=16).contains(&rows.len())
            {
                return Err(ObjectError::InvalidData);
            }
            let mut seen = 0u16;
            for row in rows {
                let tag = row[0];
                if tag >= 16 || seen & (1 << tag) != 0 {
                    return Err(ObjectError::InvalidData);
                }
                seen |= 1 << tag;
                pending.push((ContentHash(row[1..].try_into().unwrap()), depth + 1));
            }
        } else {
            table.stage(EdgeDelta::decode(&bytes)?);
        }
    }
    Ok(())
}
