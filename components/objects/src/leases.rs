//! Lease and mutation admission are coordinated under the registry lock.
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    vec::Vec,
};
use iface_object::{BorrowWatch, BytePin, ObjectError, ObjectId, Version};

pub(super) type Wake = Arc<dyn Fn() + Send + Sync>;

use crate::pages::{atomic::LiveRegion, retained::ReadGate};

enum Held {
    Atomic {
        region: Arc<LiveRegion>,
        count: usize,
        holders: BTreeMap<ObjectId, (usize, Arc<()>)>,
    },
    Readers {
        version: Version,
        count: usize,
    },
    Writer(Option<(ObjectId, Arc<()>)>),
}

struct Request {
    holder: ObjectId,
    version: Version,
    write: bool,
    wake: Option<Wake>,
}

#[derive(Default)]
pub(super) struct Leases {
    held: BTreeMap<ObjectId, Held>,
    waiting: BTreeMap<ObjectId, VecDeque<Request>>,
    mutating: BTreeSet<ObjectId>,
    retained: BTreeMap<ObjectId, Vec<Arc<ReadGate>>>,
}

impl Leases {
    pub(super) fn contains_key(&self, id: &ObjectId) -> bool {
        self.held.contains_key(id)
            || self.waiting.contains_key(id)
            || self.retained.contains_key(id)
    }

    // Writers close the admission gate in the same registry transaction that
    // checks ordinary readers. Idle credentials never hold a writer in line.
    pub(super) fn revoke_reads(&mut self, id: &ObjectId, holder: Option<&ObjectId>) {
        if let Some(gates) = self.retained.get_mut(id) {
            gates.retain(|g| holder.is_some_and(|h| *h != g.holder) || !g.close());
            if gates.is_empty() {
                self.retained.remove(id);
            }
        }
    }

    pub(super) fn register_read(&mut self, id: &ObjectId, gate: &Arc<ReadGate>) {
        if self.waiting.contains_key(id) {
            gate.close();
        } else {
            self.retained
                .entry(id.clone())
                .or_default()
                .push(gate.clone());
        }
    }

    pub(super) fn forget_read(&mut self, id: &ObjectId, gate: &Arc<ReadGate>) -> Option<Wake> {
        if let Some(gates) = self.retained.get_mut(id)
            && let Some(index) = gates.iter().position(|g| Arc::ptr_eq(g, gate))
        {
            gates.swap_remove(index);
            if gates.is_empty() {
                self.retained.remove(id);
            }
        }
        // An arriving writer may already have pruned the newly idle gate.
        // The last exiting reader still owes the previous FIFO head a wake.
        self.notify(id)
    }

    pub(super) fn watch(&self, id: &ObjectId) -> Option<(ObjectId, BorrowWatch)> {
        let (holder, token) = match self.held.get(id)? {
            Held::Writer(Some((holder, token))) => (holder, token),
            Held::Atomic { holders, .. } => {
                let (holder, (_, token)) = holders.first_key_value()?;
                (holder, token)
            }
            _ => return None,
        };
        Some((holder.clone(), BorrowWatch::new(token)))
    }

    fn compatible(&self, id: &ObjectId, version: Version, write: bool) -> bool {
        if self.retained.get(id).is_some_and(|gates| {
            gates
                .iter()
                .any(|g| (write || g.version != version) && g.active())
        }) {
            return false;
        }
        match self.held.get(id) {
            None => true,
            Some(Held::Readers { version: v, .. }) => !write && *v == version,
            Some(Held::Writer(_) | Held::Atomic { .. }) => false,
        }
    }

    pub(super) fn available(&mut self, pin: &BytePin, holder: Option<&ObjectId>) -> bool {
        let target = &pin.target;
        if pin.write {
            self.revoke_reads(&target.id, None);
        }
        !self.mutating.contains(&target.id)
            && self.compatible(&target.id, target.version, pin.write)
            && self
                .waiting
                .get(&target.id)
                .and_then(|q| q.front())
                .is_none_or(|r| Some(&r.holder) == holder && r.write == pin.write)
    }

    // Keep the notified head in line until it retries or explicitly cancels.
    fn notify(&mut self, id: &ObjectId) -> Option<Wake> {
        if self.mutating.contains(id) {
            return None;
        }
        let r = self.waiting.get(id)?.front()?;
        if !self.compatible(id, r.version, r.write) {
            return None;
        }
        self.waiting.get_mut(id)?.front_mut()?.wake.take()
    }

    pub(super) fn register(
        &mut self,
        pin: &BytePin,
        holder: &ObjectId,
        wake: Wake,
    ) -> Result<Option<Wake>, ObjectError> {
        let id = &pin.target.id;
        if pin.write {
            self.revoke_reads(id, None);
        }
        let queue = self.waiting.entry(id.clone()).or_default();
        if queue.iter().any(|r| r.holder == *holder) {
            return Err(ObjectError::Conflict);
        }
        queue.push_back(Request {
            holder: holder.clone(),
            version: pin.target.version,
            write: pin.write,
            wake: Some(wake),
        });
        Ok(self.notify(id))
    }

    pub(super) fn cancel(&mut self, id: &ObjectId, holder: &ObjectId) -> Option<Wake> {
        self.revoke_reads(id, Some(holder));
        let queue = self.waiting.get_mut(id)?;
        let index = queue.iter().position(|r| &r.holder == holder)?;
        queue.remove(index);
        if queue.is_empty() {
            self.waiting.remove(id);
            return None;
        }
        self.notify(id)
    }

    /// Caller has checked every pin in a group before reserving any of them.
    pub(super) fn acquire(&mut self, pin: &BytePin, holder: Option<&ObjectId>) -> Option<Wake> {
        let id = &pin.target.id;
        if pin.write {
            self.held.insert(
                id.clone(),
                Held::Writer(holder.map(|h| (h.clone(), Arc::new(())))),
            );
        } else {
            let held = self.held.entry(id.clone()).or_insert(Held::Readers {
                version: pin.target.version,
                count: 0,
            });
            let Held::Readers { count, .. } = held else {
                unreachable!()
            };
            *count += 1;
        }
        if let Some(queue) = self.waiting.get_mut(id) {
            queue.pop_front();
            if queue.is_empty() {
                self.waiting.remove(id);
            }
        }
        self.notify(id)
    }

    pub(super) fn atomic_available(&mut self, pin: &BytePin, holder: Option<&ObjectId>) -> bool {
        let id = &pin.target.id;
        self.revoke_reads(id, None);
        !self.retained.contains_key(id)
            && !self.mutating.contains(id)
            && matches!(self.held.get(id), None | Some(Held::Atomic { .. }))
            && self
                .waiting
                .get(id)
                .and_then(|q| q.front())
                .is_none_or(|r| Some(&r.holder) == holder && r.write == pin.write)
    }

    pub(super) fn live_region(&self, id: &ObjectId) -> Option<Arc<LiveRegion>> {
        match self.held.get(id) {
            Some(Held::Atomic { region, .. }) => Some(region.clone()),
            _ => None,
        }
    }

    pub(super) fn join_atomic(
        &mut self,
        id: &ObjectId,
        region: Arc<LiveRegion>,
        holder: Option<&ObjectId>,
    ) {
        let state = self.held.entry(id.clone()).or_insert_with(|| Held::Atomic {
            region,
            count: 0,
            holders: BTreeMap::new(),
        });
        let Held::Atomic { count, holders, .. } = state else {
            unreachable!()
        };
        *count += 1;
        if let Some(holder) = holder {
            holders
                .entry(holder.clone())
                .or_insert_with(|| (0, Arc::new(())))
                .0 += 1;
        }
        if let Some(queue) = self.waiting.get_mut(id) {
            queue.pop_front();
            if queue.is_empty() {
                self.waiting.remove(id);
            }
        }
    }

    pub(super) fn leave_atomic(
        &mut self,
        id: &ObjectId,
        holder: Option<&ObjectId>,
    ) -> (Option<ObjectId>, Option<Wake>) {
        let Some(Held::Atomic { count, holders, .. }) = self.held.get_mut(id) else {
            unreachable!()
        };
        let released = holder.and_then(|holder| {
            let (entries, _) = holders.get_mut(holder)?;
            *entries -= 1;
            if *entries != 0 {
                return None;
            }
            holders.remove(holder);
            Some(holder.clone())
        });
        *count -= 1;
        if *count == 0 {
            self.held.remove(id);
        }
        (released, self.notify(id))
    }

    /// Reserve an object mutation atomically with respect to lease admission.
    /// The caller must hold the object's operation turn and release the
    /// reservation after the provider operation completes.
    pub(super) fn begin_mutation(&mut self, id: &ObjectId) -> bool {
        self.revoke_reads(id, None);
        if self.contains_key(id) || self.mutating.contains(id) {
            return false;
        }
        self.mutating.insert(id.clone());
        true
    }

    pub(super) fn begin_mutations(&mut self, ids: &[ObjectId]) -> bool {
        for id in ids {
            self.revoke_reads(id, None);
        }
        if ids
            .iter()
            .any(|id| self.contains_key(id) || self.mutating.contains(id))
        {
            return false;
        }
        self.mutating.extend(ids.iter().cloned());
        true
    }

    pub(super) fn end_mutation(&mut self, id: &ObjectId) -> Option<Wake> {
        if self.mutating.remove(id) {
            self.notify(id)
        } else {
            None
        }
    }

    pub(super) fn end_mutations(&mut self, ids: &[ObjectId]) -> Vec<Wake> {
        for id in ids {
            self.mutating.remove(id);
        }
        ids.iter().filter_map(|id| self.notify(id)).collect()
    }

    pub(super) fn release(&mut self, id: &ObjectId) -> (Option<ObjectId>, Option<Wake>) {
        if let Some(Held::Readers { count, .. }) = self.held.get_mut(id)
            && *count > 1
        {
            *count -= 1;
            return (None, self.notify(id));
        }
        let holder = match self.held.remove(id) {
            Some(Held::Writer(Some((holder, _)))) => Some(holder),
            _ => None,
        };
        (holder, self.notify(id))
    }
}
