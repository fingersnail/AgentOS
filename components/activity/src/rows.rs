//! The scheduler owns the ready order and reverse wait index. Activity records,
//! including outgoing dependency edges, live in independent ID shards.
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::ops::Index;
use iface_object::ObjectId;
use iface_platform::Locked;

use crate::scheduler::{ActivityState, Entry};

pub(super) const SHARDS: usize = 16;
pub(super) type Mask = u16;
pub(super) const ALL: Mask = Mask::MAX;

pub(super) fn index(id: &ObjectId) -> usize {
    number_index(id.random)
}

pub(super) fn number_index(number: u128) -> usize {
    let mixed = number ^ (number >> 64);
    mixed as usize & (SHARDS - 1)
}

pub(super) fn bit(id: &ObjectId) -> Mask {
    1 << index(id)
}

fn owner_bit(number: u128) -> u64 {
    1 << ((number ^ (number >> 64)) as u64 & 63)
}

// All stored IDs are allocated by the dispatcher with the same kind. Check
// that kind once at lookup and compare only the random part inside the tree.
pub(super) const KIND: &str = "activity";
#[derive(Clone, Copy)]
pub(super) struct RowKey {
    pub number: u128,
    slot: usize,
}

enum Slot {
    Occupied(u128, Entry),
    Free(Option<usize>),
}

#[derive(Default)]
struct Shard {
    // A prepared activity arrives already boxed. Keeping one such row here
    // permits a bounded handoff even when the packed index would have to grow.
    direct: Option<(u128, Box<Entry>)>,
    numbers: BTreeMap<u128, usize>,
    slots: Vec<Slot>,
    // A clear bit rules out an ordinary row for this owner. A collision or
    // a removed row only causes a scan. The separate prepared row is always checked.
    slot_owners: u64,
    free: Option<usize>,
    // Yield, claim and resume commonly revisit one packed row. A free or
    // compacted slot must still match the requested activity's full number.
    recent_slot: usize,
}

impl Shard {
    // A short-lived root is often the only ordinary activity in this shard.
    // Its slot is already a complete lookup key. Build the separate number
    // index only when a second ordinary row arrives.
    fn single(&self) -> Option<(u128, &Entry)> {
        if self.numbers.is_empty()
            && let [Slot::Occupied(number, entry)] = &self.slots[..]
        {
            return Some((*number, entry));
        }
        None
    }

    fn direct_matches(&self, number: u128) -> bool {
        self.direct.as_ref().is_some_and(|(id, _)| *id == number)
    }

    fn key(&self, number: u128) -> Option<RowKey> {
        if self.direct_matches(number) {
            return Some(RowKey {
                number,
                slot: usize::MAX,
            });
        }
        let recent = if self.numbers.is_empty() {
            0
        } else {
            self.recent_slot
        };
        let slot = match self.slots.get(recent) {
            Some(Slot::Occupied(id, _)) if *id == number => recent,
            _ => *self.numbers.get(&number)?,
        };
        Some(RowKey { number, slot })
    }

    fn position(&self, key: RowKey) -> Option<usize> {
        match self.slots.get(key.slot) {
            Some(Slot::Occupied(number, _)) if *number == key.number => Some(key.slot),
            // A sparse shard may have been compacted since this ticket was
            // issued. The full activity number still identifies the same row.
            _ => self.numbers.get(&key.number).copied(),
        }
    }

    fn read(&self, key: RowKey) -> Option<&Entry> {
        if key.slot == usize::MAX {
            return self
                .direct
                .as_ref()
                .filter(|(n, _)| *n == key.number)
                .map(|(_, e)| e.as_ref());
        }
        let Slot::Occupied(_, entry) = &self.slots[self.position(key)?] else {
            unreachable!()
        };
        Some(entry)
    }

    fn insert(&mut self, number: u128, entry: Entry) {
        let bit = owner_bit(entry.owner_number);
        if self.slots.is_empty() {
            self.slot_owners = bit;
            self.slots = alloc::vec![Slot::Occupied(number, entry)];
            return;
        }
        self.slot_owners |= bit;
        if let Some((first, _)) = self.single() {
            if first == number {
                self.slots[0] = Slot::Occupied(number, entry);
                return;
            }
            self.numbers.insert(first, 0);
        }
        let row = self.numbers.entry(number).or_insert_with(|| {
            if let Some(i) = self.free {
                let Slot::Free(next) = self.slots[i] else {
                    unreachable!()
                };
                self.free = next;
                i
            } else {
                self.slots.push(Slot::Free(None));
                self.slots.len() - 1
            }
        });
        self.slots[*row] = Slot::Occupied(number, entry);
    }

    fn remove(&mut self, number: u128) -> Option<Entry> {
        if self.direct_matches(number) {
            return self.direct.take().map(|(_, entry)| *entry);
        }
        if let Some((first, _)) = self.single() {
            if first != number {
                return None;
            }
            let Some(Slot::Occupied(_, entry)) = core::mem::take(&mut self.slots).pop() else {
                unreachable!()
            };
            return Some(entry);
        }
        let i = self.numbers.remove(&number)?;
        let Slot::Occupied(_, entry) =
            core::mem::replace(&mut self.slots[i], Slot::Free(self.free))
        else {
            unreachable!()
        };
        self.free = Some(i);
        if self.numbers.is_empty() {
            self.free = None;
            // Packed slots reserve space for whole entries. A drained shard
            // releases its high-water allocation as soon as its last row retires.
            self.slots = Vec::new();
        } else if self.slots.len() > 32 && self.numbers.len() <= self.slots.len() / 4 {
            let mut packed = Vec::with_capacity(self.numbers.len());
            self.slot_owners = 0;
            for row in self.slots.drain(..) {
                if let Slot::Occupied(number, entry) = &row {
                    self.slot_owners |= owner_bit(entry.owner_number);
                    *self.numbers.get_mut(number).expect("live activity") = packed.len();
                    packed.push(row);
                }
            }
            self.slots = packed;
            self.free = None;
        }
        Some(entry)
    }
}

#[derive(Default)]
pub(super) struct Rows([Shard; SHARDS]);

impl Rows {
    pub(super) fn vacant_direct(
        &mut self,
        number: u128,
    ) -> Option<&mut Option<(u128, Box<Entry>)>> {
        let shard = &mut self.0[number_index(number)];
        (shard.direct.is_none() && shard.key(number).is_none())
            .then_some(&mut shard.direct)
    }

    pub fn get(&self, id: &ObjectId) -> Option<&Entry> {
        self.at(self.key(id)?)
    }

    pub fn key(&self, id: &ObjectId) -> Option<RowKey> {
        if id.kind != KIND {
            return None;
        }
        self.number_key(id.random)
    }

    pub fn number_key(&self, number: u128) -> Option<RowKey> {
        self.0[number_index(number)].key(number)
    }

    pub fn at(&self, key: RowKey) -> Option<&Entry> {
        self.0[number_index(key.number)].read(key)
    }

    pub fn at_mut(&mut self, key: RowKey) -> Option<&mut Entry> {
        let shard = &mut self.0[number_index(key.number)];
        if key.slot == usize::MAX {
            return shard
                .direct
                .as_mut()
                .filter(|(n, _)| *n == key.number)
                .map(|(_, e)| e.as_mut());
        }
        let position = shard.position(key)?;
        shard.recent_slot = position;
        let Slot::Occupied(_, entry) = &mut shard.slots[position] else {
            unreachable!()
        };
        Some(entry)
    }

    pub fn get_mut(&mut self, id: &ObjectId) -> Option<&mut Entry> {
        self.at_mut(self.key(id)?)
    }

    pub fn insert(&mut self, id: &ObjectId, entry: Entry) {
        debug_assert_eq!(id.kind, KIND);
        self.0[index(id)].insert(id.random, entry);
    }

    pub fn remove(&mut self, id: &ObjectId) -> Option<Entry> {
        if id.kind != KIND {
            return None;
        }
        self.0[index(id)].remove(id.random)
    }

    #[cfg(test)]
    pub(super) fn reserved_slots(&self) -> usize {
        self.0.iter().map(|shard| shard.slots.capacity()).sum()
    }

    pub fn len(&self) -> usize {
        self.0
            .iter()
            .map(|s| {
                s.numbers.len() + usize::from(s.single().is_some()) + usize::from(s.direct.is_some())
            })
            .sum()
    }

    pub(super) fn possible_owner_rows(&self, index: usize, owner: u128) -> impl Iterator<Item = &Entry> {
        let shard = &self.0[index];
        let slots = if shard.slot_owners & owner_bit(owner) != 0 {
            shard.slots.as_slice()
        } else {
            &[]
        };
        shard.direct.iter().map(|(_, entry)| entry.as_ref()).chain(
            slots.iter().filter_map(|slot| match slot {
                Slot::Occupied(_, entry) => Some(entry),
                Slot::Free(_) => None,
            }),
        )
    }

    pub fn values(&self) -> impl Iterator<Item = &Entry> {
        self.0.iter().flat_map(|s| {
            s.numbers
                .iter()
                .map(|(&number, &slot)| s.read(RowKey { number, slot }).expect("indexed activity"))
                .chain(s.single().map(|(_, entry)| entry))
                .chain(s.direct.iter().map(|(_, entry)| entry.as_ref()))
        })
    }
}

impl Index<&ObjectId> for Rows {
    type Output = Entry;
    fn index(&self, id: &ObjectId) -> &Entry {
        self.get(id).expect("known activity")
    }
}

// Lend the shard indices to the transaction. Unwinding returns each index
// to its owning lock before that lock is released.
struct Loan<'a> {
    coordinator: &'a mut ActivityState,
    shard: &'a mut ActivityState,
    index: usize,
}

impl Loan<'_> {
    fn exchange(&mut self) {
        core::mem::swap(
            &mut self.coordinator.records.0[self.index],
            &mut self.shard.records.0[self.index],
        );
    }
}

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        self.exchange();
    }
}

pub(super) fn transaction<L: Locked<ActivityState>, R>(
    shards: &[L],
    coordinator: &mut ActivityState,
    mask: Mask,
    op: impl FnOnce(&mut ActivityState) -> R,
) -> R {
    if shards.is_empty() || mask == 0 {
        return op(coordinator);
    }
    // The index lock always comes first, then the indicated ID shards in
    // ascending order. Single-record readers never acquire the index lock.
    let index = mask.trailing_zeros() as usize;
    shards[index].with(|shard| {
        let mut loan = Loan {
            coordinator,
            shard,
            index,
        };
        loan.exchange();
        transaction(shards, loan.coordinator, mask & (mask - 1), op)
    })
}
