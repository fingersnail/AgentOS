//! Recurring time events. Only the earliest deadline is read in interrupt context.
use super::*;
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};
use iface_event::{PeriodicEvents, TIMER_EXPIRED};

pub(crate) struct Periodic {
    watches: ThreadLock<BTreeMap<ObjectId, (u64, NonZeroU64)>>,
    next: AtomicU64,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    events: Arc<dyn Events>,
}

impl Periodic {
    pub fn new(
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        events: Arc<dyn Events>,
    ) -> Self {
        Self {
            watches: ThreadLock::new(BTreeMap::new()),
            next: AtomicU64::new(u64::MAX),
            clock,
            entropy,
            events,
        }
    }

    fn update_next(&self, watches: &BTreeMap<ObjectId, (u64, NonZeroU64)>) {
        self.next.store(
            watches
                .values()
                .map(|(at, _)| *at)
                .min()
                .unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    pub fn due(&self, now: u64) -> bool {
        now >= self.next.load(Ordering::Acquire) || self.events.semantic_deadline_due(now)
    }

    pub fn release(&self, now: u64) {
        if self.events.semantic_deadline_due(now) {
            self.events.expire_semantics(now);
        }
        if now < self.next.load(Ordering::Acquire) {
            return;
        }
        let expired = self.watches.with(|watches| {
            let mut expired = Vec::new();
            for (source, (deadline, period)) in watches.iter_mut() {
                if *deadline <= now {
                    expired.push(source.clone());
                    // Coalesce missed periods into one wake after a delayed tick.
                    *deadline = now.saturating_add(period.get());
                }
            }
            self.update_next(watches);
            expired
        });
        for source in expired {
            let candidates = self
                .events
                .publish(Event {
                    id: ObjectId::generate("event", self.entropy.as_ref()).expect("timer event identity"),
                    kind: TIMER_EXPIRED.into(),
                    source,
                    related: Vec::new(),
                    time_ns: now,
                    cause: None,
                    attributes: Vec::new(),
                    content: Value::Unit,
                })
                .expect("publish timer event");
            automatically_routed(candidates);
        }
    }
}

impl PeriodicEvents for Periodic {
    fn arm(&self, source: &ObjectId, period_ns: NonZeroU64) {
        self.watches.with(|watches| {
            watches.insert(
                source.clone(),
                (
                    self.clock.now_ns().saturating_add(period_ns.get()),
                    period_ns,
                ),
            );
            self.update_next(watches);
        });
    }
}
