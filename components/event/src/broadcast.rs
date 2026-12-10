//! Unconditional inbox subscribers to the same source can share one bounded
//! history. Each reader consumes it independently. A subscription change or
//! delivery watch materializes unread events before ordinary routing resumes.
use super::*;

const MIN_READERS: usize = 16;

struct Slot {
    sequence: u64,
    event: Arc<Event>,
    remaining: usize,
}

#[derive(Default)]
struct History {
    slots: VecDeque<Slot>,
    end: u64,
}

pub(super) struct Reader {
    history: Arc<ThreadLock<History>>,
    route: Member,
    cursor: u64,
    pub(super) skipped: bool,
}

impl Reader {
    pub(super) fn pending(&self) -> bool {
        self.history.with(|h| self.cursor < h.end)
    }

    pub(super) fn take(&mut self) -> Option<(u64, Pending)> {
        let (sequence, event) = self.history.with(|h| {
            let first = h.end - h.slots.len() as u64;
            self.skipped |= self.cursor < first;
            self.cursor = self.cursor.max(first);
            let slot = h.slots.get_mut((self.cursor - first) as usize)?;
            let record = (slot.sequence, slot.event.clone());
            self.cursor += 1;
            slot.remaining -= 1;
            if slot.remaining == 0 {
                // Every reader advances in order.
                h.slots.pop_front();
            }
            Some(record)
        })?;
        let mut pending = Pending::new(event);
        pending.accept(&self.route.id, false, Decision::Match);
        Some((sequence, pending))
    }
}

pub(super) struct Broadcast {
    kind: String,
    source: ObjectId,
    pub(super) routes: Vec<Member>,
    pub(super) owners: Arc<[Arc<ObjectId>]>,
    history: Arc<ThreadLock<History>>,
    pub(super) regular: Arc<[Member]>,
}

impl Broadcast {
    pub(super) fn matches(&self, event: &Event) -> bool {
        self.kind == event.kind && self.source == event.source
    }

    pub(super) fn len(&self) -> usize {
        self.owners.len()
    }

    pub(super) fn publish(&self, sequence: u64, event: Arc<Event>, limit: usize) -> u64 {
        self.history.with(|h| {
            let dropped = if h.slots.len() == limit {
                h.slots.pop_front().map_or(0, |slot| slot.remaining as u64)
            } else {
                0
            };
            h.slots.push_back(Slot {
                sequence,
                event,
                remaining: self.len(),
            });
            h.end += 1;
            dropped
        })
    }
}

// Only unconditional structural inbox routes can become shared readers.
// A wake-only source stays on its recipient partitions even at large fanout.
fn shared_inbox_route(route: &Member) -> bool {
    route.delivery == Delivery::Inbox && !route.coalesce && route.filter.semantic.is_none()
}

pub(super) fn may_share(index: &index::Index, event: &Event) -> bool {
    index.source_fanout(event).is_some_and(|routes| {
        routes.iter().filter(|route| shared_inbox_route(route)).take(MIN_READERS).count()
            == MIN_READERS
    })
}

impl EventState {
    pub(super) fn finish_broadcast(&mut self) {
        if let Some(group) = self.broadcast.take() {
            for owner in group.owners.iter() {
                self.wakes.with(iface_event::wake_partition(owner), |p| {
                    p.finish_reader(owner)
                });
            }
        }
    }

    pub(super) fn prepare_broadcast(&mut self, event: &Event) -> bool {
        if self.broadcast.as_ref().is_some_and(|b| b.matches(event)) {
            if !self.observes_matches() {
                return true;
            }
            self.finish_broadcast();
            return false;
        }
        let Some(routes) = self.index.as_ref().and_then(|i| i.source_fanout(event)) else {
            return false;
        };
        if self.inbox_limit == 0
            || self.observes_matches()
        {
            return false;
        }
        let eligible = |sub: &&Member| {
            shared_inbox_route(sub)
                && !self.waiting_for_route(sub, &event.source, Publisher::Kernel)
                && self.owners.get(&sub.owner).is_some_and(|all| {
                    all.iter().filter(|r| r.delivery == Delivery::Inbox).count() == 1
                })
        };
        // For small fanouts ordinary queues avoid the registration cost.
        if routes.iter().filter(eligible).take(MIN_READERS).count() < MIN_READERS {
            return false;
        }
        let (eligible, mut regular): (Vec<_>, Vec<_>) =
            routes.iter().cloned().partition(|sub| eligible(&sub));
        self.finish_broadcast();
        let history = Arc::new(ThreadLock::new(History::default()));
        let mut routes = Vec::with_capacity(eligible.len());
        for route in eligible {
            let owner = route.owner.clone();
            let installed = self.wakes.with(iface_event::wake_partition(&owner), |p| {
                p.install_reader(&owner, || Reader {
                    history: history.clone(),
                    route: route.clone(),
                    cursor: 0,
                    skipped: false,
                })
            });
            if installed {
                routes.push(route);
            } else {
                regular.push(route);
            }
        }
        if routes.is_empty() {
            return false;
        }
        regular.sort_unstable();
        let mut owners: Vec<_> = routes.iter().map(|route| route.owner.clone()).collect();
        owners.sort_unstable();
        self.broadcast = Some(Broadcast {
            kind: event.kind.clone(),
            source: event.source.clone(),
            routes,
            owners: owners.into(),
            history,
            regular: regular.into(),
        });
        true
    }
}
