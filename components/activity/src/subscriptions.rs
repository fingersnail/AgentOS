//! Agent output subscriptions. Activity waits never enter this index.
use agent_base::sync::ThreadLock;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::ops::Bound::{Excluded, Unbounded};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use iface_event::AgentSubscriptions;
use iface_object::ObjectId;
use iface_platform::Locked;
mod calls;

const DEPTH: usize = 4;
const SHARDS: usize = 16;

#[derive(Default)]
struct Publisher {
    subscribers: BTreeMap<u128, usize>,
    // Valid only for the topology revision in which the path was measured.
    depth: Option<(u64, usize)>,
}

struct Shard {
    publishers: ThreadLock<BTreeMap<(u8, u128), Publisher>>,
    occupied: AtomicU64,
}

impl Shard {
    fn new() -> Self {
        Self {
            publishers: ThreadLock::new(BTreeMap::new()),
            occupied: AtomicU64::new(0),
        }
    }

    fn may_contain(&self, bucket: u8) -> bool {
        self.occupied.load(Ordering::Acquire) & (1 << bucket) != 0
    }
}

pub(super) struct SubscriptionGraph {
    shards: [Shard; SHARDS],
    publishers: AtomicUsize,
    revision: AtomicU64,
    calls: calls::Calls,
}

impl SubscriptionGraph {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            shards: core::array::from_fn(|_| Shard::new()),
            publishers: AtomicUsize::new(0),
            revision: AtomicU64::new(0),
            calls: calls::Calls::new(),
        })
    }

    pub fn populated(&self) -> bool {
        self.publishers.load(Ordering::Acquire) != 0
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn shard(&self, owner: u128) -> (&Shard, u8) {
        let hash = (owner ^ (owner >> 64)) as usize;
        (&self.shards[hash % SHARDS], ((hash / SHARDS) % 64) as u8)
    }

    // Only a contested dispatch needs depth. Read a bounded batch of outgoing
    // edges at a time, releasing the shard before following any of them.
    fn depth(&self, path: &mut [u128; DEPTH + 1], level: usize) -> usize {
        let owner = path[level];
        let (shard, bucket) = self.shard(owner);
        if level == DEPTH || !shard.may_contain(bucket) {
            return level;
        }
        let mut best = level;
        let mut after = Unbounded;
        loop {
            let mut next = [0; 8];
            let len = shard.publishers.with(|rows| {
                let Some(row) = rows.get(&(bucket, owner)) else { return 0 };
                let mut len = 0;
                for (&id, _) in row.subscribers.range((after, Unbounded)).take(next.len()) {
                    next[len] = id;
                    len += 1;
                }
                len
            });
            for &id in &next[..len] {
                if !path[..=level].contains(&id) {
                    path[level + 1] = id;
                    best = best.max(self.depth(path, level + 1));
                    if best == DEPTH {
                        return best;
                    }
                }
            }
            if len < next.len() {
                return best;
            }
            after = Excluded(next[len - 1]);
        }
    }

    pub fn weight(&self, owner: u128) -> (usize, usize) {
        let (shard, bucket) = self.shard(owner);
        loop {
            if !shard.may_contain(bucket) {
                return (0, 0);
            }
            let Some((revision, count, cached)) = shard.publishers.with(|rows| {
                rows.get(&(bucket, owner)).map(|row| (self.revision(), row.subscribers.len(), row.depth))
            }) else {
                return (0, 0);
            };
            if let Some((version, depth)) = cached && version == revision {
                return (count, depth);
            }
            let depth = self.depth(&mut [owner; DEPTH + 1], 0);
            let current = shard.publishers.with(|rows| {
                if self.revision() != revision {
                    return false;
                }
                let row = rows.get_mut(&(bucket, owner)).expect("unchanged publisher");
                row.depth = Some((revision, depth));
                true
            });
            if current {
                return (count, depth);
            }
        }
    }

    pub fn may_rank(&self) -> bool {
        self.populated() || self.calls.has_seen_calls()
    }

    pub fn refresh_calls(&self) {
        self.calls
            .drain(|publisher, subscriber, added| self.edge(publisher, subscriber, added));
    }

    fn edge(&self, publisher: u128, subscriber: u128, added: bool) {
        let (shard, bucket) = self.shard(publisher);
        let key = (bucket, publisher);
        shard.publishers.with(|rows| {
            if added {
                let row = rows.entry(key).or_default();
                let count = row.subscribers.entry(subscriber).or_default();
                *count += 1;
                if *count != 1 {
                    return;
                }
                if row.subscribers.len() == 1 {
                    self.publishers.fetch_add(1, Ordering::Release);
                    shard.occupied.fetch_or(1 << bucket, Ordering::Release);
                }
            } else {
                let Some(row) = rows.get_mut(&key) else { return };
                let Some(count) = row.subscribers.get_mut(&subscriber) else { return };
                *count -= 1;
                if *count != 0 {
                    return;
                }
                row.subscribers.remove(&subscriber);
                if row.subscribers.is_empty() {
                    rows.remove(&key);
                    self.publishers.fetch_sub(1, Ordering::Release);
                    if rows.range((bucket, 0)..=(bucket, u128::MAX)).next().is_none() {
                        shard.occupied.fetch_and(!(1 << bucket), Ordering::Release);
                    }
                }
            }
            // One edge changes only this publisher's fanout. The revision also
            // invalidates upstream depth and ready-lane ranks without walking them.
            self.revision.fetch_add(1, Ordering::Release);
        });
    }
}

impl AgentSubscriptions for SubscriptionGraph {
    fn route(&self, publisher: &ObjectId, subscriber: &ObjectId, added: bool) {
        if publisher.kind == "agent" && subscriber.kind == "agent" {
            self.edge(publisher.random, subscriber.random, added);
        }
    }
    fn change(&self, publisher: u128, subscriber: u128, added: bool) {
        self.calls.change(publisher, subscriber, added);
    }
    fn register_owner(&self, owner: u128, live: bool) {
        self.calls.owner(owner, live);
    }
    fn set_call_index(&self, index: alloc::sync::Weak<dyn iface_event::ActivityPublicationWait>) {
        self.calls.bind(index);
    }
    fn call_recoveries(&self) -> (u64, u64) {
        self.calls.recoveries()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colliding_publishers_remain_visible_until_the_final_interest_is_removed() {
        let graph = SubscriptionGraph::new();
        let first = 7u128;
        let second = first + (SHARDS * 64) as u128;
        let leaf = 11;
        graph.edge(first, leaf, true);
        graph.edge(second, leaf, true);
        graph.edge(first, leaf, false);
        assert_eq!(graph.weight(first), (0, 0));
        assert_eq!(graph.weight(second), (1, 1));
        graph.edge(second, leaf, false);
        assert_eq!(graph.weight(second), (0, 0));
        graph.edge(first, leaf, true);
        assert_eq!(graph.weight(first), (1, 1));
    }

    #[test]
    fn changing_a_shared_subscriber_leaves_predecessors_for_the_next_rank_read() {
        let graph = SubscriptionGraph::new();
        let hub = 100;
        for owner in 0..64 {
            graph.edge(owner, hub, true);
        }
        let old = graph.revision();
        for owner in 0..64 {
            assert_eq!(graph.weight(owner), (1, 1));
        }
        graph.edge(hub, hub + 1, true);
        let (shard, bucket) = graph.shard(0);
        assert_eq!(shard.publishers.with(|p| p[&(bucket, 0)].depth), Some((old, 1)));
        assert_eq!(graph.weight(0), (1, 2));
        graph.edge(hub, hub + 1, false);
        assert_eq!(graph.weight(0), (1, 1));
    }

    #[test]
    fn concurrent_interests_preserve_fanout_until_the_final_removal() {
        let graph = SubscriptionGraph::new();
        let gate = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for subscriber in 1..=4 {
                let graph = &graph;
                let gate = &gate;
                scope.spawn(move || {
                    graph.edge(0, subscriber, true);
                    graph.edge(0, 5, true);
                    gate.wait();
                    assert_eq!(graph.weight(0), (5, 1));
                    gate.wait();
                    graph.edge(0, subscriber, false);
                    graph.edge(0, 5, false);
                });
            }
        });
        assert_eq!(graph.weight(0), (0, 0));
        assert!(!graph.populated());
    }

    #[test]
    fn bounded_paths_stop_at_cycles_and_duplicate_interests_survive_independent_release() {
        let graph = SubscriptionGraph::new();
        let owner = |random| ObjectId {
            kind: "agent".into(),
            random,
        };
        let change = |a, b, add| graph.route(&owner(a), &owner(b), add);
        for n in 0..7 {
            change(n, n + 1, true);
        }
        assert_eq!(graph.weight(0), (1, DEPTH));
        change(5, 4, true);
        assert_eq!(graph.weight(4), (1, 3));
        change(5, 6, true);
        change(5, 6, false);
        assert_eq!(graph.weight(5), (2, 2));
        change(5, 6, false);
        assert_eq!(graph.weight(4), (1, 1));
        assert_eq!(graph.weight(3), (1, 2));
        change(4, 5, false);
        assert_eq!(graph.weight(3), (1, 1));
        assert_eq!(graph.weight(4), (0, 0));
    }
}
