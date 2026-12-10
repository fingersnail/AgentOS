use crate::{Cell, rows};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_activity::WaitCondition;
use iface_object::ObjectId;
use iface_platform::Locked;

// A single waiter is common for a typed reply. Shared conditions keep their
// ordered tree once a second distinct activity subscribes.
#[derive(Clone)]
pub(super) enum WaitIds {
    Single(Option<ObjectId>),
    Shared(BTreeSet<ObjectId>),
}

impl Default for WaitIds {
    fn default() -> Self {
        Self::Single(None)
    }
}

impl WaitIds {
    fn insert(&mut self, id: ObjectId) {
        match self {
            Self::Single(slot @ None) => *slot = Some(id),
            Self::Single(Some(first)) if *first == id => {}
            Self::Single(slot) => {
                *self = Self::Shared(BTreeSet::from([slot.take().unwrap(), id]));
            }
            Self::Shared(ids) => {
                ids.insert(id);
            }
        }
    }

    fn remove(&mut self, id: &ObjectId) -> bool {
        match self {
            Self::Single(slot) => slot.take_if(|first| first == id).is_some(),
            Self::Shared(ids) => ids.remove(id),
        }
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        match self {
            Self::Single(slot) => slot.as_ref() == Some(id),
            Self::Shared(ids) => ids.contains(id),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Single(slot) => usize::from(slot.is_some()),
            Self::Shared(ids) => ids.len(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &ObjectId> {
        let (single, shared) = match self {
            Self::Single(slot) => (slot.as_ref(), None),
            Self::Shared(ids) => (None, Some(ids)),
        };
        single.into_iter().chain(shared.into_iter().flatten())
    }

    pub fn into_ids(self) -> impl Iterator<Item = ObjectId> {
        let (single, shared) = match self {
            Self::Single(slot) => (slot, None),
            Self::Shared(ids) => (None, Some(ids)),
        };
        single.into_iter().chain(shared.into_iter().flatten())
    }
}

type Map = BTreeMap<WaitCondition, WaitIds>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_then_shared_waiters_are_released_once_in_id_order() {
        let id = |random| ObjectId { kind: "activity".into(), random };
        let mut waiters = WaitIds::default();
        waiters.insert(id(2));
        waiters.insert(id(2));
        assert!(matches!(waiters, WaitIds::Single(Some(_))));
        assert!(!waiters.remove(&id(1)));
        waiters.insert(id(1));
        waiters.insert(id(3));
        assert_eq!(waiters.len(), 3);
        assert!(waiters.remove(&id(2)));
        assert!(!waiters.contains(&id(2)));
        assert!(waiters.into_ids().eq([id(1), id(3)]));
    }
}

#[derive(Default)]
pub struct WaitLane {
    keys: Map,
    borrow_keys: BTreeMap<ObjectId, usize>,
    deadlines: BTreeMap<WaitCondition, u64>,
    alarms: BTreeSet<(u64, WaitCondition)>,
    first_timer: Option<u64>,
}
impl WaitLane {
    fn first_due(&self) -> Option<u64> {
        self.alarms
            .first()
            .map(|(time, _)| *time)
            .into_iter()
            .chain(self.first_timer)
            .min()
    }

    fn set_deadline(&mut self, on: &WaitCondition, at: Option<u64>) {
        if let Some(old) = self.deadlines.remove(on) {
            self.alarms.remove(&(old, on.clone()));
        }
        if let Some(at) = at {
            self.deadlines.insert(on.clone(), at);
            self.alarms.insert((at, on.clone()));
        }
    }

    fn take_due(&mut self, through: u64, due: &mut Vec<(u64, WaitCondition)>) {
        while self.alarms.first().is_some_and(|(at, _)| *at <= through) {
            // Leave the exact-key deadline visible to late waiters until cancellation.
            due.push(self.alarms.pop_first().unwrap());
        }
    }

    fn update<R>(&mut self, on: &WaitCondition, f: impl FnOnce(&mut Map) -> R) -> R {
        if matches!(on, WaitCondition::Timer { .. }) {
            let result = f(&mut self.keys);
            self.first_timer = self
                .keys
                .range(WaitCondition::Timer { deadline_ns: 0 }..)
                .next()
                .and_then(|(key, _)| match key {
                    WaitCondition::Timer { deadline_ns } => Some(*deadline_ns),
                    _ => None,
                });
            return result;
        }
        let WaitCondition::BorrowReleased { holder, .. } = on else {
            return f(&mut self.keys);
        };
        let before = self.keys.contains_key(on);
        let result = f(&mut self.keys);
        match (before, self.keys.contains_key(on)) {
            (false, true) => *self.borrow_keys.entry(holder.clone()).or_default() += 1,
            (true, false) => {
                let count = self
                    .borrow_keys
                    .get_mut(holder)
                    .expect("indexed borrow condition");
                *count -= 1;
                if *count == 0 {
                    self.borrow_keys.remove(holder);
                }
            }
            _ => {}
        }
        result
    }
}

fn index(on: &WaitCondition) -> usize {
    use WaitCondition::*;
    let id = match on {
        Activity(id) | InterfaceReply(id) | Model(id) => id,
        Event { subscription } => subscription,
        EventSources(wait) => &wait.activity,
        BorrowReleased { holder, .. } => holder,
        Code { flow, .. } => flow,
        Binding { environment, .. } => environment,
        StreamFault { activity } => activity,
        Timer { .. } => return 0,
    };
    rows::index(id)
}

struct Lane {
    occupied: AtomicBool,
    has_deadlines: AtomicBool,
    data: Cell<WaitLane>,
    first_due: AtomicU64,
    // Preserve an explicitly registered u64::MAX for the clock-only dispatcher.
    due_at_max: AtomicBool,
}
pub(super) struct Partitions {
    lanes: Vec<Lane>,
    pub alarm_dirty: AtomicBool,
}
impl Partitions {
    pub fn new<L: Locked<WaitLane> + Send + Sync + 'static>(
        lock: impl Fn(WaitLane) -> L,
    ) -> Arc<Self> {
        Arc::new(Self {
            alarm_dirty: AtomicBool::new(true),
            lanes: (0..rows::SHARDS)
                .map(|_| Lane {
                    occupied: AtomicBool::new(false),
                    has_deadlines: AtomicBool::new(false),
                    first_due: AtomicU64::new(u64::MAX),
                    due_at_max: AtomicBool::new(false),
                    data: Cell::new(lock(WaitLane::default())),
                })
                .collect(),
        })
    }
    pub fn take_external(&self, key: &WaitCondition) -> Option<WaitIds> {
        let lane = &self.lanes[index(key)];
        if !lane.occupied.load(Ordering::Acquire) {
            return None;
        }
        lane.data.with(|s| {
            let ids = s.keys.remove(key);
            lane.occupied.store(!s.keys.is_empty(), Ordering::Release);
            ids
        })
    }
    pub fn deadline(&self, on: &WaitCondition) -> Option<u64> {
        let lane = &self.lanes[index(on)];
        if !lane.has_deadlines.load(Ordering::Acquire) {
            return None;
        }
        lane.data.with(|s| s.deadlines.get(on).copied())
    }
    // Called with the lane locked. Only a changed minimum needs an alarm recheck.
    fn publish_head(&self, lane: &Lane, data: &WaitLane) {
        let head = data.first_due();
        let next = head.unwrap_or(u64::MAX);
        if lane.first_due.load(Ordering::Relaxed) != next {
            lane.first_due.store(next, Ordering::Release);
            self.alarm_dirty.store(true, Ordering::Release);
        }
        let at_max = head == Some(u64::MAX);
        if lane.due_at_max.load(Ordering::Relaxed) != at_max {
            lane.due_at_max.store(at_max, Ordering::Release);
        }
    }

    pub fn next_alarm(&self) -> u64 {
        self.lanes
            .iter()
            .map(|lane| lane.first_due.load(Ordering::Acquire))
            .min()
            .unwrap()
    }

    pub fn set_deadline(&self, on: &WaitCondition, at: Option<u64>) {
        let lane = &self.lanes[index(on)];
        if at.is_none() && !lane.has_deadlines.load(Ordering::Acquire) {
            return;
        }
        lane.data.with(|s| {
            s.set_deadline(on, at);
            let has_deadlines = !s.deadlines.is_empty();
            if lane.has_deadlines.load(Ordering::Relaxed) != has_deadlines {
                lane.has_deadlines.store(has_deadlines, Ordering::Release);
            }
            self.publish_head(lane, s);
        });
    }
    pub fn contains(&self, key: &WaitCondition) -> bool {
        let lane = &self.lanes[index(key)];
        lane.occupied.load(Ordering::Acquire) && lane.data.with(|s| s.keys.contains_key(key))
    }
}
#[derive(Default)]
pub(super) struct Waiters {
    local: WaitLane,
    pub partitions: Option<Arc<Partitions>>,
}
impl Waiters {
    pub fn install_partitions(&mut self, partitions: Arc<Partitions>) {
        // Queue assembly can follow deadline registration, or even expiry before
        // the first waiter. Only outstanding alarms should be armed again.
        let transfer = |old: &mut WaitLane| {
            for (on, at) in core::mem::take(&mut old.deadlines) {
                let armed = old.alarms.remove(&(at, on.clone()));
                let lane = &partitions.lanes[index(&on)];
                lane.data.with(|new| {
                    if armed {
                        new.alarms.insert((at, on.clone()));
                    }
                    new.deadlines.insert(on, at);
                    lane.has_deadlines.store(true, Ordering::Release);
                    partitions.publish_head(lane, new);
                });
            }
        };
        if let Some(old) = &self.partitions {
            for lane in &old.lanes {
                if lane.has_deadlines.load(Ordering::Acquire) {
                    lane.data.with(transfer);
                }
            }
        } else {
            transfer(&mut self.local);
        }
        self.partitions = Some(partitions);
    }

    fn read<R>(&self, i: usize, f: impl FnOnce(&WaitLane) -> R) -> R {
        match &self.partitions {
            Some(p) => p.lanes[i].data.with(|s| f(s)),
            None => f(&self.local),
        }
    }
    fn update<R>(&mut self, on: &WaitCondition, f: impl FnOnce(&mut Map) -> R) -> R {
        if let Some(p) = &self.partitions {
            let lane = &p.lanes[index(on)];
            lane.data.with(|s| {
                let result = s.update(on, f);
                if matches!(on, WaitCondition::Timer { .. }) {
                    p.publish_head(lane, s);
                }
                let occupied = !s.keys.is_empty();
                if lane.occupied.load(Ordering::Relaxed) != occupied {
                    lane.occupied.store(occupied, Ordering::Release);
                }
                result
            })
        } else {
            self.local.update(on, f)
        }
    }
    pub fn add(&mut self, on: &WaitCondition, id: ObjectId) {
        self.update(on, |m| m.entry(on.clone()).or_default().insert(id));
    }
    pub fn unlink(&mut self, on: &WaitCondition, id: &ObjectId) -> bool {
        self.update(on, |m| {
            let Some(ids) = m.get_mut(on) else {
                return false;
            };
            let removed = ids.remove(id);
            if ids.len() == 0 {
                m.remove(on);
            }
            removed
        })
    }
    pub fn take(&mut self, on: &WaitCondition) -> Option<WaitIds> {
        if self
            .partitions
            .as_ref()
            .is_some_and(|p| !p.lanes[index(on)].occupied.load(Ordering::Acquire))
        {
            return None;
        }
        self.update(on, |m| m.remove(on))
    }
    pub fn for_key<R>(
        &self,
        on: &WaitCondition,
        f: impl FnOnce(Option<&WaitIds>) -> R,
    ) -> R {
        if self
            .partitions
            .as_ref()
            .is_some_and(|p| !p.lanes[index(on)].occupied.load(Ordering::Acquire))
        {
            return f(None);
        }
        self.read(index(on), |lane| f(lane.keys.get(on)))
    }
    pub fn contains(&self, on: &WaitCondition) -> bool {
        self.for_key(on, |ids| ids.is_some_and(|ids| ids.len() != 0))
    }
    pub fn has_incoming(&self, id: &ObjectId) -> bool {
        self.read(rows::index(id), |lane| {
            lane.keys.contains_key(&WaitCondition::Activity(id.clone()))
                || lane.borrow_keys.contains_key(id)
        })
    }
    pub fn deadline(&self, on: &WaitCondition) -> Option<u64> {
        match &self.partitions {
            Some(p) => p.deadline(on),
            None => self.local.deadlines.get(on).copied(),
        }
    }

    pub fn set_deadline(&mut self, on: &WaitCondition, deadline: Option<u64>) {
        match &self.partitions {
            Some(p) => p.set_deadline(on, deadline),
            None => self.local.set_deadline(on, deadline),
        }
    }

    pub fn earliest_deadline(&self) -> Option<u64> {
        let Some(p) = &self.partitions else {
            return self.local.first_due();
        };
        let at = p.next_alarm();
        (at != u64::MAX
            || p.lanes
                .iter()
                .any(|lane| lane.due_at_max.load(Ordering::Acquire)))
        .then_some(at)
    }

    pub fn due(&mut self, through: u64) -> Vec<WaitCondition> {
        let mut due: Vec<_> =
            self.timers(through, |timers| timers.map(|(on, _)| on.clone()).collect());
        let mut alarms = Vec::new();
        if let Some(p) = &self.partitions {
            for lane in &p.lanes {
                if lane.first_due.load(Ordering::Acquire) <= through {
                    lane.data.with(|s| {
                        s.take_due(through, &mut alarms);
                        p.publish_head(lane, s);
                    });
                }
            }
            // Match the coordinator's ordering when multiple keys expire on one tick.
            alarms.sort_unstable();
        } else {
            self.local.take_due(through, &mut alarms);
        }
        due.extend(alarms.into_iter().map(|(_, on)| on));
        due
    }
    pub fn timers<R>(
        &self,
        through: u64,
        f: impl FnOnce(alloc::collections::btree_map::Range<'_, WaitCondition, WaitIds>) -> R,
    ) -> R {
        let low = WaitCondition::Timer { deadline_ns: 0 };
        self.read(0, |m| {
            f(m.keys.range(
                low..=WaitCondition::Timer {
                    deadline_ns: through,
                },
            ))
        })
    }
    pub fn is_empty(&self) -> bool {
        match &self.partitions {
            Some(p) => p.lanes.iter().all(|l| !l.occupied.load(Ordering::Acquire)),
            None => self.local.keys.is_empty(),
        }
    }
    pub fn snapshot(&self) -> Map {
        let Some(p) = &self.partitions else {
            return self.local.keys.clone();
        };
        let mut all = Map::new();
        for lane in &p.lanes {
            if lane.occupied.load(Ordering::Acquire) {
                lane.data.with(|s| all.extend(s.keys.clone()));
            }
        }
        all
    }
}
