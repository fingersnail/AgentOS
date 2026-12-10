//! A request writes only its callee's fixed log while the environment commits
//! the request. A congested dispatch consumes those edits outside queue locks.
use super::SHARDS;
use agent_base::sync::ThreadLock;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::{sync::Weak, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_event::ActivityPublicationWait;
use iface_platform::Locked;

const CAPACITY: usize = 16;
type Interests = BTreeMap<u128, BTreeMap<u128, usize>>;

#[derive(Clone, Copy, Default)]
struct Edit {
    callee: u128,
    caller: u128,
    added: bool,
}

#[derive(Default)]
struct Journal {
    entries: [Edit; CAPACITY],
    used: usize,
    overflow: bool,
    // A single busy recipient can recover without enumerating other Agents.
    first_lost: Option<u128>,
    mixed_loss: bool,
    owners: BTreeSet<u128>,
    membership: u64,
}

impl Journal {
    fn reset(&mut self) {
        self.used = 0;
        self.overflow = false;
        self.first_lost = None;
        self.mixed_loss = false;
    }
}

// One recurring pair per shard needs just an in-flight count. The immutable
// identity also lets overflow recovery omit this independently tracked edge.
struct CallPair {
    callee: u128,
    caller: u128,
    live: AtomicUsize,
    applied: AtomicBool,
}

impl CallPair {
    fn active(&self) -> bool {
        self.live.load(Ordering::Acquire) != 0
    }
}

struct Shard {
    first: spin::Once<CallPair>,
    journal: ThreadLock<Journal>,
    applied: ThreadLock<Interests>,
    pending: AtomicBool,
    overflows: AtomicU64,
    recoveries: AtomicU64,
}

pub(super) struct Calls {
    shards: Vec<Shard>,
    reader: ThreadLock<Option<Weak<dyn ActivityPublicationWait>>>,
    draining: ThreadLock<()>,
    used: AtomicBool,
}

impl Calls {
    pub fn new() -> Self {
        Self {
            shards: (0..SHARDS)
                .map(|_| Shard {
                    first: spin::Once::new(),
                    journal: ThreadLock::new(Journal::default()),
                    applied: ThreadLock::new(BTreeMap::new()),
                    pending: AtomicBool::new(false),
                    overflows: AtomicU64::new(0),
                    recoveries: AtomicU64::new(0),
                })
                .collect(),
            reader: ThreadLock::new(None),
            draining: ThreadLock::new(()),
            used: AtomicBool::new(false),
        }
    }

    fn shard(&self, callee: u128) -> &Shard {
        &self.shards[(callee ^ (callee >> 64)) as usize % SHARDS]
    }

    pub fn bind(&self, reader: Weak<dyn ActivityPublicationWait>) {
        self.reader.with(|slot| *slot = Some(reader));
    }

    pub fn owner(&self, id: u128, live: bool) {
        self.shard(id).journal.with(|j| {
            let changed = if live {
                j.owners.insert(id)
            } else {
                j.owners.remove(&id)
            };
            if changed {
                j.membership = j.membership.wrapping_add(1);
            }
        });
    }

    pub fn change(&self, callee: u128, caller: u128, added: bool) {
        let shard = self.shard(callee);
        let pair = shard.first.call_once(|| {
            self.used.store(true, Ordering::Release);
            CallPair {
                callee,
                caller,
                live: AtomicUsize::new(0),
                applied: AtomicBool::new(false),
            }
        });
        if (callee, caller) == (pair.callee, pair.caller) {
            if added {
                pair.live.fetch_add(1, Ordering::Release);
            } else {
                assert_ne!(pair.live.fetch_sub(1, Ordering::Release), 0);
            }
            return;
        }
        shard.journal.with(|j| {
            if !j.overflow && j.used > 0 {
                let last = j.entries[j.used - 1];
                if (last.callee, last.caller, last.added) == (callee, caller, !added) {
                    j.used -= 1;
                    if j.used == 0 {
                        shard.pending.store(false, Ordering::Release);
                    }
                    return;
                }
            }
            if j.used < CAPACITY {
                j.entries[j.used] = Edit {
                    callee,
                    caller,
                    added,
                };
                j.used += 1;
            } else if !j.overflow {
                j.first_lost = Some(callee);
                j.overflow = true;
                shard.overflows.fetch_add(1, Ordering::Relaxed);
            } else if j.first_lost != Some(callee) {
                j.mixed_loss = true;
            }
            shard.pending.store(true, Ordering::Release);
        });
    }

    pub fn has_seen_calls(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    fn pending(&self) -> bool {
        self.used.load(Ordering::Acquire)
            && self.shards.iter().any(|s| {
                s.pending.load(Ordering::Acquire)
                    || s.first
                        .get()
                        .is_some_and(|p| p.active() != p.applied.load(Ordering::Acquire))
            })
    }

    pub fn recoveries(&self) -> (u64, u64) {
        self.shards.iter().fold((0, 0), |(o, r), s| {
            (
                o + s.overflows.load(Ordering::Relaxed),
                r + s.recoveries.load(Ordering::Relaxed),
            )
        })
    }

    pub fn drain(&self, mut edge: impl FnMut(u128, u128, bool)) {
        if !self.pending() {
            return;
        }
        self.draining.with(|_| {
            for shard in &self.shards {
                if let Some(pair) = shard.first.get() {
                    let active = pair.active();
                    if active != pair.applied.load(Ordering::Relaxed) {
                        edge(pair.callee, pair.caller, active);
                        pair.applied.store(active, Ordering::Release);
                    }
                }
                if !shard.pending.load(Ordering::Acquire) {
                    continue;
                }
                let batch = shard.journal.with(|j| {
                    if j.overflow {
                        return None;
                    }
                    let batch = (j.entries, j.used);
                    j.reset();
                    shard.pending.store(false, Ordering::Release);
                    Some(batch)
                });
                if let Some((entries, len)) = batch {
                    shard.applied.with(|applied| {
                        for e in &entries[..len] {
                            if e.added {
                                *applied
                                    .entry(e.callee)
                                    .or_default()
                                    .entry(e.caller)
                                    .or_default() += 1;
                            } else {
                                let group = applied.get_mut(&e.callee).expect("registered callee");
                                let n = group.get_mut(&e.caller).expect("registered caller");
                                *n -= 1;
                                if *n == 0 {
                                    group.remove(&e.caller);
                                }
                                if group.is_empty() {
                                    applied.remove(&e.callee);
                                }
                            }
                            edge(e.callee, e.caller, e.added);
                        }
                    });
                } else {
                    self.resync(shard, &mut edge);
                }
            }
        });
    }

    fn resync(&self, shard: &Shard, edge: &mut impl FnMut(u128, u128, bool)) {
        let Some(reader) = self.reader.with(|r| r.as_ref().and_then(Weak::upgrade)) else {
            return;
        };
        loop {
            let (mut ids, generation, mixed) = shard.journal.with(|j| {
                let mut ids: BTreeSet<_> = j.entries[..j.used].iter().map(|e| e.callee).collect();
                ids.extend(j.first_lost);
                if j.mixed_loss {
                    ids.extend(&j.owners);
                }
                (ids, j.membership, j.mixed_loss)
            });
            if mixed {
                // Includes previously applied callers of a since-deleted Agent.
                shard.applied.with(|prior| ids.extend(prior.keys()));
            }
            let ids: Vec<_> = ids.into_iter().collect();
            let mut current = None;
            let available = reader.with_call_subscribers(&ids, &mut |pairs| {
                shard.journal.with(|j| {
                    if generation == j.membership && mixed == j.mixed_loss {
                        current = Some(pairs.to_vec());
                        j.reset();
                        shard.pending.store(false, Ordering::Release);
                    }
                });
            });
            if !available {
                return;
            }
            let Some(pairs) = current else { continue };
            let mut fresh = Interests::new();
            for (callee, caller) in pairs {
                if shard
                    .first
                    .get()
                    .is_some_and(|p| (callee, caller) == (p.callee, p.caller))
                {
                    continue;
                }
                *fresh.entry(callee).or_default().entry(caller).or_default() += 1;
            }
            shard.applied.with(|prior| {
                for id in ids {
                    let old = prior.remove(&id).unwrap_or_default();
                    let new = fresh.remove(&id).unwrap_or_default();
                    for (&caller, &count) in &old {
                        for _ in new.get(&caller).copied().unwrap_or(0)..count {
                            edge(id, caller, false);
                        }
                    }
                    for (&caller, &count) in &new {
                        for _ in old.get(&caller).copied().unwrap_or(0)..count {
                            edge(id, caller, true);
                        }
                    }
                    if !new.is_empty() {
                        prior.insert(id, new);
                    }
                }
            });
            shard.recoveries.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    struct Index(Vec<(u128, u128)>);
    impl ActivityPublicationWait for Index {
        fn wait_to_publish(
            &self,
            _: &iface_kernel::CallContext,
            _: iface_event::Event,
            _: Option<iface_event::CandidateSink>,
        ) -> Result<iface_kernel::CallOutcome, iface_kernel::CallError> {
            unreachable!()
        }
        fn with_call_subscribers(
            &self,
            callees: &[u128],
            visit: &mut dyn FnMut(&[(u128, u128)]),
        ) -> bool {
            assert_eq!(callees, [1, 17]);
            visit(&self.0);
            true
        }
    }
    #[test]
    fn overlapping_requests_of_one_pair_hold_one_edge_until_the_last_finishes() {
        use iface_event::AgentSubscriptions;
        let graph = super::super::SubscriptionGraph::new();
        graph.change(7, 9, true);
        graph.change(7, 9, true);
        graph.refresh_calls();
        assert_eq!(graph.weight(7), (1, 1));
        graph.change(7, 9, false);
        graph.refresh_calls();
        assert_eq!(graph.weight(7), (1, 1));
        graph.change(7, 9, false);
        graph.refresh_calls();
        assert_eq!(graph.weight(7), (0, 0));
    }

    #[test]
    fn overflow_recovers_exact_live_edges_and_subsequent_finishes_return_to_zero() {
        use iface_event::AgentSubscriptions;
        let graph = super::super::SubscriptionGraph::new();
        let pairs: Vec<_> = (0..CAPACITY + 8)
            .map(|n| (if n % 2 == 0 { 1 } else { 17 }, n as u128 + 500))
            .collect();
        let index: Arc<dyn ActivityPublicationWait> = Arc::new(Index(pairs.clone()));
        graph.set_call_index(Arc::downgrade(&index));
        for callee in [1, 17] {
            graph.register_owner(callee, true);
        }
        for &(callee, caller) in &pairs {
            graph.change(callee, caller, true);
        }
        assert_eq!(graph.call_recoveries(), (1, 0));
        graph.refresh_calls();
        assert_eq!(graph.weight(1), (pairs.len() / 2, 1));
        assert_eq!(graph.weight(17), (pairs.len() / 2, 1));
        assert_eq!(graph.call_recoveries(), (1, 1));
        for &(callee, caller) in &pairs {
            graph.change(callee, caller, false);
            graph.refresh_calls();
        }
        assert_eq!(graph.weight(1), (0, 0));
        assert_eq!(graph.weight(17), (0, 0));
        assert_eq!(graph.call_recoveries(), (1, 1));
    }
}
