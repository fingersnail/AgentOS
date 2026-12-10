//! Kernel fallback for semantic work whose matcher never returns.
use super::*;
use core::sync::atomic::AtomicU64;

pub(super) struct Deadlines {
    pub clock: Arc<dyn Clock>,
    pub earliest: Arc<AtomicU64>,
    pub budget_ns: u64,
    entries: BTreeMap<(u64, u64), TimedBatch>,
}

pub(super) struct TimedBatch {
    pub event: ObjectId,
    pub subscriptions: BTreeSet<SubscriptionId>,
    pub notice: Option<u64>,
}

impl Deadlines {
    pub fn new(clock: Arc<dyn Clock>, budget_ns: u64, earliest: Arc<AtomicU64>) -> Self {
        Self {
            clock,
            budget_ns,
            earliest,
            entries: BTreeMap::new(),
        }
    }

    fn update_earliest(&self) {
        self.earliest.store(
            self.entries
                .first_key_value()
                .map_or(u64::MAX, |(&(at, _), _)| at),
            Ordering::Release,
        );
    }

    pub fn register(
        &mut self,
        sequence: u64,
        event: &ObjectId,
        candidates: &[Candidate],
        notice: Option<u64>,
    ) -> u64 {
        let at = self.clock.now_ns().saturating_add(self.budget_ns);
        self.entries.insert(
            (at, sequence),
            TimedBatch {
                event: event.clone(),
                subscriptions: candidates
                    .iter()
                    .map(|c| SubscriptionId::from(&c.subscription))
                    .collect(),
                notice,
            },
        );
        self.update_earliest();
        at
    }

    pub fn retired(&mut self, ticket: &Ticket, id: &SubscriptionId) -> Option<u64> {
        let key = (ticket.deadline?, ticket.sequence);
        let batch = self.entries.get_mut(&key)?;
        batch.subscriptions.remove(id);
        if !batch.subscriptions.is_empty() {
            return None;
        }
        let notice = self.entries.remove(&key)?.notice;
        self.update_earliest();
        notice
    }

    pub fn pop_due(&mut self, now: u64) -> Option<TimedBatch> {
        if self.entries.first_key_value()?.0.0 > now {
            return None;
        }
        let (_, batch) = self.entries.pop_first()?;
        self.update_earliest();
        Some(batch)
    }
}
