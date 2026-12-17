//! Per-producer CPU ready queues. Tickets preserve FIFO across idle-CPU steals.
use crate::{Cell, rows::RowKey};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BinaryHeap, VecDeque},
    sync::Arc,
    vec::Vec,
};
use core::{
    cmp::Reverse,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use iface_object::ObjectId;
use iface_platform::{CpuId, Locked};

// Pay for an ordinary burst when a lane is installed. After an oversized
// burst drains, keep the same reserve as a newly installed lane.
pub(super) const RETAINED_TICKETS: usize = 16;
pub(super) const STEAL_AGE_NS: u64 = 8_000;

#[derive(Clone, Copy)]
struct Eligibility {
    local: bool,
    now: u64,
}
impl Eligibility {
    const LOCAL: Self = Self {
        local: true,
        now: 0,
    };
    fn allows(self, queued_at: u64) -> bool {
        self.local || self.now.saturating_sub(queued_at) >= STEAL_AGE_NS
    }
}

pub(super) type Priority = (i32, usize, usize);
pub(super) type Selection = (Priority, Reverse<u64>);

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) struct LaneOrder {
    pub required: Option<CpuId>,
    pub priority: Priority,
}

#[derive(Clone, Copy, Default)]
pub struct Queued {
    number: u128,
    owner: Option<u128>,
    ready_ns: u64,
}

impl Queued {
    pub(super) fn new(number: u128, agent: &ObjectId) -> Self {
        Self {
            number,
            owner: (agent.kind == "agent").then_some(agent.random),
            ready_ns: 0,
        }
    }
}

pub struct ReadyLane<T = Queued> {
    orders: BTreeMap<u64, (T, LaneOrder)>,
    entries: VecDeque<(u64, Option<T>)>,
    // An existing ticket can become runnable after younger ones were granted.
    automatic: VecDeque<(u64, T)>,
    live: usize,
    next_epoch: u64,
    last_ready_ns: u64,
    weighted: [Option<Box<WeightedTickets>>; 2],
    // Mirrors the revision published by this lane while holding its queue lock.
    unweighted_revision: u64,
}

/// Materialized only by a contended consumer. Ticket numbers increase in each
/// lane, so a later decision need only inspect newly appended entries. Stale
/// candidates are removed at the head; rebuilding bounds space after a burst.
#[derive(Default)]
struct WeightedTickets {
    revision: u64,
    through: Option<u64>,
    heap: BinaryHeap<((usize, usize), Reverse<u64>, u128)>,
    // A yielding Agent often appends another ticket on this lane. Its weight
    // remains valid until the graph publishes a different revision.
    last_weight: Option<(u128, (usize, usize))>,
}

impl<T> Default for ReadyLane<T> {
    fn default() -> Self {
        Self {
            orders: BTreeMap::new(),
            entries: VecDeque::new(),
            automatic: VecDeque::new(),
            live: 0,
            next_epoch: 0,
            last_ready_ns: 0,
            weighted: [None, None],
            unweighted_revision: 0,
        }
    }
}

impl<T: Copy> ReadyLane<T> {
    fn reserved() -> Self {
        Self {
            entries: VecDeque::with_capacity(RETAINED_TICKETS),
            automatic: VecDeque::with_capacity(RETAINED_TICKETS),
            ..Self::default()
        }
    }

    fn push(&mut self, ticket: u64, id: T, automatic: bool) {
        if automatic {
            self.automatic.push_back((ticket, id));
        }
        self.entries.push_back((ticket, Some(id)));
        self.live += 1;
    }

    fn promote(&mut self, ticket: u64, id: T) {
        if self.weighted[1]
            .as_ref()
            .and_then(|weights| weights.through)
            .is_some_and(|last| ticket <= last)
        {
            self.weighted[1] = None;
        }
        let pos = self.automatic.partition_point(|(t, _)| *t < ticket);
        self.automatic.insert(pos, (ticket, id));
    }

    fn item(&self, ticket: u64) -> Option<T> {
        let i = self
            .entries
            .binary_search_by_key(&ticket, |(t, _)| *t)
            .ok()?;
        self.entries[i].1
    }

    fn first(&self, automatic: bool) -> Option<(u64, &T)> {
        if automatic {
            return self.automatic.front().map(|(t, id)| (*t, id));
        }
        let (ticket, id) = self.entries.front()?;
        Some((*ticket, id.as_ref()?))
    }

    fn iter(&self) -> impl Iterator<Item = (u64, &T)> {
        self.entries
            .iter()
            .filter_map(|(t, id)| Some((*t, id.as_ref()?)))
    }

    fn after(&self, ticket: u64, automatic: bool) -> Option<(u64, &T)> {
        if automatic {
            let pos = self.automatic.partition_point(|(t, _)| *t <= ticket);
            return self.automatic.get(pos).map(|(t, id)| (*t, id));
        }
        let i = self.entries.partition_point(|(t, _)| *t <= ticket);
        self.entries
            .range(i..)
            .find_map(|(t, id)| Some((*t, id.as_ref()?)))
    }

    fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        self.weighted = [None, None];
        self.entries
            .retain(|(_, id)| id.as_ref().is_some_and(&keep));
        self.automatic.retain(|(_, id)| keep(id));
        self.orders.retain(|_, (id, _)| keep(id));
        self.live = self.entries.len();
        self.trim_idle();
    }

    fn set_order(&mut self, ticket: u64, id: T, order: LaneOrder) {
        if order == LaneOrder::default() {
            self.orders.remove(&ticket);
        } else {
            self.orders.insert(ticket, (id, order));
        }
    }

    fn trim_idle(&mut self) {
        if self.live == 0 {
            self.weighted = [None, None];
            if self.entries.capacity() > RETAINED_TICKETS {
                self.entries.shrink_to(RETAINED_TICKETS);
            }
            if self.automatic.capacity() > RETAINED_TICKETS {
                self.automatic.shrink_to(RETAINED_TICKETS);
            }
        }
    }

    // Retiring an interior ticket never shifts its live neighbours. Compact
    // only after enough removals to pay for walking the remaining entries.
    fn take(&mut self, ticket: u64) -> Option<T> {
        let id = if self.entries.front()?.0 == ticket {
            let (_, id) = self.entries.pop_front()?;
            id?
        } else if self.entries.back()?.0 == ticket {
            self.entries.pop_back()?.1?
        } else {
            // Tickets produced by this lane often form a contiguous run.
            // Other producers or compaction can introduce gaps.
            let offset = usize::try_from(ticket.checked_sub(self.entries.front()?.0)?).ok()?;
            let index = if self
                .entries
                .get(offset)
                .is_some_and(|entry| entry.0 == ticket)
            {
                offset
            } else {
                self.entries
                    .binary_search_by_key(&ticket, |entry| entry.0)
                    .ok()?
            };
            self.entries[index].1.take()?
        };
        if self.automatic.front().is_some_and(|x| x.0 == ticket) {
            self.automatic.pop_front();
        } else if self.automatic.back().is_some_and(|x| x.0 == ticket) {
            self.automatic.pop_back();
        } else if let Ok(pos) = self.automatic.binary_search_by_key(&ticket, |x| x.0) {
            self.automatic.remove(pos);
        }
        for weights in self.weighted.iter_mut().flatten() {
            if weights.heap.peek().is_some_and(|(_, t, _)| t.0 == ticket) {
                weights.heap.pop();
            }
        }
        self.orders.remove(&ticket);
        self.live -= 1;
        while self.entries.front().is_some_and(|(_, id)| id.is_none()) {
            self.entries.pop_front();
        }
        if self.entries.len() - self.live > self.live {
            self.entries.retain(|(_, id)| id.is_some());
        }
        self.trim_idle();
        Some(id)
    }
}

/// Compare the same eligible tickets both ways at the decision point. A
/// counter is charged only after the winning ticket is successfully taken.
#[derive(Default)]
struct Choices {
    ranked: Option<(Selection, usize, u128)>,
    ordinary: Option<(Selection, usize, u128)>,
}

impl Choices {
    fn consider(
        &mut self,
        lane: usize,
        ticket: u64,
        item: Queued,
        order: LaneOrder,
        weight: (usize, usize),
        below: Option<Selection>,
    ) {
        let ordinary = (order.priority, Reverse(ticket));
        let ranked = ((order.priority.0, weight.0, weight.1), Reverse(ticket));
        if below.is_some_and(|limit| ranked >= limit) {
            return;
        }
        self.update_ranked(ranked, lane, item.number);
        self.update_ordinary(ordinary, lane, item.number);
    }

    fn update_ranked(&mut self, rank: Selection, lane: usize, number: u128) {
        if self.ranked.is_none_or(|(key, _, _)| rank > key) {
            self.ranked = Some((rank, lane, number));
        }
    }

    fn update_ordinary(&mut self, rank: Selection, lane: usize, number: u128) {
        if self.ordinary.is_none_or(|(key, _, _)| rank > key) {
            self.ordinary = Some((rank, lane, number));
        }
    }

    fn result(self) -> Option<(Selection, usize, u128, bool)> {
        let (rank, lane, id) = self.ranked?;
        Some((rank, lane, id, self.ordinary?.2 != id))
    }
}

impl ReadyLane<Queued> {
    // Tickets are unique across lanes. The Ready clock orders independent
    // producers. A tie advances only this lane's logical clock; steal age
    // is always tested against the separate physical admission time.
    fn issue(&mut self, lane: usize, stride: u64, now: u64) -> u64 {
        let epoch = (now & !(stride - 1)).max(self.next_epoch);
        self.next_epoch = epoch
            .checked_add(stride)
            .expect("ready ticket space exhausted");
        epoch + lane as u64
    }

    fn select(
        &self,
        cpu: CpuId,
        automatic: bool,
        below: Option<Selection>,
        age: Eligibility,
    ) -> Option<(Selection, Queued)> {
        let eligible = |key: Selection| below.is_none_or(|limit| key < limit);
        let plain = |ticket, item: &Queued| {
            let key = (Priority::default(), Reverse(ticket));
            eligible(key) && age.allows(item.ready_ns) && !self.orders.contains_key(&ticket)
        };
        let ordinary = if automatic {
            self.automatic
                .iter()
                .find(|(t, item)| plain(*t, item))
                .copied()
        } else {
            self.iter()
                .find(|(t, item)| plain(*t, item))
                .map(|(t, id)| (t, *id))
        }
        .map(|(t, id)| ((Priority::default(), Reverse(t)), id));
        self.orders
            .iter()
            .filter_map(|(&t, &(id, order))| {
                let key = (order.priority, Reverse(t));
                (eligible(key)
                    && (order.required == Some(cpu) || age.allows(id.ready_ns))
                    && order.required.is_none_or(|c| c == cpu)
                    && (!automatic || self.automatic.binary_search_by_key(&t, |e| e.0).is_ok()))
                .then_some((key, id))
            })
            .chain(ordinary)
            .max_by_key(|(key, _)| *key)
    }

    fn push_queued(&mut self, ticket: u64, mut item: Queued, automatic: bool) {
        item.ready_ns = self.last_ready_ns.max(item.ready_ns);
        self.last_ready_ns = item.ready_ns;
        // A yielding publisher often keeps the same weight. Advance only an
        // existing, caught-up index, without allocating on the producer path.
        // The next selection verifies the graph revision before using it.
        for kind in 0..=usize::from(automatic) {
            let Some(index) = &mut self.weighted[kind] else {
                continue;
            };
            let Some((owner, weight)) = index.last_weight else {
                continue;
            };
            let previous = if kind == 0 {
                self.entries.back().map(|row| row.0)
            } else {
                self.automatic.back().map(|row| row.0)
            };
            if Some(owner) == item.owner && previous <= index.through {
                if weight != (0, 0) {
                    if index.heap.len() == index.heap.capacity() {
                        continue;
                    }
                    index.heap.push((weight, Reverse(ticket), item.number));
                }
                index.through = Some(ticket);
            }
        }
        self.push(ticket, item, automatic);
    }

    fn strongest(
        &mut self,
        automatic: bool,
        graph: &crate::subscriptions::SubscriptionGraph,
    ) -> Option<((usize, usize), u64, u128)> {
        let index = self.weighted[usize::from(automatic)].get_or_insert_with(Default::default);
        let revision = graph.revision();
        let count = if automatic {
            self.automatic.len()
        } else {
            self.live
        };
        let retained = count.saturating_mul(2).max(RETAINED_TICKETS);
        if index.revision != revision || index.heap.len() > retained {
            index.heap.clear();
            if index.heap.capacity() > retained.saturating_mul(2) {
                index.heap.shrink_to(retained);
            }
            index.through = None;
            index.revision = revision;
            index.last_weight = None;
        }
        let through = index.through;
        // The heap orders these entries by weight and ticket. Walking back to
        // the last indexed ticket costs only the number of new entries.
        let mut append = |ticket, item: Queued| {
            let weight = item.owner.map_or((0, 0), |owner| {
                if let Some((cached, weight)) = index.last_weight
                    && cached == owner
                {
                    return weight;
                }
                let weight = graph.weight(owner);
                index.last_weight = Some((owner, weight));
                weight
            });
            if weight != (0, 0) {
                index.heap.push((weight, Reverse(ticket), item.number));
            }
        };
        if automatic {
            for &(t, item) in self
                .automatic
                .iter()
                .rev()
                .take_while(|(t, _)| Some(*t) > through)
            {
                append(t, item);
            }
            index.through = through.max(self.automatic.back().map(|(t, _)| *t));
        } else {
            for &(t, item) in self
                .entries
                .iter()
                .rev()
                .take_while(|(t, _)| Some(*t) > through)
            {
                if let Some(item) = item {
                    append(t, item);
                }
            }
            index.through = through.max(self.entries.back().map(|(t, _)| *t));
        }
        while let Some(&(weight, Reverse(ticket), number)) = index.heap.peek() {
            let live = if automatic {
                self.automatic.back().is_some_and(|(t, _)| *t == ticket)
                    || self
                        .automatic
                        .binary_search_by_key(&ticket, |(t, _)| *t)
                        .is_ok()
            } else {
                self.entries
                    .back()
                    .is_some_and(|(t, id)| *t == ticket && id.is_some())
                    || self
                        .entries
                        .binary_search_by_key(&ticket, |(t, _)| *t)
                        .is_ok_and(|at| self.entries[at].1.is_some())
            };
            if live {
                return Some((weight, ticket, number));
            }
            index.heap.pop();
        }
        None
    }

    /// A complete all-ticket index also covers the executable subset. A
    /// partial age scan or an automatic-only index cannot certify a lane.
    fn publish_unweighted(&mut self, lane: &Lane) {
        let Some(index) = &self.weighted[0] else { return };
        if self.unweighted_revision != index.revision
            && index.heap.is_empty()
            && self.entries.back().is_some_and(|(t, _)| Some(*t) <= index.through)
        {
            self.unweighted_revision = index.revision;
            lane.unweighted_revision.store(index.revision, Ordering::Release);
        }
    }

    fn graph_choices(
        &mut self,
        lane: usize,
        cpu: CpuId,
        automatic: bool,
        below: Option<Selection>,
        graph: &crate::subscriptions::SubscriptionGraph,
        age: Eligibility,
        choices: &mut Choices,
    ) {
        // Competing carriers also revisit short lanes. Index their tickets
        // once per graph revision. A singleton needs only one weight lookup.
        let count = if automatic { self.automatic.len() } else { self.live };
        if count > 1
            && self.orders.is_empty()
            && below.is_none()
            && age.allows(self.last_ready_ns)
        {
            if let Some((ticket, &first)) = self.first(automatic) {
                // With no explicit orders FIFO and dependency rank each have one
                // lane winner. Merge each into its own cross-lane comparison.
                let fifo = (Priority::default(), Reverse(ticket));
                choices.update_ordinary(fifo, lane, first.number);
                match self.strongest(automatic, graph) {
                    Some(((subscribers, depth), t, number)) => {
                        choices.update_ranked(((0, subscribers, depth), Reverse(t)), lane, number);
                    }
                    None => choices.update_ranked(fifo, lane, first.number),
                }
            }
            return;
        }
        let mut observe = |ticket, item: Queued| {
            let order = self
                .orders
                .get(&ticket)
                .map(|(_, o)| *o)
                .unwrap_or_default();
            if order.required.is_none_or(|required| required == cpu)
                && (order.required == Some(cpu) || age.allows(item.ready_ns))
            {
                let weight = item.owner.map_or((0, 0), |owner| graph.weight(owner));
                choices.consider(lane, ticket, item, order, weight, below);
            }
        };
        if automatic {
            for &(ticket, item) in &self.automatic {
                observe(ticket, item);
            }
        } else {
            for (ticket, &item) in self.iter() {
                observe(ticket, item);
            }
        }
    }
}

fn activity_id(number: u128) -> ObjectId {
    ObjectId {
        kind: crate::rows::KIND.into(),
        random: number,
    }
}

#[repr(align(64))]
struct Lane {
    head: AtomicU64,
    automatic_head: AtomicU64,
    head_ns: [AtomicU64; 2],
    next_steal_check: [AtomicU64; 2],
    notified_head: AtomicU64,
    revision: AtomicU64,
    ready: AtomicUsize,
    automatic: AtomicUsize,
    running: AtomicUsize,
    changed: AtomicU64,
    rank_scans: AtomicU64,
    unweighted_revision: AtomicU64,
    data: Cell<ReadyLane>,
}

impl Lane {
    fn head(&self, automatic: bool) -> u64 {
        if automatic {
            &self.automatic_head
        } else {
            &self.head
        }
        .load(Ordering::Acquire)
    }
}

pub(super) struct Pools {
    lanes: Vec<Lane>,
    ordered_lanes: AtomicUsize,
    graph: Option<Arc<crate::subscriptions::SubscriptionGraph>>,
    stride: u64,
}

impl Pools {
    fn edit<R>(&self, index: usize, f: impl FnOnce(&mut ReadyLane) -> R) -> R {
        let lane = &self.lanes[index];
        lane.data.with(|q| {
            let before = q.live;
            let had_orders = !q.orders.is_empty();
            let result = f(q);
            match (had_orders, q.orders.is_empty()) {
                (false, false) => {
                    self.ordered_lanes.fetch_add(1, Ordering::Release);
                }
                (true, true) => {
                    self.ordered_lanes.fetch_sub(1, Ordering::Release);
                }
                _ => {}
            }
            let after = q.live;
            self.update_head(lane, q, before, after);
            result
        })
    }
    fn update_head(&self, lane: &Lane, q: &mut ReadyLane, before: usize, after: usize) {
        if before != after {
            // The lane lock serializes writers. Bracket publication of the head
            // and population so observers need never queue behind a ranking scan.
            let revision = lane.revision.load(Ordering::Relaxed);
            lane.revision.store(revision.wrapping_add(1), Ordering::Release);
            // Removal and promotion only select from the certified set. Clear
            // its proof before a new admission becomes visible to a consumer.
            if after > before && q.unweighted_revision != 0 {
                q.unweighted_revision = 0;
                lane.unweighted_revision.store(0, Ordering::Release);
            }
            for automatic in [false, true] {
                lane.head_ns[usize::from(automatic)].store(q.first(automatic).map_or(u64::MAX, |(_, i)| i.ready_ns), Ordering::Release);
            }
            let head = q.first(false).map_or(u64::MAX, |item| item.0);
            lane.head.store(head, Ordering::Release);
            lane.automatic_head
                .store(q.first(true).map_or(u64::MAX, |x| x.0), Ordering::Release);
            lane.ready.store(q.live, Ordering::Release);
            lane.automatic.store(q.automatic.len(), Ordering::Release);
            lane.revision.store(revision.wrapping_add(2), Ordering::Release);
        }
    }

    pub fn try_enqueue(
        &self,
        cpu: CpuId,
        mut item: Queued,
        now: u64,
        automatic: bool,
        commit: impl FnOnce(&mut dyn FnMut() -> (usize, u64)) -> bool,
    ) -> bool {
        let lane = &self.lanes[cpu as usize % self.lanes.len()];
        lane.data
            .try_with(|q| {
                if q.entries.len() == q.entries.capacity()
                    || (automatic && q.automatic.len() == q.automatic.capacity())
                {
                    return false;
                }
                commit(&mut || {
                    let before = q.live;
                    let ticket = q.issue(cpu as usize % self.lanes.len(), self.stride, now);
                    item.ready_ns = now;
                    q.push_queued(ticket, item, automatic);
                    self.update_head(lane, q, before, q.live);
                    (cpu as usize % self.lanes.len(), ticket)
                })
            })
            .unwrap_or(false)
    }

    pub fn len(&self) -> usize {
        // Acquire the count after its even revision. Observing a newer count
        // also observes its preceding odd store on the validation pass. Each
        // revision only advances, so an unchanged sum certifies a common cut
        // at the end of the first pass (barring a full u64 wrap during a read).
        'retry: loop {
            let mut total = 0;
            let mut sampled = 0u64;
            for lane in &self.lanes {
                let revision = lane.revision.load(Ordering::Acquire);
                if revision & 1 != 0 {
                    core::hint::spin_loop();
                    continue 'retry;
                }
                total += lane.ready.load(Ordering::Acquire);
                sampled = sampled.wrapping_add(revision);
            }
            let observed = self.lanes.iter().fold(0u64, |sum, lane| {
                sum.wrapping_add(lane.revision.load(Ordering::Acquire))
            });
            if sampled == observed {
                return total;
            }
        }
    }
    pub fn new<L: Locked<ReadyLane> + Send + Sync + 'static>(
        cpus: usize,
        lock: impl Fn(ReadyLane) -> L,
        graph: Option<Arc<crate::subscriptions::SubscriptionGraph>>,
    ) -> Arc<Self> {
        assert!(cpus > 0);
        Arc::new(Self {
            lanes: (0..cpus)
                .map(|_| Lane {
                    head: AtomicU64::new(u64::MAX),
                    automatic_head: AtomicU64::new(u64::MAX),
                    head_ns: core::array::from_fn(|_| AtomicU64::new(u64::MAX)),
                    next_steal_check: core::array::from_fn(|_| AtomicU64::new(0)),
                    notified_head: AtomicU64::new(u64::MAX),
                    revision: AtomicU64::new(0),
                    ready: AtomicUsize::new(0),
                    automatic: AtomicUsize::new(0),
                    running: AtomicUsize::new(0),
                    changed: AtomicU64::new(0),
                    rank_scans: AtomicU64::new(0),
                    unweighted_revision: AtomicU64::new(0),
                    data: Cell::new(lock(ReadyLane::reserved())),
                })
                .collect(),
            ordered_lanes: AtomicUsize::new(0),
            graph,
            stride: cpus.next_power_of_two() as u64,
        })
    }

    pub fn crowded(&self, cpu: CpuId, automatic: bool) -> bool {
        let mut free = 0;
        let mut ready = 0;
        for (index, lane) in self.lanes.iter().enumerate() {
            if index == cpu as usize || lane.running.load(Ordering::Relaxed) == 0 {
                free += 1;
            }
            ready += if automatic {
                &lane.automatic
            } else {
                &lane.ready
            }
            .load(Ordering::Acquire);
            if ready > self.lanes.len() {
                return true;
            }
        }
        ready > free
    }

    /// Ranking requires both congestion and a choice among eligible tickets.
    /// Observe the per-lane counts once. If only one ticket can run, use the
    /// ordinary local-head/steal selection just as when ranking is disabled.
    fn can_reorder(&self, cpu: CpuId, now: u64, automatic: bool) -> bool {
        let mut ready = 0;
        let mut free = 0;
        let mut eligible = 0;
        for (index, lane) in self.lanes.iter().enumerate() {
            let age = self.age(cpu, index, now);
            if age.local || lane.running.load(Ordering::Relaxed) == 0 {
                free += 1;
            }
            let count = if automatic { &lane.automatic } else { &lane.ready };
            let count = count.load(Ordering::Acquire);
            ready += count;
            if eligible < 2 && count != 0
                && (age.local || age.allows(lane.head_ns[usize::from(automatic)].load(Ordering::Acquire)))
            {
                // A mature head can precede younger tickets. The final ranked
                // selection checks each ticket against the same cutoff.
                eligible += count;
            }
            if eligible >= 2 && ready > self.lanes.len() {
                return true;
            }
        }
        eligible >= 2 && ready > free
    }

    pub fn running(&self, cpu: CpuId, entered: bool) {
        let count = &self.lanes[cpu as usize % self.lanes.len()].running;
        if entered {
            count.fetch_add(1, Ordering::Relaxed);
        } else {
            count.fetch_sub(1, Ordering::Relaxed);
        }
    }

    pub fn record_choice(&self, cpu: CpuId, changed: bool) {
        if changed {
            self.lanes[cpu as usize % self.lanes.len()]
                .changed
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn changed_choices(&self) -> u64 {
        self.lanes
            .iter()
            .map(|lane| lane.changed.load(Ordering::Relaxed))
            .sum()
    }

    pub fn rank_scans(&self) -> u64 {
        self.lanes.iter().map(|lane| lane.rank_scans.load(Ordering::Relaxed)).sum()
    }

    // Ordinary carriers race each other, explicit consumers and receivers.
    // Promotion publishes the automatic head before requesting a carrier.
    // A later promotion or insertion will therefore provide its own handoff.
    pub fn has_automatic(&self) -> bool {
        self.lanes.iter().any(|lane| lane.head(true) != u64::MAX)
    }

    fn oldest(&self, automatic: bool) -> Option<(usize, u64)> {
        self.lanes
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.head(automatic)))
            .min_by_key(|&(_, n)| n)
            .filter(|&(_, n)| n != u64::MAX)
    }

    fn age(&self, cpu: CpuId, lane: usize, now: u64) -> Eligibility {
        Eligibility {
            local: lane == cpu as usize % self.lanes.len(),
            now,
        }
    }

    // An idle peer can become stealable at its admission time plus the
    // threshold. Cache the earliest next check on the consumer, separately
    // for manual and bound-executor claims. Ordinary local bursts only lock
    // their home lane.
    fn local_head(&self, cpu: CpuId, automatic: bool, now: u64) -> Option<(usize, u64)> {
        let home = cpu as usize % self.lanes.len();
        let lane = &self.lanes[home];
        let ticket = lane.head(automatic);
        if ticket == u64::MAX {
            return None;
        }
        let next_check = &lane.next_steal_check[usize::from(automatic)];
        if now >= next_check.load(Ordering::Relaxed) {
            let mut next = now.saturating_add(STEAL_AGE_NS);
            for (i, other) in self.lanes.iter().enumerate() {
                if i == home || other.head(automatic) >= ticket {
                    continue;
                }
                let at = other.head_ns[usize::from(automatic)].load(Ordering::Acquire);
                let eligible_at = at.saturating_add(STEAL_AGE_NS);
                if now >= eligible_at {
                    return None;
                }
                next = next.min(eligible_at);
            }
            next_check.store(next, Ordering::Relaxed);
        }
        Some((home, ticket))
    }

    pub fn take_local_first(&self, cpu: CpuId, id: &ObjectId, automatic: bool, now: u64) -> bool {
        if self.ordered_lanes.load(Ordering::Acquire) != 0
            || self.graph.as_ref().is_some_and(|g| g.may_rank()) && self.crowded(cpu, automatic)
        {
            return false;
        }
        let Some((lane, ticket)) = self.local_head(cpu, automatic, now) else {
            return false;
        };
        self.edit(lane, |q| {
            if q.first(automatic)
                .is_some_and(|(t, head)| t == ticket && head.number == id.random)
            {
                q.take(ticket);
                true
            } else {
                false
            }
        })
    }

    pub fn candidate(&self, automatic: bool) -> Option<(usize, u64, u128)> {
        loop {
            let (i, n) = self.oldest(automatic)?;
            if let Some(id) = self.lanes[i].data.with(|q| {
                q.first(automatic)
                    .filter(|item| item.0 == n)
                    .map(|(_, item)| item.number)
            }) {
                return Some((i, n, id));
            }
        }
    }
    pub fn select(
        &self,
        cpu: CpuId,
        now: u64,
        automatic: bool,
        below: Option<Selection>,
    ) -> Option<(Selection, usize, u128, bool)> {
        let ordered = self.ordered_lanes.load(Ordering::Acquire) != 0;
        let eligible_lanes = || {
            self.lanes.iter().enumerate().filter_map(|(i, lane)| {
                let age = self.age(cpu, i, now);
                let ticket = lane.head(automatic);
                (ticket != u64::MAX
                    && (ordered
                        || age
                            .allows(lane.head_ns[usize::from(automatic)].load(Ordering::Acquire))))
                .then_some((i, lane, age))
            })
        };
        if let Some(graph) = &self.graph && graph.may_rank() {
            let competing = if ordered || below.is_some() {
                self.crowded(cpu, automatic)
            } else {
                self.can_reorder(cpu, now, automatic)
            };
            if competing {
                graph.refresh_calls();
                let revision = graph.revision();
                if graph.populated()
                    && (ordered || below.is_some() || revision == 0 || eligible_lanes().any(|(_, lane, _)| {
                        lane.unweighted_revision.load(Ordering::Acquire) != revision
                    }))
                {
                    self.lanes[cpu as usize % self.lanes.len()].rank_scans.fetch_add(1, Ordering::Relaxed);
                    let mut choices = Choices::default();
                    for (i, lane, age) in eligible_lanes() {
                        lane.data.with(|q| {
                            q.graph_choices(i, cpu, automatic, below, graph, age, &mut choices);
                            q.publish_unweighted(lane);
                        });
                    }
                    return choices.result();
                }
            }
        }
        if !ordered {
            if below.is_none()
                && let Some((i, t)) = self.local_head(cpu, automatic, now)
            {
                if let Some(number) = self.lanes[i].data.with(|q| {
                    q.first(automatic)
                        .filter(|(ticket, _)| *ticket == t)
                        .map(|(_, item)| item.number)
                }) {
                    return Some(((Priority::default(), Reverse(t)), i, number, false));
                }
            }
            if below.is_none() {
                // The heads suffice to choose a mature victim. Revalidate the
                // ticket and its age under that one lane lock after selection.
                loop {
                    let (ticket, index, lane, age) = eligible_lanes()
                        .map(|(index, lane, age)| (lane.head(automatic), index, lane, age))
                        .min_by_key(|&(ticket, index, _, _)| (ticket, index))?;
                    if let Some(number) = lane.data.with(|q| {
                        let (head, item) = q.first(automatic)?;
                        (head == ticket && age.allows(item.ready_ns)).then_some(item.number)
                    }) {
                        return Some(((Priority::default(), Reverse(ticket)), index, number, false));
                    }
                }
            }
            if let Some((priority, Reverse(after))) = below && priority == Priority::default() {
                let mut best = None;
                for (i, lane, age) in eligible_lanes() {
                    let candidate = lane.data.with(|q| {
                        let (t, item) = q.after(after, automatic)?;
                        age.allows(item.ready_ns).then_some((t, i, item.number))
                    });
                    if let Some(row) = candidate
                        && best.is_none_or(|old| row < old)
                    {
                        best = Some(row);
                    }
                }
                return best.map(|(t, i, n)| ((Priority::default(), Reverse(t)), i, n, false));
            }
        }
        eligible_lanes().filter_map(|(i, lane, age)| lane.data
            .with(|q| q.select(cpu, automatic, below, age))
            .map(|(key, id)| (key, i, id.number, false)))
            .max_by_key(|(key, _, _, _)| *key)
    }

    pub fn notify_young_homes(&self, cpu: CpuId, now: u64, mut notify: impl FnMut(CpuId)) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        for (i, lane) in self.lanes.iter().enumerate() {
            let ticket = lane.head(true);
            let at = lane.head_ns[1].load(Ordering::Acquire);
            // One pinned handoff serves all peers that found this head too
            // young. Refused submissions remain armed in CarrierDispatch.
            if ticket == u64::MAX || at == u64::MAX || self.age(cpu, i, now).allows(at) {
                continue;
            }
            let eligible_at = at.saturating_add(STEAL_AGE_NS);
            earliest = Some(earliest.map_or(eligible_at, |old| old.min(eligible_at)));
            if lane.notified_head.load(Ordering::Relaxed) != ticket
                && lane.notified_head.swap(ticket, Ordering::AcqRel) != ticket
            {
                notify(i as CpuId);
            }
        }
        earliest
    }

    pub fn take(&self, lane: usize, ticket: u64) -> Option<u128> {
        self.edit(lane, |q| q.take(ticket)).map(|item| item.number)
    }
    pub fn snapshot(&self) -> Vec<(usize, u64, ObjectId)> {
        // Capture each ordered lane separately. A concurrent enqueue or claim
        // invalidates the capture. Merging owned iterators takes no lane locks.
        let mut lanes = loop {
            let lanes: Vec<_> = self
                .lanes
                .iter()
                .map(|lane| {
                    let revision = lane.revision.load(Ordering::Acquire);
                    let entries = if lane.head.load(Ordering::Acquire) == u64::MAX {
                        Vec::new()
                    } else {
                        lane.data.with(|q| {
                            q.iter()
                                .map(|(t, id)| (t, activity_id(id.number)))
                                .collect()
                        })
                    };
                    (revision, entries.into_iter())
                })
                .collect();
            if lanes
                .iter()
                .zip(&self.lanes)
                .all(|((revision, _), lane)| {
                    *revision & 1 == 0 && *revision == lane.revision.load(Ordering::Acquire)
                })
            {
                break lanes;
            }
        };
        let mut heads = BinaryHeap::new();
        let mut all = Vec::with_capacity(lanes.iter().map(|(_, l)| l.len()).sum());
        for (i, (_, lane)) in lanes.iter_mut().enumerate() {
            if let Some((ticket, id)) = lane.next() {
                heads.push(Reverse((ticket, i, id)));
            }
        }
        while let Some(Reverse((ticket, i, id))) = heads.pop() {
            all.push((i, ticket, id));
            if let Some((next, id)) = lanes[i].1.next() {
                heads.push(Reverse((next, i, id)));
            }
        }
        all
    }
}

#[derive(Default)]
pub(super) struct Ready {
    local: ReadyLane,
    pub graph: Option<Arc<crate::subscriptions::SubscriptionGraph>>,
    pub changed: u64,
    pub rank_scans: u64,
    pub pools: Option<Arc<Pools>>,
    ticket: u64,
}
impl Ready {
    pub fn push(
        &mut self,
        cpu: CpuId,
        mut item: Queued,
        now: u64,
        automatic: bool,
        order: LaneOrder,
    ) -> (usize, u64) {
        item.ready_ns = now;
        if let Some(p) = &self.pools {
            let lane = order.required.unwrap_or(cpu) as usize % p.lanes.len();
            p.edit(lane, |q| {
                let ticket = q.issue(lane, p.stride, now);
                q.push_queued(ticket, item, automatic);
                if order != LaneOrder::default() {
                    q.set_order(ticket, item, order);
                }
                (lane, ticket)
            })
        } else {
            // Sharded schedulers never use their fallback lane.
            if self.ticket == 0 {
                self.local = ReadyLane::reserved();
            }
            self.ticket = self
                .ticket
                .checked_add(1)
                .expect("ready ticket space exhausted");
            self.local.push_queued(self.ticket, item, automatic);
            if order != LaneOrder::default() {
                self.local.set_order(self.ticket, item, order);
            }
            (0, self.ticket)
        }
    }
    pub fn can_claim(&self, cpu: CpuId, now: u64, row: &RankedRow) -> bool {
        self.pools
            .as_ref()
            .is_none_or(|p| p.age(cpu, row.home as usize, now).allows(row.ready_ns))
    }

    pub fn set_order(&mut self, lane: usize, ticket: u64, item: Queued, order: LaneOrder) {
        if let Some(p) = &self.pools {
            p.edit(lane, |q| {
                let item = q.item(ticket).expect("live ready order");
                q.set_order(ticket, item, order);
            });
        } else {
            self.local.set_order(ticket, item, order);
        }
    }

    pub fn select(
        &mut self,
        cpu: CpuId,
        now: u64,
        automatic: bool,
        below: Option<Selection>,
    ) -> Option<(Selection, usize, u128, bool)> {
        match &self.pools {
            Some(p) => p.select(cpu, now, automatic, below),
            None if self.local.live > 1 && self.graph.as_ref().is_some_and(|g| g.populated()) => {
                self.rank_scans += 1;
                let mut choices = Choices::default();
                self.local.graph_choices(
                    0,
                    cpu,
                    automatic,
                    below,
                    self.graph.as_ref().unwrap(),
                    Eligibility::LOCAL,
                    &mut choices,
                );
                choices.result()
            }
            None => self
                .local
                .select(cpu, automatic, below, Eligibility::LOCAL)
                .map(|(key, id)| (key, 0, id.number, false)),
        }
    }

    pub fn promote(&mut self, lane: usize, ticket: u64, item: Queued) {
        if let Some(p) = &self.pools {
            let lane = &p.lanes[lane];
            lane.data.with(|q| {
                q.promote(ticket, q.item(ticket).expect("live promotion"));
                lane.head_ns[1].store(q.first(true).unwrap().1.ready_ns, Ordering::Release);
                lane.automatic.store(q.automatic.len(), Ordering::Release);
                lane.automatic_head
                    .store(q.first(true).unwrap().0, Ordering::Release);
            });
        } else {
            self.local.promote(ticket, item);
        }
    }

    pub fn first(&self, automatic: bool) -> Option<(usize, u64, ObjectId)> {
        match &self.pools {
            Some(p) => p
                .candidate(automatic)
                .map(|(lane, t, id)| (lane, t, activity_id(id))),
            None => self
                .local
                .first(automatic)
                .map(|(n, id)| (0, n, activity_id(id.number))),
        }
    }
    pub fn snapshot(&self) -> Vec<(usize, u64, ObjectId)> {
        match &self.pools {
            Some(p) => p.snapshot(),
            None => self
                .local
                .iter()
                .map(|(n, id)| (0, n, activity_id(id.number)))
                .collect(),
        }
    }
    pub fn len(&self) -> usize {
        self.pools
            .as_ref()
            .map_or_else(|| self.local.live, |p| p.len())
    }
    pub fn take(&mut self, lane: usize, ticket: u64) -> Option<u128> {
        match &self.pools {
            Some(p) => p.take(lane, ticket),
            None => self.local.take(ticket).map(|item| item.number),
        }
    }
    pub fn retain(&mut self, keep: impl Fn(&u128) -> bool) {
        if let Some(p) = &self.pools {
            for i in 0..p.lanes.len() {
                p.edit(i, |q| q.retain(|item| keep(&item.number)));
            }
        } else {
            self.local.retain(|item| keep(&item.number));
        }
    }
}

/// Group by required and preferred CPU. Within one group, priority and
/// original FIFO ticket determine its best eligible candidate on every CPU.
#[derive(Clone, Copy)]
pub(super) struct Rank {
    pub required: Option<CpuId>,
    pub preferred: Option<CpuId>,
    pub priority: Priority,
    pub ticket: u64,
}

type Placement = (Option<CpuId>, Option<CpuId>);
// Tickets enter in producer order. Rebuilding merges producer lanes by ticket,
// so each priority bucket keeps the same order as the original FIFO.
#[derive(Clone, Copy)]
pub(super) struct RankedRow {
    pub lane: usize,
    pub key: RowKey,
    pub home: CpuId,
    pub ready_ns: u64,
    // Only non-faulting cache hints. Slots can move and a snapshot can be
    // replaced. The claim always resolves the ID under its owning lock.
    pub lines: [usize; 4],
}

impl RankedRow {
    fn prefetch(&self) {
        for line in self.lines {
            core::intrinsics::prefetch_read_data::<u8, 3>(core::ptr::without_provenance(line));
        }
    }
}

type Placements = BTreeMap<Placement, ReadyLane<RankedRow>>;
type Candidate = (usize, u64, RowKey);

#[derive(Default)]
pub(super) struct Ranked {
    priorities: BTreeMap<Reverse<Priority>, Placements>,
    has_required: bool,
}

impl Ranked {
    pub fn insert(&mut self, rank: Rank, row: RankedRow, automatic: bool) {
        self.has_required |= rank.required.is_some();
        let bucket = self.priorities
            .entry(Reverse(rank.priority))
            .or_default()
            .entry((rank.required, rank.preferred))
            .or_default();
        if bucket.entries.back().is_none_or(|(t, _)| *t < rank.ticket) {
            bucket.push(rank.ticket, row, automatic);
        } else {
            // A shared policy bucket can receive a concurrent producer's older
            // timestamp after a newer one. Keep binary search and FIFO valid.
            let pos = bucket.entries.partition_point(|(t, _)| *t < rank.ticket);
            bucket.entries.insert(pos, (rank.ticket, Some(row)));
            bucket.live += 1;
            if automatic {
                bucket.promote(rank.ticket, row);
            }
        }
    }

    pub fn promote(&mut self, rank: Rank, row: RankedRow) {
        self.priorities
            .get_mut(&Reverse(rank.priority))
            .unwrap()
            .get_mut(&(rank.required, rank.preferred))
            .unwrap()
            .promote(rank.ticket, row);
    }

    pub fn remove(&mut self, rank: Rank) {
        let priority = Reverse(rank.priority);
        let placement = (rank.required, rank.preferred);
        if let Some(groups) = self.priorities.get_mut(&priority)
            && let Some(queue) = groups.get_mut(&placement)
        {
            queue.take(rank.ticket);
            if let Some((_, next)) = queue.first(false) {
                next.prefetch();
            }
            if queue.live == 0 {
                groups.remove(&placement);
                if groups.is_empty() {
                    self.priorities.remove(&priority);
                }
            }
        }
    }

    pub fn best(
        &self,
        cpu: CpuId,
        automatic: bool,
        available: impl Fn(&RankedRow) -> bool,
    ) -> Option<Candidate> {
        let first = |queue: &ReadyLane<RankedRow>| {
            if automatic {
                return queue
                    .automatic
                    .iter()
                    .find(|(_, row)| available(row))
                    .map(|&(t, row)| (row.lane, t, row.key));
            }
            let (ticket, row) = queue.iter().find(|(_, row)| available(row))?;
            Some((row.lane, ticket, row.key))
        };
        for groups in self.priorities.values() {
            // At equal priority an eligible preferred CPU wins even if another
            // CPU's ticket is older. Avoid reading the other producers' heads.
            let soft = groups.get(&(None, Some(cpu))).and_then(first);
            let preferred = if self.has_required {
                let pinned = groups.get(&(Some(cpu), Some(cpu))).and_then(first);
                soft.into_iter()
                    .chain(pinned)
                    .min_by_key(|&(_, ticket, _)| ticket)
            } else {
                soft
            };
            if preferred.is_some() {
                return preferred;
            }
            let movable = groups
                .iter()
                .filter_map(|(&(required, preferred), queue)| {
                    if preferred == Some(cpu) || required.is_some_and(|target| target != cpu) {
                        return None;
                    }
                    first(queue)
                })
                .min_by_key(|&(_, ticket, _)| ticket);
            if movable.is_some() {
                return movable;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranked_tickets_follow_new_work_promotions_removal_and_subscription_changes() {
        use iface_event::AgentSubscriptions;
        let owner = |random| ObjectId {
            kind: "agent".into(),
            random,
        };
        let graph = crate::subscriptions::SubscriptionGraph::new();
        let mut lane = ReadyLane::default();
        for ticket in 1..=32u64 {
            lane.push_queued(
                ticket,
                Queued::new(ticket.into(), &owner(ticket.into())),
                ticket != 17,
            );
        }
        graph.route(&owner(17), &owner(50), true);
        graph.route(&owner(24), &owner(51), true);
        let winner = |lane: &mut ReadyLane, automatic| {
            let mut choices = Choices::default();
            lane.graph_choices(
                0,
                0,
                automatic,
                None,
                &graph,
                Eligibility::LOCAL,
                &mut choices,
            );
            let (_, _, id, changed) = choices.result().unwrap();
            assert!(changed);
            id
        };
        assert_eq!(winner(&mut lane, false), 17);
        assert_eq!(winner(&mut lane, true), 24);
        lane.promote(17, Queued::new(17, &owner(17)));
        assert_eq!(winner(&mut lane, true), 17);
        lane.take(17);
        assert_eq!(winner(&mut lane, true), 24);
        lane.push_queued(33, Queued::new(33, &owner(17)), true);
        graph.route(&owner(17), &owner(52), true);
        assert_eq!(winner(&mut lane, false), 33);
        assert_eq!(winner(&mut lane, true), 33);
        graph.route(&owner(17), &owner(52), false);
        assert_eq!(winner(&mut lane, true), 24);

        let mut short = ReadyLane::default();
        short.push_queued(1, Queued::new(1, &owner(1)), true);
        short.push_queued(2, Queued::new(2, &owner(24)), true);
        assert_eq!(winner(&mut short, true), 2);
        assert!(short.weighted[1].is_some());
        short.push_queued(3, Queued::new(3, &owner(17)), true);
        graph.route(&owner(17), &owner(52), true);
        assert_eq!(winner(&mut short, true), 3);
        short.take(3);
        assert_eq!(winner(&mut short, true), 2);
    }

    #[test]
    fn empty_ready_lanes_trim_bursts_and_keep_space_for_ordinary_claims() {
        let mut q = ReadyLane::reserved();
        for size in [1, 3, 9] {
            for t in 0..size {
                q.push(t, t, true);
            }
            q.retain(|_| false);
            assert_eq!(q.entries.capacity(), RETAINED_TICKETS);
            assert_eq!(q.automatic.capacity(), RETAINED_TICKETS);
        }
        let count = 4 * RETAINED_TICKETS as u64;
        for ticket in 0..count {
            q.push(ticket, ticket, true);
        }
        let peak = q.entries.capacity();
        // A cancelled interior ticket and a live head must survive all partial drains.
        assert_eq!(q.take(2), Some(2));
        q.retain(|ticket| *ticket < 2);
        assert_eq!(q.entries.capacity(), peak);
        assert_eq!(q.take(0), Some(0));
        assert_eq!(q.first(true), Some((1, &1)));
        assert_eq!(q.take(1), Some(1));
        assert_eq!(q.entries.capacity(), RETAINED_TICKETS);
        assert_eq!(q.automatic.capacity(), RETAINED_TICKETS);
        for ticket in count..count + 4 {
            q.push(ticket, ticket, false);
            q.promote(ticket, ticket);
            q.take(ticket).unwrap();
        }
        assert_eq!(q.automatic.capacity(), RETAINED_TICKETS);
        for ticket in 0..count {
            q.push(ticket, ticket, false);
        }
        q.retain(|_| false);
        assert_eq!(q.entries.capacity(), RETAINED_TICKETS);
    }
}
