#![no_std]
#![feature(core_intrinsics)]
#![allow(internal_features)]
#![forbid(unsafe_code)]

//! Call next(cpu) inside a step accepted by Carriers::dispatch to claim an activity
//! and its continuation. A step releases the carrier on return after waiting or finishing.

extern crate alloc;
#[cfg(test)]
extern crate std;

mod carrier;
mod subscriptions;
pub use carrier::CarrierDispatch;
use iface_kernel::sync::Cell;
mod notification;
mod ready;
mod returns;
mod rows;
mod waiters;
pub use ready::ReadyLane;
pub use waiters::WaitLane;
mod scheduler;
#[cfg(test)]
mod tests;

use alloc::collections::LinkedList;
use alloc::string::String;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use iface_activity::{
    Activities, Activity, ActivityError, EndState, EntryExecutor, ExecutorCategory, ExecutorClass,
    ExecutorStep, ResumeState, ScheduleHint, Start, WaitCondition, WaitGraph,
};
use iface_event::{Candidate, EventError, Events};
use iface_kernel::CallContext;
use iface_measure::{FixedRecord, Measurements, TraceId};
use iface_object::{ObjectError, ObjectId, ObjectVersion};
use iface_platform::{Carriers, Clock, CpuId, Entropy, Locked, PlatformError};
use iface_program::Entry;
use notification::{Change, Stamp};
pub use scheduler::ActivityState;

/// Claim an activity only after dispatch accepts the step, so rejection preserves ready order.
/// If the CPU has no runnable activity, return. Otherwise run may wait, yield or finish.
pub fn dispatch_on(
    carriers: &dyn Carriers,
    activities: Arc<dyn Activities>,
    cpu: CpuId,
    run: impl FnOnce(Activity) + Send + 'static,
) -> Result<(), PlatformError> {
    let submitted = activities.carrier_timestamp();
    carriers.dispatch(
        cpu,
        Box::new(move || {
            if let Some(activity) = activities.claim_submitted_carrier(cpu, submitted) {
                run(activity);
            }
        }),
    )
}

fn external_condition(on: &WaitCondition) -> bool {
    matches!(
        on,
        WaitCondition::Model(_)
            | WaitCondition::InterfaceReply(_)
            | WaitCondition::Code { .. }
            | WaitCondition::Binding { .. }
            | WaitCondition::StreamFault { .. }
    )
}

pub struct ActivityServices {
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub current_cpu: fn() -> CpuId,
    pub events: Arc<dyn Events>,
    pub measurements: Arc<dyn Measurements>,
    /// Forward second-stage state-event candidates to the semantic matcher.
    pub semantic_candidates: Arc<dyn Fn(Vec<Candidate>) + Send + Sync>,
}

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use iface_platform::Interrupts;

struct DeadlineAlarm {
    interrupts: Arc<dyn Interrupts>,
    first: CpuId,
    last: CpuId,
    cpu: AtomicU32,
    deadline: AtomicU64,
    failed: AtomicBool,
}

impl DeadlineAlarm {
    fn publish(&self, next: u64) {
        let old = self.deadline.load(Ordering::Relaxed);
        if old == next && !self.failed.load(Ordering::Relaxed) {
            return;
        }
        let mut cpu = self.cpu.load(Ordering::Relaxed);
        if next != old && next != u64::MAX && self.first != self.last {
            let previous = cpu;
            cpu = if cpu == self.last {
                self.first
            } else {
                cpu + 1
            };
            self.cpu.store(cpu, Ordering::Relaxed);
            if old != u64::MAX {
                let _ = self.interrupts.wake_at(previous, u64::MAX);
            }
        }
        self.deadline.store(next, Ordering::Release);
        self.failed.store(
            self.interrupts.wake_at(cpu, next).is_err(),
            Ordering::Relaxed,
        );
    }
}

struct PreparedActivity {
    pool: alloc::sync::Weak<ready::Pools>,
    entry: Option<Box<scheduler::Entry>>,
}

pub struct Dispatcher<L> {
    reservation_issuer: Arc<()>,
    turns: Option<Arc<dyn iface_object::TurnProbe>>,
    alarm: Option<DeadlineAlarm>,
    alarm_guard: Option<Cell<()>>,
    borrow_source: Option<Arc<dyn iface_object::Objects>>,
    state: L,
    shards: Vec<L>,
    outbox: Option<L>,
    event_waiters: Arc<AtomicBool>,
    graph: Option<Arc<subscriptions::SubscriptionGraph>>,
    pools: Option<(Arc<ready::Pools>, Arc<waiters::Partitions>)>,
    simple: AtomicBool,
    manual_claims: AtomicBool,
    reply_shards: AtomicU32,
    state_publications: Option<Arc<dyn iface_event::UnobservedPublications>>,
    notification_retry: AtomicBool,
    services: ActivityServices,
}

#[derive(Debug, Eq, PartialEq)]
pub enum NotifyError {
    Entropy(PlatformError),
    Event(EventError),
}

enum ReleaseSweep<'a> {
    None,
    Activity(&'a ObjectId),
    All,
}

impl<L: Locked<ActivityState>> Dispatcher<L> {
    pub fn timer_due(&self, now: u64) -> bool {
        if let Some(alarm) = &self.alarm {
            let at = alarm.deadline.load(Ordering::Acquire);
            return at != u64::MAX && at <= now;
        }
        self.state
            .with(|s| s.earliest_deadline().is_some_and(|at| at <= now))
    }
    /// `observed` is the clock read that first saw an expired deadline (possibly in an
    /// interrupt). Later expirations in the same batch become visible at the deferred scan.
    pub fn release_timers(&self, through: u64, observed: u64) -> Vec<ObjectId> {
        let condition = WaitCondition::Timer {
            deadline_ns: through,
        };
        let (released, scan, ready) = self.update(
            |s| s.signal_rows(&condition),
            |s, stamp| {
                let released = s.signal(&condition, stamp);
                let ready = self.turns.as_ref().map_or(0, |p| p.now_ns());
                (released, stamp.time_ns, ready)
            },
        );
        if let Some(p) = &self.turns {
            for id in &released {
                p.span("timer_ready", id, None, scan, ready, observed.min(scan));
            }
        }
        released
    }

    pub fn new(state: L, services: ActivityServices) -> Self {
        let graph = state.with(|s| (!s.fifo).then(subscriptions::SubscriptionGraph::new));
        let state_publications = services
            .events
            .unobserved_publications(notification::EVENT_KIND);
        state.with(|s| {
            s.ready_queue.graph = graph.clone();
            s.ready_endpoint = Some(Arc::new(notification::ReadyEndpoint {
                clock: services.clock.clone(),
                cpu: services.current_cpu,
                measurements: services.measurements.clone(),
                entropy: services.entropy.clone(),
                observer: None,
            }));
        });
        Self {
            reservation_issuer: Arc::new(()),
            turns: None,
            state,
            shards: Vec::new(),
            outbox: None,
            event_waiters: Arc::new(AtomicBool::new(false)),
            graph,
            pools: None,
            simple: AtomicBool::new(false),
            manual_claims: AtomicBool::new(false),
            reply_shards: AtomicU32::new(0),
            state_publications,
            notification_retry: AtomicBool::new(false),
            services,
            alarm: None,
            alarm_guard: None,
            borrow_source: None,
        }
    }
    /// Independent records for carrier entry, exit and observation. Transactions
    /// that also change the ready order lock only their participating row shards.
    pub fn partitioned(
        state: L,
        outbox: L,
        lock: impl Fn(ActivityState) -> L,
        services: ActivityServices,
    ) -> Self {
        let mut dispatcher = Self::new(state, services);
        dispatcher.outbox = Some(outbox);
        let (ready_endpoint, fifo) = dispatcher
            .state
            .with(|s| (s.ready_endpoint.clone(), s.fifo));
        dispatcher.shards = (0..rows::SHARDS)
            .map(|_| {
                let mut state = ActivityState::default();
                state.ready_endpoint = ready_endpoint.clone();
                state.fifo = fifo;
                lock(state)
            })
            .collect();
        dispatcher
    }

    /// Install on a newly assembled dispatcher before creating activities.
    pub fn with_cpu_queues<Q, W>(
        mut self,
        cpus: usize,
        ready_lock: impl Fn(ReadyLane) -> Q,
        wait_lock: impl Fn(WaitLane) -> W,
    ) -> Self
    where
        Q: Locked<ReadyLane> + Send + Sync + 'static,
        W: Locked<WaitLane> + Send + Sync + 'static,
    {
        assert!(!self.shards.is_empty());
        let pools = ready::Pools::new(cpus, ready_lock, self.graph.clone());
        let wait = waiters::Partitions::new(wait_lock);
        self.state.with(|s| {
            assert!(s.ready_queue.first(false).is_none() && s.waiters.is_empty());
            s.ready_queue.pools = Some(pools.clone());
            s.waiters.install_partitions(wait.clone());
        });
        for shard in &self.shards {
            shard.with(|s| {
                s.ready_queue.pools = Some(pools.clone());
                s.waiters.partitions = Some(wait.clone());
            });
        }
        self.pools = Some((pools, wait));
        self.state.with(|s| self.refresh_order(s));
        self
    }

    fn stamp(&self) -> Stamp {
        Stamp {
            time_ns: self.services.clock.now_ns(),
            cpu: (self.services.current_cpu)(),
            manual_claims: self.manual_claims.load(Ordering::Acquire),
        }
    }
    fn refresh_order(&self, s: &mut ActivityState) {
        if s.simple_order() {
            // Shard-local claims can resume as soon as this mode is published.
            s.invalidate_order();
        }
        let simple = self.pools.is_some()
            && s.simple_order()
            && (self.alarm.is_some() || s.earliest_deadline().is_none());
        if self.simple.load(Ordering::Relaxed) != simple {
            self.simple.store(simple, Ordering::Release);
        }
    }
    fn notices(&self, s: &mut ActivityState) -> Option<LinkedList<Change>> {
        if s.changes.is_empty() {
            return None;
        }
        if let Some(queue) = &self.outbox {
            queue.with(|q| {
                // Transfer the committed nodes in order. The outbox must not
                // allocate another copy of a batch to publish it.
                q.changes.append(&mut s.changes);
                q.begin_notifications()
            })
        } else {
            s.begin_notifications()
        }
    }

    fn leave_yielded(
        &self,
        id: &ObjectId,
        resume: ResumeState,
    ) -> ((Option<ObjectId>, bool), Result<(), String>) {
        let mut resume = Some(resume);
        let mut commit = |s: &mut ActivityState, stamp| {
            // Allocate the Ready ticket while the old carrier still owns the
            // row. Its release promotes that very ticket before unlocking.
            let result = s.yield_ready(id, resume.take().unwrap(), stamp);
            let exit = s.leave(id);
            let result = match result {
                Err(_) if s.is_cancelled(id) => Ok(()),
                result => result.map_err(|e| alloc::format!("{e:?}")),
            };
            (exit, result)
        };
        if let Some(result) = self.local(id.random, |s, stamp| Some(commit(s, stamp))) {
            return result;
        }
        self.update(|_| rows::bit(id), commit)
    }

    // Verify admission under the ID lock that also protects graph registration and cancellation.
    // Observer handoff precedes releasing the row so its next transition cannot overtake it.
    fn local<R>(
        &self,
        number: u128,
        op: impl FnOnce(&mut ActivityState, Stamp) -> Option<R>,
    ) -> Option<R> {
        if !self.simple.load(Ordering::Acquire) {
            return None;
        }
        let (r, deferred) = self.shards[rows::number_index(number)].with(|s| {
            if !self.simple.load(Ordering::Acquire) {
                return None;
            }
            let r = op(s, self.stamp())?;
            let deferred = s.has_deferred_work().then(|| {
                (
                    core::mem::take(&mut s.terminals),
                    self.notices(s),
                    s.take_requests(),
                    core::mem::take(&mut s.retired_source_waits),
                )
            });
            Some((r, deferred))
        })?;
        let Some((terminals, changes, requests, retired)) = deferred else {
            return Some(r);
        };
        for wait in &retired {
            self.services.events.remove_source_wait(wait);
        }
        self.notify_terminals(terminals);
        let _ = self.send_notifications(changes, requests);
        Some(r)
    }

    // Eligibility can change from a carrier or notification callback. FIFO
    // lanes are shared by the shards; ranked queues belong to the coordinator.
    fn dispatch_row<R>(&self, id: &ObjectId, op: impl FnOnce(&mut ActivityState) -> R) -> R {
        if self.shards.is_empty() {
            return self.state.with(op);
        }
        let mut op = Some(op);
        if self.simple.load(Ordering::Acquire)
            && let Some(result) = self.row(id).with(|s| {
                self.simple
                    .load(Ordering::Acquire)
                    .then(|| op.take().unwrap()(s))
            })
        {
            return result;
        }
        self.state
            .with(|s| rows::transaction(&self.shards, s, rows::bit(id), op.unwrap()))
    }

    fn outbox(&self) -> &L {
        self.outbox.as_ref().unwrap_or(&self.state)
    }

    fn row(&self, id: &ObjectId) -> &L {
        self.shards.get(rows::index(id)).unwrap_or(&self.state)
    }

    pub fn with_borrow_source(mut self, objects: Arc<dyn iface_object::Objects>) -> Self {
        self.borrow_source = Some(objects);
        self
    }

    fn borrow_watch(&self, on: &WaitCondition) -> Option<iface_object::BorrowWatch> {
        let WaitCondition::BorrowReleased { object, holder } = on else {
            return None;
        };
        let watch = self
            .borrow_source
            .as_ref()?
            .watch_borrow(object)
            .filter(|(owner, _)| owner == holder)
            .map(|(_, watch)| watch);
        Some(watch.unwrap_or_default())
    }

    /// Serializes hardware timer rearming with an interrupt-side submission retry.
    pub fn with_alarm_guard(mut self, lock: impl Locked<()> + Send + Sync + 'static) -> Self {
        self.alarm_guard = Some(Cell::new(lock));
        self
    }
    pub fn with_deadline_cpus(
        mut self,
        interrupts: Arc<dyn Interrupts>,
        cpus: core::ops::RangeInclusive<CpuId>,
    ) -> Self {
        assert!(!cpus.is_empty());
        self.alarm = Some(DeadlineAlarm {
            interrupts,
            first: *cpus.start(),
            last: *cpus.end(),
            cpu: AtomicU32::new(*cpus.end()),
            deadline: AtomicU64::new(u64::MAX),
            failed: AtomicBool::new(false),
        });
        if let Some((_, waits)) = &self.pools {
            waits.alarm_dirty.store(true, Ordering::Release);
        }
        self.state.with(|state| self.publish_deadline(state));
        self
    }

    fn publish_deadline(&self, state: &ActivityState) {
        let Some(alarm) = &self.alarm else { return };
        if let (Some((_, waits)), Some(guard)) = (&self.pools, &self.alarm_guard) {
            self.publish_partition_deadline(waits, guard, alarm);
        } else {
            let next = state.earliest_deadline().unwrap_or(u64::MAX);
            match &self.alarm_guard {
                Some(guard) => guard.with(|_| alarm.publish(next)),
                None => alarm.publish(next),
            }
        }
    }

    fn publish_partition_deadline(
        &self,
        waits: &waiters::Partitions,
        guard: &Cell<()>,
        alarm: &DeadlineAlarm,
    ) {
        if waits.alarm_dirty.load(Ordering::Acquire) || alarm.failed.load(Ordering::Acquire) {
            guard.with(|_| {
                // Clear before reading the heads. Concurrent changes are then either
                // included here or arrange their own subsequent guarded publication.
                if waits.alarm_dirty.swap(false, Ordering::AcqRel)
                    || alarm.failed.load(Ordering::Relaxed)
                {
                    alarm.publish(waits.next_alarm());
                }
            });
        }
    }

    /// Recover a consumed interrupt when the carrier was busy or another
    /// deadline expired during delivery. Recheck the current index under lock.
    pub fn retry_elapsed(&self, now: u64) {
        if let Some(alarm) = &self.alarm {
            let retry = || {
                let at = alarm.deadline.load(Ordering::Relaxed);
                if at != u64::MAX && at <= now {
                    let retry = now.saturating_add(50_000);
                    alarm.failed.store(
                        alarm
                            .interrupts
                            .wake_at(alarm.cpu.load(Ordering::Relaxed), retry)
                            .is_err(),
                        Ordering::Relaxed,
                    );
                }
            };
            match &self.alarm_guard {
                Some(guard) => guard.with(|_| retry()),
                None => self.state.with(|_| retry()),
            }
        }
    }

    pub fn with_turn_probe(mut self, probe: Option<Arc<dyn iface_object::TurnProbe>>) -> Self {
        self.turns = probe;
        self
    }

    fn claim(&self, cpu: CpuId, carrier: bool, executor_only: bool) -> Option<Arc<Activity>> {
        let begin = self.turns.as_ref().map_or(0, |p| p.now_ns());
        // A running carrier may see an expiry before the boot CPU's deferred step.
        // With no alarm armed the cheap atomic load avoids reading the clock.
        if carrier && let Some(alarm) = &self.alarm {
            let at = alarm.deadline.load(Ordering::Acquire);
            if at != u64::MAX {
                let now = self.services.clock.now_ns();
                if at <= now {
                    self.release_timers(now, now);
                }
            }
        }
        let activity = self.claim_ready_activity(cpu, executor_only)?;
        self.record_schedule(&activity, begin);
        Some(activity)
    }

    fn record_schedule(&self, activity: &Activity, begin: u64) {
        if let Some(p) = &self.turns {
            p.span(
                "schedule",
                &activity.id,
                activity.start.cause.as_ref(),
                begin,
                p.now_ns(),
                0,
            );
        }
    }

    fn claim_ready_activity(&self, cpu: CpuId, executor_only: bool) -> Option<Arc<Activity>> {
        if let Some((p, _)) = &self.pools {
            let mut skipped = None;
            let mut rechecked = false;
            while self.simple.load(Ordering::Acquire) {
                // Another carrier can already have consumed the ticket. Do
                // not rank, read the clock or look for young homes on a miss.
                if executor_only && skipped.is_none() && !p.has_automatic() {
                    return None;
                }
                let now = self.services.clock.now_ns();
                let Some((selection, lane, number, changed)) = p.select(cpu, now, executor_only, skipped) else {
                    if executor_only && !rechecked {
                        // A pinned home submission can take past the peer's steal
                        // deadline. Recheck once if that deadline elapsed during
                        // handoff, including when another peer issued the notice.
                        let eligible_at = p.notify_young_homes(cpu, now, |home| {
                            if let Some(dispatch) = self.state.with(|s| s.dispatch.clone()) {
                                dispatch.wake(Some(home));
                            }
                        });
                        if eligible_at.is_some_and(|at| self.services.clock.now_ns() >= at) {
                            rechecked = true;
                            continue;
                        }
                    }
                    return None;
                };
                let (_, core::cmp::Reverse(ticket)) = selection;
                if let Some(result) = self.local(number, |s, stamp| {
                    let key = s.records.number_key(number)?;
                    if !s.available_on(key, cpu, executor_only) {
                        return Some(None);
                    }
                    let _ = p.take(lane, ticket)?;
                    p.record_choice(cpu, changed);
                    Some(Some(s.claim_row(key, cpu, stamp)))
                }) {
                    if result.is_some() {
                        return result;
                    }
                    skipped = Some(selection);
                }
            }
        }
        if let Some(graph) = &self.graph
            && graph.may_rank()
        {
            let crowded = match &self.pools {
                Some((p, _)) => p.crowded(cpu, executor_only),
                None => self.state.with(|s| s.ready_queue.len() > 1),
            };
            if crowded {
                graph.refresh_calls();
            }
        }
        // Use one cutoff for selecting the locked rows and releasing fallback
        // timers. A timer becoming due while rows are acquired belongs to the next scan.
        let cutoff = self.alarm.is_none().then(|| self.services.clock.now_ns());
        let due = |s: &ActivityState| {
            cutoff.is_some_and(|now| s.earliest_deadline().is_some_and(|at| at <= now))
        };
        let next = |s: &mut ActivityState, stamp| {
            if due(s) {
                s.signal(
                    &WaitCondition::Timer {
                        deadline_ns: cutoff.unwrap(),
                    },
                    stamp,
                );
            }
            s.next(cpu, stamp, executor_only)
        };
        // A ranked Ready -> Running claim touches one queue entry and its row.
        // Timer expiry, a failed alarm or an ineligible head uses the full path.
        let ranked = self.state.with(|s| {
            if due(s)
                || self
                    .alarm
                    .as_ref()
                    .is_some_and(|alarm| alarm.failed.load(Ordering::Acquire))
            {
                return None;
            }
            let Some((lane, ticket, key)) = s.ranked_head(cpu, executor_only, self.services.clock.now_ns()) else {
                // An empty automatic index (or no rank for this CPU) needs
                // no row locks. A missing ranked index is built on demand.
                return (executor_only && s.automatic_search_complete()).then_some(None);
            };
            let shard = rows::number_index(key.number);
            if let Some(lock) = self.shards.get(shard) {
                return lock.with(|part| {
                    let entry = part.records.at_mut(key)?;
                    let activity = s.claim_ranked_entry(
                        entry,
                        lane,
                        ticket,
                        key.number,
                        cpu,
                        executor_only,
                        self.stamp(),
                    )?;
                    Some(Some((activity, self.notices(s), s.needs_policy_notice())))
                });
            }
            let mask = 1 << shard;
            rows::transaction(&self.shards, s, mask, |s| {
                if !s.available_row(key, executor_only) {
                    return None;
                }
                let number = s
                    .ready_queue
                    .take(lane, ticket)
                    .expect("ranked ready ticket");
                debug_assert_eq!(number, key.number);
                let activity = s.claim_row(key, cpu, self.stamp());
                Some(Some((activity, self.notices(s), s.needs_policy_notice())))
            })
        });
        if let Some(result) = ranked {
            let (activity, changes, policy) = result?;
            if changes.is_some() {
                let _ = self.send_notifications(changes, None);
            }
            self.notify_policy(policy);
            return Some(activity);
        }
        self.update(|_| rows::ALL, next)
    }
    fn state_counter(
        &self,
        id: &ObjectId,
        owner: &ObjectId,
    ) -> Option<Arc<dyn iface_event::UnobservedPublications>> {
        self.state_publications
            .as_ref()
            .filter(|counter| counter.is_unobserved())
            .cloned()
            .or_else(|| {
                self.services.events.unobserved_publications_for(
                    notification::EVENT_KIND,
                    id,
                    core::slice::from_ref(owner),
                )
            })
    }

    fn create_activity(
        &self,
        start: Start,
        receiver: Option<CpuId>,
        attachments: Vec<iface_activity::ActivityAttachment>,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        let id = self
            .allocate_id(rows::KIND)
            .map_err(|_| ActivityError::Exhausted)?;
        self.publish_activity(id, start, receiver, attachments, None)
    }

    fn publish_activity(
        &self,
        id: ObjectId,
        start: Start,
        receiver: Option<CpuId>,
        attachments: Vec<iface_activity::ActivityAttachment>,
        initial_cpu: Option<CpuId>,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        // When the whole kind is quiet, all activities can use the same live
        // counter. A later subscription invalidates it before taking effect.
        let observer = self.state_counter(&id, &start.agent);
        let mask = rows::bit(&id) | start.parent.as_ref().map_or(0, rows::bit);
        let independent = start.parent.is_none();
        let mut prepared = scheduler::Entry::prepare(id.clone(), start, attachments, observer);
        if let Some(cpu) = initial_cpu {
            prepared.pin_before_enqueue(cpu);
        }
        let mut entry = Some(prepared);
        let mut begin = 0;
        if independent
            && let Some(result) = self.local(id.random, |s, stamp| {
                Some(s.create(entry.take().unwrap(), stamp).map(|id| {
                    let claim = receiver.and_then(|cpu| {
                        // A competing FIFO consumer can use the staged input as
                        // soon as this row is unlocked, even before admission returns.
                        s.bind_executor(&id);
                        let (pool, _) = self.pools.as_ref()?;
                        begin = self.turns.as_ref().map_or(0, |p| p.now_ns());
                        (s.available(&id, true) && pool.take_local_first(cpu, &id, true, stamp.time_ns))
                            .then(|| s.claim_ready(&id, cpu, self.stamp()))
                    });
                    (id, claim)
                }))
            })
        {
            let (id, claim) = result?;
            if let Some(activity) = claim.as_ref() {
                self.record_schedule(activity, begin);
            }
            return Ok((id, claim));
        }
        self.update(|_| mask, |s, stamp| s.create(entry.unwrap(), stamp))
            .map(|id| (id, None))
    }

    fn allocate_id(&self, kind: &str) -> Result<ObjectId, PlatformError> {
        ObjectId::generate(kind, self.services.entropy.as_ref())
    }

    fn update<R>(
        &self,
        mask: impl FnOnce(&ActivityState) -> rows::Mask,
        op: impl FnOnce(&mut ActivityState, Stamp) -> R,
    ) -> R {
        self.update_inner(mask, op, ReleaseSweep::None)
    }

    fn update_and_sweep_released<R>(
        &self,
        mask: impl FnOnce(&ActivityState) -> rows::Mask,
        op: impl FnOnce(&mut ActivityState, Stamp) -> R,
    ) -> R {
        self.update_inner(mask, op, ReleaseSweep::All)
    }

    fn update_and_sweep_activity<R>(
        &self,
        activity: &ObjectId,
        mask: impl FnOnce(&ActivityState) -> rows::Mask,
        op: impl FnOnce(&mut ActivityState, Stamp) -> R,
    ) -> R {
        self.update_inner(mask, op, ReleaseSweep::Activity(activity))
    }

    fn update_inner<R>(
        &self,
        mask: impl FnOnce(&ActivityState) -> rows::Mask,
        op: impl FnOnce(&mut ActivityState, Stamp) -> R,
        sweep_released: ReleaseSweep<'_>,
    ) -> R {
        let (result, terminals, changes, policy, retired, requests, attachments) =
            self.state.with(|state| {
                let release_mask = match &sweep_released {
                    ReleaseSweep::None => 0,
                    ReleaseSweep::Activity(id) => state.release_rows_mask_for(id),
                    ReleaseSweep::All => state.release_rows_mask(),
                };
                let mask = mask(state) | release_mask;
                let (result, changes, attachments) =
                    rows::transaction(&self.shards, state, mask, |s| {
                        let result = op(s, self.stamp());
                        let changes = self.notices(s);
                        let attachments = match &sweep_released {
                            ReleaseSweep::None => Vec::new(),
                            ReleaseSweep::Activity(id) => s.sweep_released_for(id),
                            ReleaseSweep::All => s.sweep_released(),
                        };
                        (result, changes, attachments)
                    });
                self.refresh_order(state);
                let observing = state.has_event_waiters();
                if self.event_waiters.load(Ordering::Relaxed) != observing {
                    self.event_waiters.store(observing, Ordering::Release);
                }
                self.publish_deadline(state);
                (
                    result,
                    core::mem::take(&mut state.terminals),
                    changes,
                    state.needs_policy_notice(),
                    core::mem::take(&mut state.retired_source_waits),
                    state.take_requests(),
                    attachments,
                )
            });
        // Attachment destructors are creator code and may re-enter the scheduler.
        drop(attachments);
        for wait in &retired {
            self.services.events.remove_source_wait(wait);
        }
        self.notify_terminals(terminals);
        let _ = self.send_notifications(changes, requests);
        self.notify_policy(policy);
        result
    }

    fn notify_policy(&self, pending: bool) {
        if pending
            && let Some(watch) = self.state.with(|s| s.policy_notice())
            && !(watch.notify)()
        {
            self.state.with(|s| s.retry_notice(&watch));
        }
    }

    fn notify_terminals(&self, terminals: Vec<(Arc<dyn EntryExecutor>, Arc<Activity>)>) {
        for (executor, activity) in terminals {
            if let iface_activity::State::Ended(result) = &activity.state {
                self.complete_reply_for(&activity.id);
                executor.terminated(&activity, result);
            }
        }
    }

    /// One sender publishes in commit order outside the state lock. Callbacks
    /// may enqueue more transitions while the current prefix is being sent.
    pub fn flush_notifications(&self) -> Result<(), NotifyError> {
        let batch = self.outbox().with(ActivityState::begin_notifications);
        self.send_notifications(batch, None)
    }

    // The committer takes the prefix or appends to its active sender. Only
    // a failed sender leaves an unowned prefix. Skip the shared outbox
    // entirely on the normal carrier path.
    fn retry_notifications(&self) -> Result<(), NotifyError> {
        if !self.notification_retry.load(Ordering::Acquire)
            || !self.notification_retry.swap(false, Ordering::AcqRel)
        {
            return Ok(());
        }
        let batch = self.outbox().with(ActivityState::begin_notifications);
        self.publish_prefix(batch, None, true)
    }

    fn send_notifications(
        &self,
        batch: Option<LinkedList<Change>>,
        requests: Option<carrier::Requests>,
    ) -> Result<(), NotifyError> {
        self.publish_prefix(batch, requests, false)
    }

    fn publish_prefix(
        &self,
        batch: Option<LinkedList<Change>>,
        mut requests: Option<carrier::Requests>,
        retry_on_this_carrier: bool,
    ) -> Result<(), NotifyError> {
        let Some(mut batch) = batch else {
            carrier::submit(requests);
            return Ok(());
        };
        loop {
            while let Some(change) = batch.front_mut() {
                if let Err(err) = self.notify(change) {
                    self.outbox().with(|s| {
                        batch.append(&mut s.changes);
                        s.changes = core::mem::take(&mut batch);
                        s.emitting = false;
                        self.notification_retry.store(true, Ordering::Release);
                    });
                    // Only the sender returning this error can promise to
                    // retry it. An unrelated worker may have just finished
                    // checking an empty outbox and be about to retire.
                    if !retry_on_this_carrier {
                        carrier::submit(self.state.with(|s| s.notification_sender_request()));
                    }
                    carrier::submit(requests);
                    return Err(err);
                }
                let activity = change.activity_id();
                let resumed = self.dispatch_row(activity, |s| {
                    s.notification_sent(activity);
                    s.take_requests()
                });
                batch.pop_front();
                carrier::submit(resumed);
            }
            // The transition's observers have seen this prefix. Work may run
            // while the same sender drains changes committed by later callers.
            carrier::submit(requests.take());
            let done = self.outbox().with(|s| {
                core::mem::swap(&mut batch, &mut s.changes);
                if batch.is_empty() {
                    s.emitting = false;
                }
                batch.is_empty()
            });
            if done {
                return Ok(());
            }
        }
    }

    fn notify(&self, change: &mut Change) -> Result<(), NotifyError> {
        if change.event_id.is_none() {
            change.event_id = Some(self.allocate_id("event").map_err(NotifyError::Entropy)?);
        }
        let id = change.event_id.as_ref().expect("allocated event ID");
        let header = change.header(id);
        let published = self
            .services
            .events
            .publish_with(header, &|e| change.detail(e));
        let candidates = match published {
            Ok(candidates) => candidates,
            Err(err) => {
                if err == EventError::Duplicate {
                    change.event_id = None;
                }
                return Err(NotifyError::Event(err));
            }
        };
        if self.services.measurements.enabled() {
            self.services.measurements.record_fixed(change.measurement(id));
        }
        if !candidates.is_empty() {
            (self.services.semantic_candidates)(candidates);
        }
        Ok(())
    }
}

impl<L: Locked<ActivityState> + Send + Sync> Activities for Dispatcher<L> {
    fn prepare_wake(
        &self,
        start: Start,
        attachment: iface_activity::ActivityAttachment,
    ) -> Option<iface_activity::WakeReservation> {
        let (pools, _) = self.pools.as_ref()?;
        if !self.simple.load(Ordering::Acquire)
            || start.parent.is_some()
            || start.input.is_some()
            || !matches!(&start.cause, Some(c) if c.kind == "event")
            || !matches!(&start.resume, ResumeState::System { step: 0, saved } if saved.is_empty())
        {
            return None;
        }
        let id = self.allocate_id(rows::KIND).ok()?;
        let counter = self.state_counter(&id, &start.agent)?;
        if !counter.is_unobserved() {
            return None;
        }
        let binding = (start.program.id.clone(), start.program.version);
        let bound = self.row(&id).with(|s| {
            s.bindings.get(&binding) == Some(&ExecutorClass::HARNESS.category)
                && s.executors.contains_key(&ExecutorClass::HARNESS.category)
        });
        if !bound {
            return None;
        }
        let bytes = core::mem::size_of::<PreparedActivity>()
            + core::mem::size_of::<scheduler::Entry>()
            + core::mem::size_of::<Activity>()
            + 2 * core::mem::size_of::<iface_activity::ActivityAttachment>()
            + 2 * id.kind.capacity()
            + start.agent.kind.capacity()
            + start.program.id.kind.capacity()
            + start.environment.kind.capacity()
            + start.cause.as_ref()?.kind.capacity();
        let row = scheduler::Entry::reserve_wake(id.clone(), start, attachment, counter);
        Some(iface_activity::WakeReservation {
            id,
            bytes,
            storage: Box::new(PreparedActivity {
                pool: Arc::downgrade(pools),
                entry: Some(row),
            }),
        })
    }

    fn try_admit_wake(
        &self,
        reservation: &mut iface_activity::WakeReservation,
        cause: &ObjectId,
        program: &iface_object::WeakVersion,
        handoff: &mut dyn FnMut(),
    ) -> bool {
        self.try_admit_wake_for(
            iface_activity::WakeConsumer::Automatic,
            reservation,
            cause,
            program,
            handoff,
        )
    }

    fn try_admit_wake_for(
        &self,
        consumer: iface_activity::WakeConsumer,
        reservation: &mut iface_activity::WakeReservation,
        cause: &ObjectId,
        program: &iface_object::WeakVersion,
        handoff: &mut dyn FnMut(),
    ) -> bool {
        // The ordinary transitions emit the individual transition records during capture.
        if cause.kind != "event"
            || self.turns.is_some()
            || agent_base::timing::active()
            || !self.simple.load(Ordering::Acquire)
        {
            return false;
        }
        let Some((pools, _)) = &self.pools else {
            return false;
        };
        let Some(prepared) = reservation.storage.downcast_mut::<PreparedActivity>() else {
            return false;
        };
        if prepared.pool.as_ptr() != Arc::as_ptr(pools) {
            return false;
        }
        let slot = &mut prepared.entry;
        self.row(&reservation.id)
            .try_with(|s| {
                let stamp = self.stamp();
                (stamp.manual_claims == (consumer == iface_activity::WakeConsumer::Manual))
                    && self.simple.load(Ordering::Acquire)
                    && s.try_wake(
                        reservation.id.random,
                        slot,
                        cause,
                        program,
                        stamp,
                        pools,
                        handoff,
                    )
            })
            .unwrap_or(false)
    }

    fn register_category(
        &self,
        class: ExecutorClass,
        executor: Arc<dyn EntryExecutor>,
    ) -> Result<(), ObjectError> {
        let requests = self.state.with(|s| {
            let alloc::collections::btree_map::Entry::Vacant(slot) =
                s.executors.entry(class.category)
            else {
                return Err(ObjectError::AlreadyExists);
            };
            slot.insert((class, executor.clone()));
            for shard in &self.shards {
                shard.with(|s| {
                    s.executors
                        .insert(class.category, (class, executor.clone()));
                });
            }
            rows::transaction(&self.shards, s, rows::ALL, |s| {
                s.enable_category(class.category)
            });
            Ok(s.take_requests())
        })?;
        carrier::submit(requests);
        Ok(())
    }
    fn bind_program_category(
        &self,
        revision: &ObjectVersion,
        category: ExecutorCategory,
    ) -> Result<(), ObjectError> {
        self.state.with(|s| {
            let key = (revision.id.clone(), revision.version);
            match s.bindings.entry(key.clone()) {
                alloc::collections::btree_map::Entry::Occupied(bound) => {
                    if *bound.get() != category {
                        return Err(ObjectError::AlreadyExists);
                    }
                }
                alloc::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(category);
                    for shard in &self.shards {
                        shard.with(|row| row.bindings.insert(key.clone(), category));
                    }
                }
            }
            Ok(())
        })
    }
    fn activity_category(&self, id: &ObjectId) -> Option<ExecutorCategory> {
        self.row(id).with(|s| s.category(id))
    }
    fn launch_program(
        &self,
        caller: &CallContext,
        revision: &ObjectVersion,
        entry: &Entry,
        env: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        let executor = self
            .state
            .with(|s| {
                let category = s
                    .select(revision, |class| (class.entry)(revision, entry))
                    .map_err(|_| ObjectError::InvalidData)?;
                Ok::<_, ObjectError>(
                    category
                        .and_then(|key| s.executors.get(&key))
                        .map(|(_, executor)| executor.clone()),
                )
            })?
            .ok_or(ObjectError::Unsupported)?;
        let id = executor.launch(caller, revision, entry, env, input)?;
        self.delegate_to_executor(&id);
        Ok(id)
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        let row = self.row(&activity.id);
        let Some((executor, running, ready_since)) = row.with(|s| s.enter(&activity.id)) else {
            // Cancellation can win between claiming a carrier and entering the executor.
            return if row.with(|s| s.is_cancelled(&activity.id)) {
                Ok(())
            } else {
                Err(String::from(
                    "activity is not running or has no registered executor",
                ))
            };
        };
        let measure = self.services.measurements.enabled();
        if measure || self.turns.is_some() {
            // Both traces describe the same entry on the clock that stamped Ready.
            let entered = self.services.clock.now_ns();
            let cpu = (self.services.current_cpu)();
            if measure {
                self.services.measurements.record_fixed(FixedRecord {
                    time_ns: entered,
                    cpu,
                    kind: "activity.carrier.enter",
                    object: Some(TraceId::from_object(&running.start.agent)),
                    activity: Some(TraceId::from_object(&running.id)),
                    cause: running.start.cause.as_ref().map(TraceId::from_object),
                    value: entered.saturating_sub(ready_since),
                });
            }
            if let Some(p) = &self.turns {
                p.span(
                    "ready_carrier_entry",
                    &running.id,
                    None,
                    ready_since,
                    entered,
                    u64::from(cpu),
                );
            }
        }
        let result = executor.execute_step(&running);
        if let Err(error) = &result {
            // finish only transitions a still-running activity. A committed
            // wait, cancellation or terminal outcome wins over this error.
            let _ = self.finish(&running.id, EndState::Failed(error.clone()));
        }
        // A yielding caller retains its reply receiver until it consumes the
        // reply on a later step, as it would with an already-published Ready.
        if !matches!(result, Ok(ExecutorStep::Yield(_))) {
            self.complete_reply_for(&activity.id);
        }
        drop(running);
        let (caller, result) = if let Ok(ExecutorStep::Yield(resume)) = result {
            let ((caller, sweep), result) = self.leave_yielded(&activity.id, resume);
            if sweep {
                self.update_and_sweep_activity(&activity.id, |_| 0, |_, _| ());
            }
            (caller, result)
        } else {
            let ((exit, sweep), terminals, result, requests) =
                self.dispatch_row(&activity.id, |s| {
                    let caller = s.leave(&activity.id);
                    // A running executor may discover cancellation while publishing its
                    // last transition. The cancellation already supplies the terminal result.
                    let result = match result {
                        Err(_) if s.is_cancelled(&activity.id) => Ok(()),
                        other => other.map(|_| ()),
                    };
                    (
                        caller,
                        core::mem::take(&mut s.terminals),
                        result,
                        s.take_requests(),
                    )
                });
            if sweep {
                self.update_and_sweep_activity(&activity.id, |_| 0, |_, _| ());
            }
            self.notify_terminals(terminals);
            carrier::submit(requests);
            (exit, result)
        };
        if let Some(caller) = caller {
            self.handoff_reply(&activity.id, &caller);
        }
        result
    }
    fn watch_schedule(
        &self,
        watch: Option<iface_activity::ScheduleWatch>,
    ) -> Result<(), ActivityError> {
        self.update(
            |_| {
                self.simple.store(false, Ordering::Release);
                rows::ALL
            },
            |s, _| s.watch_schedule(watch),
        )
    }
    fn schedule_snapshot(
        &self,
        owner: &ObjectId,
    ) -> Result<iface_activity::ScheduleSnapshot, ActivityError> {
        self.state
            .with(|s| rows::transaction(&self.shards, s, rows::ALL, |s| s.snapshot(owner)))
    }
    fn submit_hints(
        &self,
        owner: &ObjectId,
        revision: u64,
        hints: Vec<ScheduleHint>,
    ) -> Result<bool, ActivityError> {
        self.state.with(|s| {
            rows::transaction(&self.shards, s, rows::ALL, |s| {
                s.submit_hints(owner, revision, hints)
            })
        })
    }
    fn reserve_creation(
        &self,
        start: Start,
    ) -> Result<iface_activity::ActivityReservation, iface_activity::ReservationError> {
        let id = self.allocate_id(rows::KIND).map_err(|_| ActivityError::Exhausted)?;
        Ok(iface_activity::ActivityReservation::new(id, start, &self.reservation_issuer))
    }

    fn publish_reserved(
        &self,
        reservation: iface_activity::ActivityReservation,
        attachments: Vec<iface_activity::ActivityAttachment>,
        cpu: Option<CpuId>,
    ) -> Result<ObjectId, iface_activity::ReservationError> {
        let (id, start) = reservation.redeem(&self.reservation_issuer)?;
        let (id, _) = self.publish_activity(id, start, None, attachments, cpu)?;
        Ok(id)
    }

    fn create(&self, start: Start) -> Result<ObjectId, ActivityError> {
        self.create_activity(start, None, Vec::new())
            .map(|(id, _)| id)
    }
    fn create_with_attachment(
        &self,
        start: Start,
        attachment: iface_activity::ActivityAttachment,
    ) -> Result<ObjectId, ActivityError> {
        self.create_activity(start, None, alloc::vec![attachment])
            .map(|(id, _)| id)
    }
    fn create_with_attachments(
        &self,
        start: Start,
        attachments: Vec<iface_activity::ActivityAttachment>,
    ) -> Result<ObjectId, ActivityError> {
        self.create_activity(start, None, attachments)
            .map(|(id, _)| id)
    }
    fn attachment(&self, id: &ObjectId) -> Option<iface_activity::ActivityAttachment> {
        self.row(id)
            .with(|state| state.records.get(id)?.attachment.first().cloned())
    }
    fn watch_reclamation(
        &self,
        id: &ObjectId,
    ) -> Result<Option<iface_activity::ReclamationWatch>, ActivityError> {
        self.row(id)
            .with(|state| state.watch_reclamation(id).map(Some))
    }
    fn attachments(&self, id: &ObjectId) -> Vec<iface_activity::ActivityAttachment> {
        self.row(id).with(|state| {
            state
                .records
                .get(id)
                .map_or_else(Vec::new, |entry| entry.attachment.clone())
        })
    }
    fn create_on_carrier(
        &self,
        start: Start,
        cpu: CpuId,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_activity(start, Some(cpu), Vec::new())
    }
    fn create_on_carrier_with_attachment(
        &self,
        start: Start,
        cpu: CpuId,
        attachment: iface_activity::ActivityAttachment,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_activity(start, Some(cpu), alloc::vec![attachment])
    }
    fn create_on_carrier_with_attachments(
        &self,
        start: Start,
        cpu: CpuId,
        attachments: Vec<iface_activity::ActivityAttachment>,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_activity(start, Some(cpu), attachments)
    }
    fn set_manual_claims(&self, manual: bool) -> bool {
        self.manual_claims.swap(manual, Ordering::AcqRel)
    }
    fn manual_claims_enabled(&self) -> bool {
        self.manual_claims.load(Ordering::Acquire)
    }
    fn delegate_to_executor(&self, id: &ObjectId) {
        let requests = self.dispatch_row(id, |s| {
            if s.bind_executor(id) {
                s.request_carrier(id);
            }
            s.take_requests()
        });
        carrier::submit(requests);
    }
    fn claim_and_delegate(&self, id: &ObjectId, cpu: CpuId) -> Option<Arc<Activity>> {
        let begin = self.turns.as_ref().map_or(0, |p| p.now_ns());
        if let Some((pool, _)) = &self.pools
            && let Some(claimed) = self.local(id.random, |s, stamp| {
                if !s.available(id, false) || !pool.take_local_first(cpu, id, false, stamp.time_ns) {
                    return None;
                }
                let claimed = s.claim_ready(id, cpu, stamp);
                s.bind_executor(id);
                Some(claimed)
            })
        {
            self.record_schedule(&claimed, begin);
            return Some(claimed);
        }
        let claimed = self.next_shared(cpu);
        self.delegate_to_executor(id);
        claimed
    }
    fn delegate_on_carrier(&self, id: &ObjectId, cpu: CpuId) -> Option<Arc<Activity>> {
        let begin = self.turns.as_ref().map_or(0, |p| p.now_ns());
        // The receiving carrier often created the FIFO head itself. Bind and
        // claim it under one row lock. A different head still goes first.
        if let Some((pool, _)) = &self.pools
            && let Some(claimed) = self.local(id.random, |s, stamp| {
                s.bind_executor(id);
                let claimed = (s.available(id, true) && pool.take_local_first(cpu, id, true, stamp.time_ns))
                    .then(|| s.claim_ready(id, cpu, stamp));
                Some(claimed)
            })
        {
            if let Some(activity) = claimed {
                self.record_schedule(&activity, begin);
                return Some(activity);
            }
        } else {
            self.dispatch_row(id, |s| s.bind_executor(id));
        }
        let chosen = self.claim(cpu, false, true);
        if chosen.as_ref().is_none_or(|activity| &activity.id != id)
            && let Some((driver, affinity)) = self
                .row(id)
                .with(|s| Some((s.dispatch.as_ref()?.clone(), s.carrier_affinity(id)?)))
        {
            driver.wake_displaced(affinity, cpu);
        }
        chosen
    }
    fn ready(&self, id: &ObjectId) -> Result<(), ActivityError> {
        if let Some(result) = self.local(id.random, |s, stamp| Some(s.ready(id, stamp))) {
            return result;
        }
        self.update(|_| rows::bit(id), |s, stamp| s.ready(id, stamp))
    }
    fn next(&self, cpu: CpuId) -> Option<Activity> {
        self.next_shared(cpu).map(Arc::unwrap_or_clone)
    }
    fn next_shared(&self, cpu: CpuId) -> Option<Arc<Activity>> {
        self.claim(cpu, false, false)
    }
    fn next_for_carrier(&self, cpu: CpuId) -> Option<Activity> {
        self.claim(cpu, true, false).map(Arc::unwrap_or_clone)
    }
    fn carrier_timestamp(&self) -> Option<u64> {
        self.turns.as_ref().map(|probe| probe.now_ns())
    }
    fn claim_submitted_carrier(&self, cpu: CpuId, submitted: Option<u64>) -> Option<Activity> {
        let entered = self.carrier_timestamp();
        let activity = self.next_for_carrier(cpu)?;
        if let (Some(p), Some(submitted), Some(entered)) = (&self.turns, submitted, entered) {
            p.span(
                "carrier_entry",
                &activity.id,
                None,
                submitted,
                entered,
                u64::from(cpu),
            );
        }
        Some(activity)
    }
    fn yield_ready(&self, id: &ObjectId, resume: ResumeState) -> Result<(), ActivityError> {
        let mut resume = Some(resume);
        if let Some(result) = self.local(id.random, |s, stamp| {
            Some(s.yield_ready(id, resume.take().unwrap(), stamp))
        }) {
            return result;
        }
        self.update(
            |_| rows::bit(id),
            |s, stamp| s.yield_ready(id, resume.unwrap(), stamp),
        )
    }
    fn wait(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        on: WaitCondition,
    ) -> Result<(), ActivityError> {
        if matches!(on, WaitCondition::EventSources(_)) {
            return Err(ActivityError::InvalidTransition);
        }
        let mut resume = Some(resume);
        let on = if external_condition(&on) {
            let mut pending = Some(on);
            if let Some(result) = self.local(id.random, |s, stamp| {
                if !s.local_wait(id) {
                    return None;
                }
                Some(s.wait(id, resume.take().unwrap(), pending.take().unwrap(), stamp, None))
            }) {
                return result;
            }
            pending.unwrap()
        } else {
            on
        };
        let watch = self.borrow_watch(&on);
        let (result, immediate) = self.update(
            |s| match &on {
                WaitCondition::Activity(target)
                | WaitCondition::BorrowReleased { holder: target, .. } => {
                    s.wait_rows(id, core::slice::from_ref(target))
                }
                _ => rows::bit(id),
            },
            |s, stamp| {
                let result = s.wait(id, resume.unwrap(), on.clone(), stamp, watch);
                let immediate = match on {
                    WaitCondition::Timer { deadline_ns }
                        if result.is_ok() && deadline_ns <= stamp.time_ns =>
                    {
                        Some((stamp.time_ns, self.turns.as_ref().map_or(0, |p| p.now_ns())))
                    }
                    _ => None,
                };
                (result, immediate)
            },
        );
        if let (Some(p), Some((observed, ready))) = (&self.turns, immediate) {
            p.span("timer_ready", id, None, observed, ready, observed);
        }
        result
    }
    fn wait_any(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        members: &[ObjectId],
    ) -> Result<(), ActivityError> {
        self.update(
            |s| s.wait_rows(id, members),
            |s, stamp| s.wait_any(id, resume, members, stamp),
        )
    }
    fn wait_for_events(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        sources: &[iface_event::EventSource],
    ) -> Result<WaitCondition, ActivityError> {
        let mut resume = Some(resume);
        let mut register = |s: &mut ActivityState, stamp| {
            if sources.is_empty()
                || !matches!(s.activity_state(id)?, iface_activity::State::Running { .. })
            {
                return Err(ActivityError::InvalidTransition);
            }
            // The bus releases its index lock before requesting a wake, so
            // a concurrent publication sees the complete scheduler handoff.
            let wait = self
                .services
                .events
                .register_source_wait(id, sources)
                .map_err(|e| match e {
                    EventError::Exhausted => ActivityError::Exhausted,
                    _ => ActivityError::InvalidTransition,
                })?;
            let condition = WaitCondition::EventSources(wait.clone());
            if let Err(error) = s.wait(id, resume.take().unwrap(), condition.clone(), stamp, None) {
                s.retired_source_waits.push(wait);
                return Err(error);
            }
            if !matches!(s.activity_state(id)?, iface_activity::State::Waiting(_)) {
                s.retired_source_waits.push(wait);
            }
            Ok(condition)
        };
        if let Some(result) = self.local(id.random, |s, stamp| {
            s.local_wait(id).then(|| register(s, stamp))
        }) {
            return result;
        }
        self.update(|_| rows::bit(id), register)
    }
    fn take_wait_winner(&self, id: &ObjectId) -> Option<ObjectId> {
        self.state.with(|s| s.winners.remove(id))
    }
    fn set_wait_deadline(
        &self,
        on: &WaitCondition,
        deadline_ns: Option<u64>,
    ) -> Result<(), ActivityError> {
        if let (Some((_, waits)), Some(guard), Some(alarm)) =
            (&self.pools, &self.alarm_guard, &self.alarm)
        {
            waits.set_deadline(on, deadline_ns);
            self.publish_partition_deadline(waits, guard, alarm);
        } else {
            self.state.with(|s| {
                s.waiters.set_deadline(on, deadline_ns);
                self.publish_deadline(s);
            });
        }
        Ok(())
    }
    fn signal(&self, condition: &WaitCondition) -> Vec<ObjectId> {
        if let WaitCondition::Timer { deadline_ns } = condition
            && let Some(alarm) = &self.alarm
            && alarm.deadline.load(Ordering::Acquire) > *deadline_ns
            && !alarm.failed.load(Ordering::Relaxed)
        {
            return Vec::new();
        }
        let _signal = match condition {
            WaitCondition::Model(id) => {
                iface_object::TurnSpan::start(self.turns.as_deref(), "signal", id, None)
            }
            _ => None,
        };
        if let WaitCondition::Timer { deadline_ns } = condition {
            return self.release_timers(*deadline_ns, *deadline_ns);
        }
        if external_condition(condition)
            && let Some((_, partitions)) = &self.pools
        {
            // Removing the condition elects the waking thread. A rival signal
            // cannot re-register this continuation until its row is ready.
            let Some(ids) = partitions.take_external(condition) else {
                return Vec::new();
            };
            return ids
                .into_ids()
                .filter(|id| {
                    self.local(id.random, |s, stamp| {
                        Some(s.release_external(id, condition, stamp))
                    })
                    .unwrap_or_else(|| {
                        self.update(
                            |_| rows::bit(id),
                            |s, stamp| s.release_external(id, condition, stamp),
                        )
                    })
                })
                .collect();
        }
        self.update(
            |s| s.signal_rows(condition),
            |s, stamp| s.signal(condition, stamp),
        )
    }
    fn interrupt_wait(&self, id: &ObjectId, expected: &WaitCondition) -> bool {
        if (matches!(expected, WaitCondition::EventSources(_)) || external_condition(expected))
            && let Some(woke) = self.local(id.random, |s, stamp| {
                s.local_wait(id)
                    .then(|| s.interrupt_wait(id, expected, stamp))
            })
        {
            return woke;
        }
        self.update(
            |_| rows::bit(id),
            |s, stamp| s.interrupt_wait(id, expected, stamp),
        )
    }
    fn subscription_wait_interest(&self) -> Option<Arc<AtomicBool>> {
        Some(self.event_waiters.clone())
    }
    fn set_ready_observer(&self, observer: Option<iface_activity::ReadyObserver>) -> bool {
        let endpoint = Arc::new(notification::ReadyEndpoint {
            clock: self.services.clock.clone(),
            cpu: self.services.current_cpu,
            measurements: self.services.measurements.clone(),
            entropy: self.services.entropy.clone(),
            observer,
        });
        self.state.with(|s| {
            s.ready_endpoint = Some(endpoint.clone());
            for shard in &self.shards {
                shard.with(|row| row.ready_endpoint = Some(endpoint.clone()));
            }
        });
        true
    }
    fn signal_subscriptions(&self, subscriptions: &[ObjectId]) {
        if !self.event_waiters.load(Ordering::Acquire)
            || !subscriptions.iter().any(|subscription| {
                let on = WaitCondition::Event {
                    subscription: subscription.clone(),
                };
                match &self.pools {
                    Some((_, waiters)) => waiters.contains(&on),
                    None => self.state.with(|s| s.waiters.contains(&on)),
                }
            })
        {
            agent_base::timing::mark(agent_base::timing::tracepoint::event::UNRELATED_EVENT_UPDATES, 1, 0);
            return;
        }
        self.update(
            |s| {
                subscriptions.iter().fold(0, |mask, subscription| {
                    mask | s.signal_rows(&WaitCondition::Event {
                        subscription: subscription.clone(),
                    })
                })
            },
            |s, stamp| s.signal_subscriptions(subscriptions, stamp),
        );
    }
    fn finish_after_reply(&self, receiver: &ObjectId, caller: ObjectId) -> bool {
        if &caller == receiver || caller.kind != rows::KIND {
            return false;
        }
        self.row(receiver)
            .with(|s| s.finish_after_reply(receiver, caller))
    }
    fn reclaim_reply_receivers(&self) {
        self.reap_reply_receivers();
    }
    fn finish(&self, id: &ObjectId, result: EndState) -> Result<(), ActivityError> {
        self.complete_reply_for(id);
        self.finish_activity(id, result)
    }
    fn cancel(&self, id: &ObjectId) -> Result<(), ActivityError> {
        self.update_and_sweep_released(|_| rows::ALL, |s, stamp| s.cancel(id, stamp))
    }
    fn release(
        &self,
        id: &ObjectId,
        when: iface_activity::ReleaseWhen,
    ) -> Result<(), ActivityError> {
        // A new child, scheduling hint or deferred release must take this
        // same row before installing its coordinator entry. If removal wins,
        // subsequent operations observe Unknown. Drop leases after unlocking.
        if when == iface_activity::ReleaseWhen::Now
            && !self.shards.is_empty()
            && self.simple.load(Ordering::Acquire)
            && let Some(attachments) = self.row(id).with(|s| {
                if self.simple.load(Ordering::Acquire) {
                    s.reclaim_ended_root(id)
                } else {
                    None
                }
            })
        {
            drop(attachments);
            return Ok(());
        }
        self.update_and_sweep_activity(
            id,
            |s| s.release_operation_rows_mask(id),
            |s, _| s.release(id, when),
        )
    }
    fn notification_backpressure(&self) -> iface_activity::NotificationBackpressure {
        let mut total = self.state.with(|s| s.notification_backpressure());
        for shard in &self.shards {
            let local = shard.with(|s| s.notification_backpressure());
            total.pause_count += local.pause_count;
            total.max_pending = total.max_pending.max(local.max_pending);
        }
        total
    }
    fn owner_idle(&self, owner: &ObjectId) -> Option<bool> {
        self.state.try_with(|state| {
            if !state.owner_idle(owner, 0..rows::SHARDS) {
                return Some(false);
            }
            // A transaction returns each row partition to its own lock before
            // releasing the coordinator. Only this index can hold rows here.
            for (i, shard) in self.shards.iter().enumerate() {
                if !shard.try_with(|s| s.owner_idle(owner, i..i + 1))? {
                    return Some(false);
                }
            }
            Some(true)
        })?
    }

    fn activity_usage(&self) -> Result<iface_activity::ActivityUsage, ActivityError> {
        // Mutations take the coordinator lock before borrowing row shards. Keep
        // it while counting each shard so the snapshot cannot miss an in-flight
        // transaction's temporarily borrowed record maps.
        Ok(self.state.with(|state| {
            let mut usage = state.activity_usage();
            for shard in &self.shards {
                let local = shard.with(|state| state.activity_usage());
                usage.records += local.records;
                usage.children += local.children;
                usage.entries.extend(local.entries);
            }
            usage
        }))
    }
    fn running_times(&self, id: &ObjectId) -> Option<(u64, u64)> {
        self.row(id).with(|s| s.running_times(id))
    }
    fn get(&self, id: &ObjectId) -> Result<Activity, ActivityError> {
        self.get_shared(id).map(Arc::unwrap_or_clone)
    }
    fn get_shared(&self, id: &ObjectId) -> Result<Arc<Activity>, ActivityError> {
        self.row(id).with(|s| s.shared(id))
    }
    fn is_ended(&self, id: &ObjectId) -> Result<bool, ActivityError> {
        self.row(id).with(|s| {
            s.activity_state(id)
                .map(|state| matches!(state, iface_activity::State::Ended(_)))
        })
    }
    fn ready_queue(&self) -> Vec<ObjectId> {
        let entries = match &self.pools {
            Some((p, _)) => p.snapshot(),
            None => self.state.with(|s| s.ready_queue.snapshot()),
        };
        entries.into_iter().map(|(_, _, id)| id).collect()
    }
    fn agent_subscriptions(&self) -> Option<Arc<dyn iface_event::AgentSubscriptions>> {
        self.graph
            .as_ref()
            .map(|g| g.clone() as Arc<dyn iface_event::AgentSubscriptions>)
    }

    fn subscription_reorders(&self) -> u64 {
        self.pools.as_ref().map_or_else(
            || self.state.with(|s| s.ready_queue.changed),
            |(p, _)| p.changed_choices(),
        )
    }
    fn subscription_rank_scans(&self) -> u64 {
        self.pools.as_ref().map_or_else(
            || self.state.with(|s| s.ready_queue.rank_scans),
            |(p, _)| p.rank_scans(),
        )
    }
    fn ready_count(&self) -> usize {
        match &self.pools {
            Some((p, _)) => p.len(),
            None => self.state.with(|s| s.ready_queue.len()),
        }
    }
    fn graph(&self) -> WaitGraph {
        self.state.with(|s| s.graph())
    }
    fn hint(&self, hint: ScheduleHint) -> Result<(), ActivityError> {
        let bit = rows::bit(&hint.activity);
        self.update(|_| bit, |s, _| s.hint(hint))
    }
    fn hint_wait_chain(&self, path: &[ObjectId], priority: i32) -> Result<bool, ActivityError> {
        if path.is_empty() {
            return Ok(false);
        }
        let mask = path.iter().fold(0, |mask, id| mask | rows::bit(id));
        self.update(|_| mask, |s, _| s.hint_wait_chain(path, priority))
    }
    fn hint_owner(&self, owner: &ObjectId, priority: Option<i32>) -> Result<(), ActivityError> {
        self.state.with(|s| {
            s.set_owner_priority(owner, priority);
            for row in &self.shards {
                row.with(|part| part.set_owner_priority(owner, priority));
            }
            self.refresh_order(s);
        });
        Ok(())
    }
}
