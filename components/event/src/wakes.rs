//! Each recipient has one delivery partition for both enqueue and dequeue.
use super::{Delivery, Destination, ObjectId, Pending};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use core::hash::{Hash, Hasher};
use iface_event::{
    ReleaseWakePermit, WAKE_PARTITIONS, WakePermit, WakeReceiverNotice, wake_partition,
};
use iface_platform::Locked;
use smallvec::SmallVec;

// Only refused publishers use the registry. Keep it after the contiguous
// wake heads, outside the EventBus allocation and its normal publication path.
#[repr(C)]
pub(super) struct Heads {
    lanes: [AtomicU64; WAKE_PARTITIONS],
    pub(super) capacity: alloc::boxed::Box<dyn super::capacity::WaitService>,
}

impl Default for Heads {
    fn default() -> Self {
        Self {
            lanes: Default::default(),
            capacity: super::capacity::service(),
        }
    }
}

impl core::ops::Deref for Heads {
    type Target = [AtomicU64; WAKE_PARTITIONS];
    fn deref(&self) -> &Self::Target { &self.lanes }
}

// The common case is one unconsumed event. Semantic decisions can arrive out
// of order, so keep any additional events ordered by publication sequence.
#[derive(Default)]
struct DeliveryQueue {
    first: Option<(u64, Pending)>,
    later: BTreeMap<u64, Pending>,
    mergeable: BTreeMap<u64, SmallVec<[u64; 1]>>,
}

// FNV-1a indexes borrowed fields. Every bucket lookup checks the original
// fields in Pending::can_merge, including custom subscription kinds.
struct MergeHasher(u64);

impl Hasher for MergeHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

mod gates;
use gates::{SleepingOwners, WakeGate};

impl Pending {
    fn merge_key(&self) -> Option<u64> {
        (self.coalesce && self.undecided == 0).then(|| {
            let mut key = MergeHasher(0xcbf29ce484222325);
            (
                &self.event.kind,
                &self.event.source,
                &self.event.related,
                &self.accepted,
                self.unchecked_only,
            ).hash(&mut key);
            key.finish()
        })
    }
}

impl DeliveryQueue {
    fn len(&self) -> usize {
        self.later.len() + usize::from(self.first.is_some())
    }

    fn can_merge(&self, group: &Pending) -> bool {
        self.first
            .as_ref()
            .is_some_and(|(_, first)| first.can_merge(group))
            || self.matching_later(group).is_some()
    }

    fn matching_later(&self, group: &Pending) -> Option<u64> {
        if self.mergeable.is_empty() {
            return None;
        }
        self.mergeable.get(&group.merge_key()?)?.iter().copied()
            .find(|seq| self.later[seq].can_merge(group))
    }

    fn head(&self) -> Option<u64> {
        self.first.as_ref().map(|(n, _)| *n)
    }

    fn pop(&mut self) -> Option<(u64, Pending)> {
        let next = self
            .later
            .first_key_value()
            .map(|(&n, _)| n)
            .and_then(|n| self.remove_later(n).map(|group| (n, group)));
        core::mem::replace(&mut self.first, next)
    }

    fn remove_later(&mut self, seq: u64) -> Option<Pending> {
        let group = self.later.remove(&seq)?;
        if let Some(key) = group.merge_key() {
            let sequences = self.mergeable.get_mut(&key).expect("indexed delivery");
            let index = sequences.binary_search(&seq).expect("indexed sequence");
            sequences.remove(index);
            if sequences.is_empty() {
                self.mergeable.remove(&key);
            }
        }
        Some(group)
    }

    fn insert_later(&mut self, seq: u64, group: Pending) {
        if self.later.contains_key(&seq) {
            self.remove_later(seq);
        }
        if let Some(key) = group.merge_key() {
            let sequences = self.mergeable.entry(key).or_default();
            let at = sequences.partition_point(|n| *n < seq);
            sequences.insert(at, seq);
        }
        self.later.insert(seq, group);
    }

    fn push(&mut self, seq: u64, group: Pending, coalescing: bool) -> bool {
        let mut merged = false;
        if coalescing && group.coalesce {
            if self
                .first
                .as_ref()
                .is_some_and(|(_, p)| p.can_merge(&group))
            {
                self.pop();
                merged = true;
            } else if let Some(n) = self.matching_later(&group) {
                self.remove_later(n);
                merged = true;
            }
        }
        if self.head().is_some_and(|n| n < seq) {
            self.insert_later(seq, group);
        } else if let Some((n, previous)) = self.first.replace((seq, group))
            && n != seq
        {
            self.insert_later(n, previous);
        }
        merged
    }
}

// A partition commonly holds just one recipient. Its queue and ready head
// fit in the partition itself; additional recipients retain ordered lookup.
#[derive(Default)]
struct Recipients {
    one: Option<(Arc<ObjectId>, DeliveryQueue)>,
    others: BTreeMap<Arc<ObjectId>, DeliveryQueue>,
}

impl Recipients {
    fn get(&self, owner: &ObjectId) -> Option<&DeliveryQueue> {
        if let Some((id, queue)) = &self.one
            && **id == *owner
        {
            return Some(queue);
        }
        self.others.get(owner)
    }

    fn key(&self, owner: &ObjectId) -> Option<&Arc<ObjectId>> {
        if let Some((id, _)) = &self.one
            && **id == *owner
        {
            return Some(id);
        }
        self.others.get_key_value(owner).map(|(id, _)| id)
    }

    fn get_mut(&mut self, owner: &ObjectId) -> Option<&mut DeliveryQueue> {
        if let Some((id, queue)) = &mut self.one
            && **id == *owner
        {
            return Some(queue);
        }
        self.others.get_mut(owner)
    }

    fn queue(&mut self, owner: Arc<ObjectId>) -> &mut DeliveryQueue {
        if self.one.is_none() && self.others.is_empty() {
            return &mut self.one.insert((owner, DeliveryQueue::default())).1;
        }
        if let Some((id, queue)) = &mut self.one
            && *id == owner
        {
            return queue;
        }
        self.others.entry(owner).or_default()
    }

    fn remove(&mut self, owner: &ObjectId) -> Option<(Arc<ObjectId>, DeliveryQueue)> {
        if self.one.as_ref().is_some_and(|(id, _)| **id == *owner) {
            return self.one.take();
        }
        self.others.remove_entry(owner)
    }
}

type ReadyKey = (u64, Arc<ObjectId>);

#[derive(Default)]
struct ReadyOwners {
    first: Option<ReadyKey>,
    later: BTreeSet<ReadyKey>,
}

impl ReadyOwners {
    fn insert(&mut self, mut key: ReadyKey) {
        let Some(first) = &mut self.first else {
            self.first = Some(key);
            return;
        };
        if key < *first {
            core::mem::swap(first, &mut key);
        }
        self.later.insert(key);
    }

    fn remove(&mut self, key: &ReadyKey) {
        if self.first.as_ref() == Some(key) {
            self.first = self.later.pop_first();
        } else {
            self.later.remove(key);
        }
    }

    fn iter(&self) -> impl Iterator<Item = &ReadyKey> {
        self.first.iter().chain(&self.later)
    }
}

// Active recipients own their reservation gate. Sleeping Agents retain just
// their diagnostic watermark after the last reservation has returned.
#[derive(Default)]
struct WakeOwner {
    high_water: usize,
    gate: Option<Arc<WakeGate>>,
}

#[derive(Default)]
pub(super) struct DeliveryWatches {
    agents: BTreeSet<u128>,
    other: BTreeSet<ObjectId>,
}

impl DeliveryWatches {
    fn insert(&mut self, owner: &ObjectId) {
        if owner.kind == "agent" {
            self.agents.insert(owner.random);
        } else {
            self.other.insert(owner.clone());
        }
    }

    fn contains(&self, owner: &ObjectId) -> bool {
        if owner.kind == "agent" { self.agents.contains(&owner.random) } else { self.other.contains(owner) }
    }

    pub fn remove(&mut self, owner: &ObjectId) -> bool {
        if owner.kind == "agent" { self.agents.remove(&owner.random) } else { self.other.remove(owner) }
    }

    pub fn take(&mut self, owner: &ObjectId) -> Option<ObjectId> {
        if owner.kind == "agent" {
            self.agents.remove(&owner.random).then(|| owner.clone())
        } else {
            self.other.take(owner)
        }
    }

    pub fn bytes(&self, owner: &ObjectId) -> usize {
        if owner.kind == "agent" {
            usize::from(self.agents.contains(&owner.random)) * size_of::<u128>()
        } else {
            self.other.get(owner).map_or(0, |key| size_of::<ObjectId>() + key.kind.capacity())
        }
    }
}

#[derive(Default)]
pub struct DeliveryPartition {
    wakes: Recipients,
    inboxes: Recipients,
    overflowed: BTreeSet<Arc<ObjectId>>,
    readers: BTreeMap<Arc<ObjectId>, super::broadcast::Reader>,
    owners: BTreeMap<Arc<ObjectId>, WakeOwner>,
    sleeping: SleepingOwners,
    capacity_waiters: BTreeMap<ObjectId, Vec<CapacityWatch>>,
    pub(super) capacity_ready: Vec<CapacityWatch>,
    ready: ReadyOwners,
    pub(super) watched: DeliveryWatches,
    // Kept with the partition so reservation does not take EventState's lock.
    wake_receiver: Option<iface_event::WakeReceiverNotice>,
    pub(super) structural_merges: u64,
    pub(super) delivered: u64,
    pub(super) dropped: u64,
}
pub(super) type CapacityWatch = Weak<dyn Fn() + Send + Sync>;

pub(super) fn notify_capacity(watches: Vec<CapacityWatch>) {
    for watch in watches {
        if let Some(notify) = watch.upgrade() {
            notify();
        }
    }
}

impl DeliveryPartition {
    pub(super) fn install_reader(
        &mut self,
        owner: &Arc<ObjectId>,
        make: impl FnOnce() -> super::broadcast::Reader,
    ) -> bool {
        if self.watched.contains(owner.as_ref()) || self.inboxes.get(owner).is_some() {
            return false;
        }
        self.readers.insert(owner.clone(), make());
        true
    }
    pub(super) fn has_reader(&self, owner: &ObjectId) -> bool {
        self.readers.contains_key(owner)
    }
    pub(super) fn discard_inbox(&mut self, owner: Arc<ObjectId>) {
        self.dropped += 1;
        self.overflowed.insert(owner);
    }

    pub(super) fn take_overflow(&mut self, owner: &ObjectId) -> bool {
        let skipped = self.readers.get_mut(owner)
            .is_some_and(|reader| core::mem::take(&mut reader.skipped));
        self.overflowed.remove(owner) || skipped
    }

    pub(super) fn finish_reader(&mut self, owner: &ObjectId) {
        if let Some(mut reader) = self.readers.remove(owner) {
            if reader.pending() {
                let queue = self.inboxes.queue(Arc::new(owner.clone()));
                while let Some((seq, pending)) = reader.take() {
                    queue.push(seq, pending, false);
                }
            }
            if reader.skipped { self.overflowed.insert(Arc::new(owner.clone())); }
        }
    }
    pub(super) fn park_owner(&mut self, owner: &ObjectId) {
        if self.has_pending_wake(owner) {
            return;
        }
        if owner.kind == "agent" {
            if let Some(state) = self.owners.remove(owner) {
                self.sleeping.park(owner.random, state);
            }
        } else if let Some(state) = self.owners.get_mut(owner)
            && state.gate.as_ref().is_some_and(|gate| gate.is_available())
        {
            state.gate = None;
        }
    }

    pub(super) fn watch_delivery(&mut self, owner: &ObjectId) -> bool {
        self.park_owner(owner);
        if self.has_pending(owner) {
            self.watched.remove(owner);
            true
        } else {
            self.watched.insert(owner);
            false
        }
    }
    pub(super) fn admits(
        &mut self,
        owner: &ObjectId,
        group: Option<&Pending>,
        reserved: usize,
        slots: usize,
        limit: usize,
        capacity: Option<&iface_event::CapacityNotice>,
    ) -> bool {
        let queue = self.wakes.get(owner);
        let occupied = reserved + queue.map_or(0, DeliveryQueue::len);
        if occupied <= limit && slots <= limit - occupied {
            return true;
        }
        if occupied <= limit
            && slots - 1 == limit - occupied
            && let (Some(group), Some(queue)) = (group, queue)
            && queue.can_merge(group)
        {
            return true;
        }
        if let Some(capacity) = capacity {
            let watches = self.capacity_waiters.entry(owner.clone()).or_default();
            watches.retain(|watch| watch.strong_count() != 0);
            let watch = Arc::downgrade(capacity);
            if !watches.iter().any(|registered| registered.ptr_eq(&watch)) {
                watches.push(watch);
            }
        }
        false
    }

    pub(super) fn excess(
        &self,
        owner: &ObjectId,
        group: Option<&Pending>,
        reserved: usize,
        slots: usize,
        limit: usize,
    ) -> usize {
        let queue = self.wakes.get(owner);
        let occupied = reserved + queue.map_or(0, DeliveryQueue::len);
        if occupied.saturating_add(slots) <= limit {
            return 0;
        }
        let merge = group.zip(queue).is_some_and(|(group, queue)| queue.can_merge(group));
        let needed = slots - usize::from(merge);
        occupied.saturating_add(needed).saturating_sub(limit)
    }

    pub(super) fn capacity_changed(&mut self, owner: &ObjectId) {
        if !self.capacity_waiters.is_empty()
            && let Some(mut watchers) = self.capacity_waiters.remove(owner)
        {
            self.capacity_ready.append(&mut watchers);
        }
    }

    pub(super) fn first(&self) -> Option<&ReadyKey> {
        self.ready.first.as_ref()
    }

    pub(super) fn has_reservable_wake(&self) -> bool {
        self.ready
            .iter()
            .any(|(_, owner)| self.gate(owner).is_none_or(|gate| gate.is_available()))
    }

    pub(super) fn commit_direct(
        &mut self,
        owner: &ObjectId,
        permit: &mut WakePermit,
    ) -> Result<(), iface_event::direct::DirectFallback> {
        use iface_event::direct::DirectFallback::*;
        if self.has_pending(owner) || self.capacity_waiters.contains_key(owner) {
            return Err(Queued);
        }
        if self.watched.contains(owner) {
            return Err(Observed);
        }
        if !self
            .gate(owner)
            .is_some_and(|gate| permit.commit_direct(gate.as_ref()))
        {
            return Err(Missing);
        }
        self.delivered += 1;
        Ok(())
    }

    pub(super) fn reserve_direct(
        &mut self,
        owner: &ObjectId,
        mask: u16,
    ) -> Result<WakePermit, iface_event::direct::DirectFallback> {
        use iface_event::direct::DirectFallback::*;
        if self.has_pending(owner) || self.capacity_waiters.contains_key(owner) {
            return Err(Queued);
        }
        let state = match self.owners.get_mut(owner) {
            Some(state) => state,
            None => self.owners.entry(Arc::new(owner.clone()))
                .or_insert_with(|| self.sleeping.restore(owner)),
        };
        let gate = state.gate.get_or_insert_with(|| self.sleeping.new_gate(owner));
        gate.reserve_with_receiver(self.wake_receiver.as_ref(), mask)
            .ok_or(Busy)
    }

    pub(super) fn reserve(
        &mut self,
        excluded: &BTreeSet<ObjectId>,
        mask: u16,
    ) -> Option<(Arc<ObjectId>, WakePermit)> {
        for (_, owner) in self.ready.iter() {
            if excluded.contains(owner.as_ref()) {
                continue;
            }
            let gate = self
                .owners
                .get_mut(owner)
                .expect("ready wake owner")
                .gate
                .get_or_insert_with(|| self.sleeping.new_gate(owner));
            if let Some(permit) = gate.reserve_with_receiver(self.wake_receiver.as_ref(), mask) {
                return Some((owner.clone(), permit));
            }
        }
        None
    }
    pub(super) fn insert(
        &mut self,
        dest: Destination,
        sequence: u64,
        group: Pending,
        coalescing: bool,
        limit: usize,
    ) -> bool {
        if dest.mode == Delivery::Inbox {
            let queue = self.inboxes.queue(dest.owner.clone());
            let merged = queue.push(sequence, group, coalescing);
            if queue.later.len() >= limit {
                queue.pop();
                self.discard_inbox(dest.owner);
            }
            return merged;
        }
        let queue = self.wakes.queue(dest.owner.clone());
        let before = queue.head();
        let merged = queue.push(sequence, group, coalescing);
        let after = queue.head();
        let pending = queue.later.len() + usize::from(queue.first.is_some());
        let owner = match self.owners.get_mut(&dest.owner) {
            Some(owner) => owner,
            None => {
                let state = self.sleeping.restore(&dest.owner);
                self.owners.entry(dest.owner.clone()).or_insert(state)
            }
        };
        owner.high_water = owner.high_water.max(pending);
        if let Some(gate) = &owner.gate {
            gate.mark_pending();
        }
        self.update_ready(dest.owner, before, after);
        merged
    }
    pub(super) fn take(&mut self, owner: &ObjectId, mode: Delivery) -> Option<Pending> {
        if mode == Delivery::Inbox
            && let Some(reader) = self.readers.get_mut(owner)
        {
            let (_, pending) = reader.take()?;
            self.delivered += 1;
            return Some(pending);
        }
        let queues = match mode {
            Delivery::Wake => &mut self.wakes,
            Delivery::Inbox => &mut self.inboxes,
        };
        let queue = queues.get_mut(owner)?;
        let (seq, pending) = queue.pop()?;
        let after = queue.head();
        if after.is_none() {
            // The last delivery transfers its owned map key to the ready index
            // removal. Neither dequeue nor the index lookup needs a new ID.
            let (key, _) = queues.remove(owner)?;
            if mode == Delivery::Wake {
                self.ready.remove(&(seq, key));
            }
        } else if mode == Delivery::Wake {
            let head = queues.key(owner).expect("nonempty delivery queue").clone();
            self.update_ready(head, Some(seq), after);
        }
        self.delivered += 1;
        if mode == Delivery::Wake {
            self.capacity_changed(owner);
        }
        Some(pending)
    }
    // A permit excludes the entire owner. Only its earliest event can be
    // eligible, even when it has a long backlog.
    fn update_ready(&mut self, owner: Arc<ObjectId>, before: Option<u64>, after: Option<u64>) {
        if before != after {
            let mut key = (0, owner);
            if let Some(seq) = before {
                key.0 = seq;
                self.ready.remove(&key);
            }
            if let Some(seq) = after {
                key.0 = seq;
                self.ready.insert(key);
            }
        }
    }
    pub(super) fn take_wake(&mut self, owner: &ObjectId) -> Option<Pending> {
        self.take(owner, Delivery::Wake)
    }
    pub(super) fn pending(&self, owner: &ObjectId) -> Vec<ObjectId> {
        self.wakes
            .get(owner)
            .into_iter()
            .flat_map(|q| q.first.iter().map(|(_, p)| p).chain(q.later.values()))
            .map(|p| p.event.id.clone())
            .collect()
    }
    pub(super) fn has_pending(&self, owner: &ObjectId) -> bool {
        self.wakes.get(owner).is_some()
            || self.inboxes.get(owner).is_some()
            || self.readers.get(owner).is_some_and(|r| r.pending())
            || self.overflowed.contains(owner)
    }
    pub(super) fn has_pending_wake(&self, owner: &ObjectId) -> bool {
        self.wakes.get(owner).is_some()
    }
    pub(super) fn wake_backlog(&self) -> Vec<iface_event::WakeBacklog> {
        self.owners
            .iter()
            .map(|(owner, state)| iface_event::WakeBacklog {
                owner: (**owner).clone(),
                pending: self.wakes.get(owner).map_or(0, |queue| {
                    queue.later.len() + usize::from(queue.first.is_some())
                }),
                max_pending: state.high_water,
            })
            .chain(self.sleeping.backlogs())
            .collect()
    }
    fn gate(&self, owner: &ObjectId) -> Option<&Arc<WakeGate>> {
        self.owners.get(owner)?.gate.as_ref()
    }
    pub(super) fn mark_wake_pending(&self, owner: &ObjectId) {
        if let Some(gate) = self.gate(owner) {
            gate.mark_pending();
        }
    }
    pub(super) fn retire(&mut self, owner: &ObjectId) {
        self.watched.remove(owner);
        self.owners.remove(owner);
        if owner.kind == "agent" {
            self.sleeping.retire(owner.random);
        }
        self.inboxes.remove(owner);
        self.overflowed.remove(owner);
        if let Some((key, queue)) = self.wakes.remove(owner) {
            self.update_ready(key, queue.head(), None);
        }
    }
}
use iface_kernel::sync::Cell;

/// Selected destination locks live on the caller's stack until admission and
/// insertion finish. Each frame borrows its outer frame for this call only.
pub(super) trait HeldPartitions {
    fn at(&mut self, index: usize) -> &mut DeliveryPartition;
}

struct Held<'queue, 'outer> {
    index: usize,
    queue: &'queue mut DeliveryPartition,
    previous: Option<&'outer mut dyn HeldPartitions>,
}

impl HeldPartitions for Held<'_, '_> {
    fn at(&mut self, index: usize) -> &mut DeliveryPartition {
        if index == self.index {
            self.queue
        } else {
            self.previous.as_mut().expect("partition in destination set").at(index)
        }
    }
}

pub(super) struct Partitions {
    lanes: Vec<Cell<DeliveryPartition>>,
    heads: Arc<Heads>,
}
impl Partitions {
    pub fn new<L: Locked<DeliveryPartition> + Send + Sync + 'static>(
        heads: Arc<Heads>,
        lock: impl Fn(DeliveryPartition) -> L,
    ) -> Arc<Self> {
        Arc::new(Self {
            heads,
            lanes: (0..WAKE_PARTITIONS)
                .map(|_| Cell::new(lock(DeliveryPartition::default())))
                .collect(),
        })
    }
    pub fn with_destinations<R>(
        &self,
        mask: u16,
        commit: impl FnOnce(&mut dyn HeldPartitions) -> R,
    ) -> R {
        fn enter<R>(
            parts: &Partitions,
            mask: u16,
            previous: Option<&mut dyn HeldPartitions>,
            commit: impl FnOnce(&mut dyn HeldPartitions) -> R,
        ) -> R {
            let index = mask.trailing_zeros() as usize;
            let remaining = mask & (mask - 1);
            parts.with(index, |queue| {
                let mut held = Held { index, queue, previous };
                if remaining == 0 {
                    commit(&mut held)
                } else {
                    enter(parts, remaining, Some(&mut held), commit)
                }
            })
        }
        debug_assert_ne!(mask, 0);
        enter(self, mask, None, commit)
    }

    pub fn try_transfer(
        &self,
        i: usize,
        accept: &mut dyn FnMut(&ObjectId, &Arc<iface_event::Event>) -> bool,
    ) -> bool {
        let Some(lane) = self.lanes.get(i) else {
            return false;
        };
        let mut transferred = false;
        lane.try_with(|p| {
            if p.ready.first.is_none()
                || !p.ready.later.is_empty()
                || !p.capacity_waiters.is_empty()
            {
                return;
            }
            let Some((seq, owner)) = p.first() else {
                return;
            };
            if self.heads.iter().any(|head| {
                let n = head.load(Ordering::Acquire);
                n != 0 && n < *seq
            }) {
                return;
            }
            let Some(queue) = p.wakes.get(owner) else {
                return;
            };
            let Some((_, pending)) = &queue.first else {
                return;
            };
            if !queue.later.is_empty() || pending.unchecked_only || pending.undecided != 0 {
                return;
            }
            if !p.gate(owner).is_some_and(|gate| gate.is_available()) {
                return;
            }
            if accept(owner, &pending.event) {
                let owner = owner.clone();
                p.take_wake(&owner).expect("accepted wake head");
                self.heads[i].store(0, Ordering::Release);
                transferred = true;
            }
        });
        transferred
    }

    pub fn with<R>(&self, i: usize, f: impl FnOnce(&mut DeliveryPartition) -> R) -> R {
        self.lanes[i].with(|p| {
            let result = f(p);
            refresh(&self.heads[i], p);
            result
        })
    }
}
fn refresh(head: &AtomicU64, p: &DeliveryPartition) {
    let first = p.first().map_or(0, |(n, _)| *n);
    if head.load(Ordering::Relaxed) != first {
        head.store(first, Ordering::Release);
    }
}
pub(super) struct Wakes {
    local: Vec<DeliveryPartition>,
    pub shared: Option<Arc<Partitions>>,
    pub heads: Arc<Heads>,
}
impl Default for Wakes {
    fn default() -> Self {
        Self {
            local: (0..WAKE_PARTITIONS)
                .map(|_| DeliveryPartition::default())
                .collect(),
            shared: None,
            heads: Default::default(),
        }
    }
}
impl Wakes {
    pub fn with<R>(&mut self, i: usize, f: impl FnOnce(&mut DeliveryPartition) -> R) -> R {
        if let Some(p) = &self.shared {
            return p.with(i, f);
        }
        let p = &mut self.local[i];
        let result = f(p);
        refresh(&self.heads[i], p);
        result
    }
    pub fn retire(&mut self, owner: &ObjectId) {
        self.with(wake_partition(owner), |p| p.retire(owner));
    }
    pub fn set_wake_receiver(&mut self, receiver: iface_event::WakeReceiverNotice) {
        for i in 0..WAKE_PARTITIONS {
            self.with(i, |partition| {
                partition.wake_receiver = Some(receiver.clone())
            });
        }
    }
    pub fn install<L: Locked<DeliveryPartition> + Send + Sync + 'static>(
        &mut self,
        lock: impl Fn(DeliveryPartition) -> L,
    ) -> Arc<Partitions> {
        let partitions = Partitions::new(self.heads.clone(), lock);
        for (i, old) in self.local.drain(..).enumerate() {
            partitions.with(i, |p| *p = old);
        }
        self.shared = Some(partitions.clone());
        partitions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeSet, sync::Arc};

    #[test]
    fn failed_owner_reservation_does_not_clone_the_wake_receiver() {
        let owner = ObjectId {
            kind: "test".into(),
            random: 1,
        };
        let receiver: iface_event::WakeReceiverNotice = Arc::new(|_| {});
        let mut partition = DeliveryPartition::default();
        partition.wake_receiver = Some(receiver.clone());
        partition.ready.insert((1, Arc::new(owner.clone())));
        let gate = Arc::new(WakeGate::default());
        let held = gate.reserve_with_receiver(None, 0).unwrap();
        partition
            .owners
            .entry(Arc::new(owner.clone()))
            .or_default()
            .gate = Some(gate);

        let references = Arc::strong_count(&receiver);
        assert!(partition.reserve(&BTreeSet::new(), 1).is_none());
        assert_eq!(Arc::strong_count(&receiver), references);

        drop(held);
        let (reserved, permit) = partition.reserve(&BTreeSet::new(), 1).unwrap();
        assert_eq!(*reserved, owner);
        assert_eq!(Arc::strong_count(&receiver), references + 1);
        drop(permit);
        assert_eq!(Arc::strong_count(&receiver), references);
    }
}
