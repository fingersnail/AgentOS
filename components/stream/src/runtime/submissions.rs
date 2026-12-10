use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    vec::Vec,
};
use agent_base::sync::ThreadLock;
use core::any::Any;
use iface_platform::Locked;
use iface_stream::{StreamError, SubmissionBatch};
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectStore};

pub(crate) type Pin = Arc<dyn Any + Send + Sync>;
pub(crate) type Admitted = smallvec::SmallVec<[(ContentHash, Pin); 1]>;
const OWNER_LIMIT: usize = 64;

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Owner {
    Agent(u128),
    Batch(u64),
}

struct Batch {
    roots: Arc<ThreadLock<Submissions>>,
    owner: Owner,
}

impl Drop for Batch {
    fn drop(&mut self) {
        drop(self.roots.with(|roots| roots.retire(&self.owner)));
    }
}

#[derive(Default)]
pub(super) struct Held {
    pins: BTreeMap<ContentHash, (usize, Pin)>,
    agent_order: VecDeque<ContentHash>,
}

#[derive(Default)]
pub(crate) struct Submissions {
    flows: BTreeMap<ObjectId, BTreeSet<ContentHash>>,
    manifests: BTreeMap<ContentHash, (usize, Pin)>,
    next_batch: u64,
    by_owner: BTreeMap<Owner, Held>,
    by_hash: BTreeMap<ContentHash, BTreeSet<Owner>>,
    pub(super) evicted: u64,
}

impl Submissions {
    pub(super) fn usage(&self, owner: &ObjectId, store: &dyn ObjectStore) -> iface_object::AgentResourceUsage {
        let mut usage = iface_object::AgentResourceUsage::default();
        if owner.kind == "agent" && let Some(held) = self.by_owner.get(&Owner::Agent(owner.random)) {
            usage.logical_bytes = held.pins.values().map(|(len, _)| *len).sum();
        }
        for hash in self.by_hash.keys() {
            match store.resident_block_bytes(*hash) {
                Some(bytes) => usage.shared_resident_bytes += bytes,
                None => usage.unknown_resident_blocks += 1,
            }
        }
        usage
    }

    fn local_pin(&self, hash: ContentHash) -> Option<Pin> {
        if let Some((_, pin)) = self.manifests.get(&hash) {
            return Some(pin.clone());
        }
        let owner = self.by_hash.get(&hash)?.first()?;
        self.by_owner.get(owner)?.pins.get(&hash).map(|(_, pin)| pin.clone())
    }

    pub(crate) fn admit(roots: &ThreadLock<Self>, store: &dyn ObjectStore, hash: ContentHash) -> Result<Pin, ObjectError> {
        match store.pin_active_block(hash) {
            Err(ObjectError::Unsupported) => roots.with(|s| s.local_pin(hash)).ok_or(ObjectError::NotFound),
            // A committed manifest also proves ownership when the store could
            // not allocate another logical guard after the write committed.
            Err(ObjectError::NotFound) => roots.with(|s| s.manifests.get(&hash).map(|(_, pin)| pin.clone())).ok_or(ObjectError::NotFound),
            result => result,
        }
    }

    pub(crate) fn publish(roots: &ThreadLock<Self>, store: &Arc<dyn ObjectStore>, flow: &ObjectId, admitted: Admitted) {
        for (hash, short) in admitted {
            // Transfer an existing submission's logical ownership only after
            // the version commits. The short pin held during the write cannot
            // authorize another lookup if the submitter withdraws meanwhile.
            let retired = roots.with(|s| {
                let owner = s.by_hash.get(&hash)?.first()?;
                let pin = s.by_owner.get(owner)?.pins.get(&hash)?.1.clone();
                Some(s.publish_body(flow, hash, pin))
            });
            if retired.is_none() {
                let pin = store.clone().activate_block_root(hash).unwrap_or(short);
                drop(roots.with(|s| s.publish_body(flow, hash, pin)));
            }
        }
    }

    fn publish_body(&mut self, flow: &ObjectId, hash: ContentHash, pin: Pin) -> smallvec::SmallVec<[Pin; 1]> {
        let added = match self.flows.get_mut(flow) {
            Some(hashes) => hashes.insert(hash),
            None => {
                self.flows.insert(flow.clone(), BTreeSet::from([hash]));
                true
            }
        };
        if added {
            self.manifests.entry(hash).or_insert((0, pin)).0 += 1;
        }
        self.published(hash)
    }

    pub(crate) fn forget(&mut self, flow: &ObjectId) -> Vec<Pin> {
        let mut removed = Vec::new();
        for hash in self.flows.remove(flow).into_iter().flatten() {
            let (count, _) = self.manifests.get_mut(&hash).expect("current manifest");
            *count -= 1;
            if *count == 0 {
                removed.push(self.manifests.remove(&hash).unwrap().1);
            }
        }
        removed
    }

    pub(super) fn open(roots: &Arc<ThreadLock<Self>>) -> Result<SubmissionBatch, StreamError> {
        let number = roots.with(|roots| {
            roots.next_batch = roots.next_batch.checked_add(1).ok_or(StreamError::Conflict)?;
            Ok(roots.next_batch)
        })?;
        Ok(SubmissionBatch::new(Arc::new(Batch { roots: roots.clone(), owner: Owner::Batch(number) })))
    }

    pub(super) fn batch<'a>(roots: &Arc<ThreadLock<Self>>, token: &'a SubmissionBatch) -> Result<&'a Owner, StreamError> {
        token.owner::<Batch>().filter(|b| Arc::ptr_eq(&b.roots, roots))
            .map(|b| &b.owner).ok_or(StreamError::UnknownObject)
    }

    // Return displaced pins so their destructors run outside the stream lock.
    pub(super) fn remember(&mut self, owner: &Owner, hash: ContentHash, len: usize, pin: Pin) -> Option<Pin> {
        let owners = self.by_hash.entry(hash).or_default();
        if owners.contains(owner) {
            return Some(pin);
        }
        owners.insert(owner.clone());
        let held = self.by_owner.entry(owner.clone()).or_default();
        held.pins.insert(hash, (len, pin));
        if matches!(owner, Owner::Batch(_)) {
            return None;
        }
        held.agent_order.push_back(hash);
        if held.pins.len() <= OWNER_LIMIT {
            return None;
        }
        let old = held.agent_order.pop_front().expect("full submission queue");
        let (_, pin) = held.pins.remove(&old).expect("indexed submission");
        self.unlink(owner, old);
        self.evicted = self.evicted.saturating_add(1);
        Some(pin)
    }

    fn unlink(&mut self, owner: &Owner, hash: ContentHash) {
        let owners = self.by_hash.get_mut(&hash).expect("indexed submission");
        owners.remove(owner);
        if owners.is_empty() {
            self.by_hash.remove(&hash);
        }
    }

    pub(super) fn retire(&mut self, owner: &Owner) -> Option<Held> {
        let removed = self.by_owner.remove(owner)?;
        for hash in removed.pins.keys() {
            self.unlink(owner, *hash);
        }
        Some(removed)
    }

    pub(super) fn published(&mut self, hash: ContentHash) -> smallvec::SmallVec<[Pin; 1]> {
        let Some(owners) = self.by_hash.remove(&hash) else { return smallvec::SmallVec::new() };
        let mut retired = smallvec::SmallVec::with_capacity(owners.len());
        for owner in owners {
            let held = self.by_owner.get_mut(&owner).expect("indexed owner");
            retired.push(held.pins.remove(&hash).expect("indexed hash").1);
            if matches!(owner, Owner::Agent(_)) {
                held.agent_order.retain(|h| *h != hash);
            }
            if held.pins.is_empty() {
                self.by_owner.remove(&owner);
            }
        }
        retired
    }
}
