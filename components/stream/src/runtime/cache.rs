//! One retention budget for prepared bindings and native graphs. A graph is
//! charged for every binding it retains, even after the frame entry is evicted.
use super::*;
use smallvec::SmallVec;
use alloc::collections::BTreeSet;

const CAPACITY: usize = 256;

// Index by the fixed-width identities. Hits also compare the full object IDs,
// so equal random bits in two different kinds can only displace an entry.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Key {
    Frame(u128, ContentHash),
    Plan(u128, u128, ContentHash),
}

enum Cached {
    Frame(ObjectId, BoundaryRevision, Arc<BindingFrame>),
    Plan(Arc<direct::Plan>),
    Unavailable(Unavailable),
}

struct Unavailable {
    flow: ObjectId,
    env: ObjectId,
    frame: Arc<BindingFrame>,
    inventory: u64,
    revisions: Vec<(ObjectId, BoundaryRevision, BoundaryRevision)>,
}

pub(super) enum Lookup {
    Hit(Arc<direct::Plan>, usize),
    Unavailable,
    Miss,
}

impl Cached {
    fn for_environments(&self, mut visit: impl FnMut(&ObjectId)) {
        match self {
            Self::Frame(env, ..) => visit(env),
            Self::Plan(plan) => plan.environments().for_each(visit),
            Self::Unavailable(entry) => entry.revisions.iter().for_each(|(env, _, _)| visit(env)),
        }
    }

    fn current(&self) -> bool {
        match self {
            Self::Frame(_, stamp, _) => stamp.current(),
            Self::Plan(plan) => plan.current(),
            Self::Unavailable(entry) => entry.revisions.iter().all(|(_, f, e)| f.current() && e.current()),
        }
    }

    fn weight(&self) -> usize {
        match self {
            Self::Frame(..) => 1,
            Self::Plan(plan) => plan.weight(),
            Self::Unavailable(entry) => 1 + entry.revisions.len(),
        }
    }
}

struct Entry {
    value: Cached,
    used: u64,
}

#[derive(Default)]
pub(super) struct Admissions {
    entries: BTreeMap<Key, Entry>,
    by_environment: BTreeMap<ObjectId, BTreeSet<Key>>,
    // An interior continuation can resume in the most recently admitted
    // graph containing it without examining unrelated flows.
    contexts: BTreeMap<(u128, u128), SmallVec<[Key; 1]>>,
    pub(super) inventory: u64,
    unavailable: usize,
    used: u64,
    weight: usize,
    frames: usize,
}

impl Admissions {
    pub(super) fn plan_count(&self) -> usize {
        self.entries.len() - self.frames - self.unavailable
    }

    pub(super) fn record_frames(&self, hit: bool) {
        if agent_base::timing::active() {
            agent_base::timing::mark(agent_base::timing::tracepoint::stream::BINDING_FRAME_HITS, u64::from(hit), 0);
            agent_base::timing::mark(
                agent_base::timing::tracepoint::stream::BINDING_FRAME_ENTRIES,
                self.frames as u64,
                self.weight as u64,
            );
        }
    }

    fn touch(&mut self, key: &Key) -> Option<&Cached> {
        let entry = self.entries.get_mut(key)?;
        self.used = self.used.saturating_add(1);
        entry.used = self.used;
        Some(&entry.value)
    }

    pub(super) fn frame(
        &mut self,
        env: &ObjectId,
        hash: ContentHash,
        now: &BoundaryRevision,
    ) -> Option<Arc<BindingFrame>> {
        let Cached::Frame(owner, before, frame) = self.touch(&Key::Frame(env.random, hash))? else {
            return None;
        };
        (owner == env
            && before.same_snapshot(now))
        .then(|| frame.clone())
    }

    pub(super) fn remember_frame(
        &mut self,
        env: &ObjectId,
        hash: ContentHash,
        revision: BoundaryRevision,
        frame: Arc<BindingFrame>,
    ) {
        self.inventory = self.inventory.wrapping_add(1);
        self.insert(
            Key::Frame(env.random, hash),
            Cached::Frame(env.clone(), revision, frame),
        );
    }

    pub(super) fn plan(
        &mut self,
        flow: &ObjectId,
        env: &ObjectId,
        hash: ContentHash,
        frame: &Arc<BindingFrame>,
    ) -> Lookup {
        let root = Key::Plan(flow.random, env.random, hash);
        let inventory = self.inventory;
        let mut unavailable = false;
        match self.touch(&root) {
            Some(Cached::Plan(plan)) if plan.current() => {
                if let Some(index) = plan.entry(flow, env, hash, frame) {
                    return Lookup::Hit(plan.clone(), index);
                }
            }
            Some(Cached::Unavailable(entry)) if entry.inventory == inventory
                && &entry.flow == flow && &entry.env == env && Arc::ptr_eq(&entry.frame, frame)
                && entry.revisions.iter().all(|(_, f, e)| f.current() && e.current()) =>
            {
                unavailable = true;
            }
            Some(_) => self.remove(&root),
            None => {}
        }
        let context = (flow.random, env.random);
        let count = self.contexts.get(&context).map_or(0, |keys| keys.len());
        for i in (0..count).rev() {
            let key = self.contexts[&context][i];
            if key != root && let Some(Cached::Plan(plan)) = self.touch(&key) {
                if !plan.current() {
                    self.remove(&key);
                } else if let Some(index) = plan.entry(flow, env, hash, frame) {
                    return Lookup::Hit(plan.clone(), index);
                }
            }
        }
        if unavailable { Lookup::Unavailable } else { Lookup::Miss }
    }

    pub(super) fn remember_unavailable(
        &mut self, flow: &ObjectId, env: &ObjectId, hash: ContentHash, frame: Arc<BindingFrame>,
        inventory: u64, revisions: Vec<(ObjectId, BoundaryRevision, BoundaryRevision)>,
    ) {
        if inventory != self.inventory || revisions.is_empty() {
            return;
        }
        self.insert(Key::Plan(flow.random, env.random, hash), Cached::Unavailable(Unavailable {
            flow: flow.clone(), env: env.clone(), frame, inventory, revisions,
        }));
    }

    pub(super) fn remember_plan(
        &mut self,
        flow: &ObjectId,
        env: &ObjectId,
        hash: ContentHash,
        plan: Arc<direct::Plan>,
    ) {
        let key = Key::Plan(flow.random, env.random, hash);
        self.insert(key, Cached::Plan(plan));
    }

    pub(super) fn invalidate_environment(&mut self, env: &ObjectId) {
        let Some(keys) = self.by_environment.get(env) else { return };
        let expired: Vec<_> = keys.iter().filter(|k|
            self.entries.get(k).is_some_and(|e| !e.value.current())).copied().collect();
        for key in expired { self.remove(&key); }
    }

    fn remove(&mut self, key: &Key) {
        if let Some(entry) = self.entries.remove(key) {
            entry.value.for_environments(|env| {
                if let Some(keys) = self.by_environment.get_mut(env) {
                    keys.remove(key);
                    if keys.is_empty() { self.by_environment.remove(env); }
                }
            });
            self.weight -= entry.value.weight();
            self.frames -= usize::from(matches!(entry.value, Cached::Frame(..)));
            self.unavailable -= usize::from(matches!(entry.value, Cached::Unavailable(..)));
            if let Cached::Plan(plan) = entry.value {
                for context in plan.contexts() {
                    if let Some(roots) = self.contexts.get_mut(&context) {
                        roots.retain(|root| root != key);
                        if roots.is_empty() {
                            self.contexts.remove(&context);
                        }
                    }
                }
            }
        }
    }

    fn insert(&mut self, key: Key, value: Cached) {
        let weight = value.weight();
        if weight > CAPACITY || !value.current() {
            return;
        }
        self.remove(&key);
        while self.weight + weight > CAPACITY {
            let oldest = *self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .expect("nonzero cache weight")
                .0;
            self.remove(&oldest);
        }
        self.weight += weight;
        self.frames += usize::from(matches!(&value, Cached::Frame(..)));
        self.unavailable += usize::from(matches!(&value, Cached::Unavailable(..)));
        self.used = self.used.saturating_add(1);
        value.for_environments(|env| { self.by_environment.entry(env.clone()).or_default().insert(key); });
        if let Cached::Plan(plan) = &value {
            for context in plan.contexts() {
                let roots = self.contexts.entry(context).or_default();
                if roots.last() != Some(&key) {
                    roots.push(key);
                }
            }
        }
        self.entries.insert(
            key,
            Entry {
                value,
                used: self.used,
            },
        );
        if agent_base::timing::active() {
            agent_base::timing::mark(agent_base::timing::tracepoint::stream::BINDING_FRAMES, self.frames as u64, self.weight as u64);
            agent_base::timing::mark(
                agent_base::timing::tracepoint::stream::DIRECT_PLANS,
                (self.entries.len() - self.frames - self.unavailable) as u64,
                0,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU64;

    #[test]
    fn an_unavailable_native_route_retries_after_a_flow_change_or_a_callee_admission() {
        let proof = crate::verify(".entry e\ne:\nret", &[]).unwrap();
        let hash = proof.hash();
        let owner = ObjectId { kind: "flow".into(), random: 1 };
        let env = ObjectId { kind: "environment".into(), random: 2 };
        let epoch = Arc::new(AtomicU64::new(0));
        let frame = Arc::new(BindingFrame::new(&proof, Vec::new()).unwrap());
        let mut cache = Admissions::default();
        for change_flow in [true, false] {
            let revision = BoundaryRevision::capture(&epoch);
            cache.remember_unavailable(&owner, &env, hash, frame.clone(), cache.inventory,
                vec![(env.clone(), revision.clone(), revision.clone())]);
            assert!(matches!(cache.plan(&owner, &env, hash, &frame), Lookup::Unavailable));
            if change_flow {
                epoch.fetch_add(1, Ordering::Release);
            } else {
                cache.remember_frame(&env, hash, revision, frame.clone());
            }
            assert!(matches!(cache.plan(&owner, &env, hash, &frame), Lookup::Miss));
        }
    }

    #[test]
    fn frame_cache_checks_the_kind_when_object_numbers_collide() {
        let proof = crate::verify(".entry e\ne:\nret", &[]).unwrap();
        let hash = proof.hash();
        let left = ObjectId {
            kind: "left".into(),
            random: 7,
        };
        let right = ObjectId {
            kind: "right".into(),
            random: 7,
        };
        let revision = BoundaryRevision::capture(&Arc::new(AtomicU64::new(0)));
        let mut cache = Admissions::default();
        for (owner, other) in [(&left, &right), (&right, &left)] {
            let frame = Arc::new(BindingFrame::new(&proof, Vec::new()).unwrap());
            cache.remember_frame(owner, hash, revision.clone(), frame.clone());
            assert!(Arc::ptr_eq(
                &cache.frame(owner, hash, &revision).unwrap(),
                &frame
            ));
            assert!(cache.frame(other, hash, &revision).is_none());
        }
    }
}
