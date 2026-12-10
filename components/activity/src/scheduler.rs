use crate::notification::{Change, Identity, ReadyEndpoint, Stamp, count_notices};
use crate::rows::{self, ALL, Mask, Rows};
use crate::{
    ready::{LaneOrder, Rank, Ranked, RankedRow, Ready},
    waiters::Waiters,
};
use alloc::boxed::Box;
use alloc::{
    collections::{BTreeMap, BTreeSet, LinkedList},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_activity::{
    Activity, ActivityError, EndState, EntryExecutor, ExecutorCategory, ExecutorClass, ResumeState,
    ScheduleHint, ScheduleSnapshot, ScheduleWatch, Start, State, WaitCondition, WaitGraph,
};
use iface_object::ObjectId;
use iface_platform::CpuId;

pub(super) const NOTIFICATION_BACKLOG_LIMIT: usize = 64;
const NOTIFICATION_RESUME_BELOW: usize = NOTIFICATION_BACKLOG_LIMIT / 2;
const DISPATCH_NOTIFICATION_RESERVE: usize = 3;

enum ReplyExit {
    None,
    Handoff(ObjectId),
    Closing,
}

pub(super) struct Entry {
    reply_exit: ReplyExit,
    group: Option<Vec<ObjectId>>,
    used_group: bool,
    // Once another index owns lifetime information, reclamation must go
    // through the coordinator even if this root has since become terminal.
    coordinated_release: bool,
    // Published under the same row lock as terminal and carrier transitions.
    // A subsequently created child inherits membership in a released subtree.
    in_released_tree: bool,
    has_deferred_children: bool,
    // A carrier can still be using this immutable public snapshot after a
    // handoff. Keep subsequent changes in the row until a snapshot is requested.
    activity: Arc<Activity>,
    pub(super) owner_number: u128,
    pending_state: Option<State>,
    pending_resume: Option<ResumeState>,
    reclamation: Option<Arc<Reclamation>>,
    pub(super) attachment: Vec<iface_activity::ActivityAttachment>,
    observer: Option<Arc<dyn iface_event::UnobservedPublications>>,
    identity: Option<Arc<Identity>>,
    category: Option<ExecutorCategory>,
    since_ns: u64,
    ready_since: u64,
    // A reply can arrive on the callee’s CPU. Prefer the CPU that last ran
    // the caller; peers can still steal the continuation once it has aged.
    reply_cpu: Option<CpuId>,
    affinity: Option<CpuId>,
    rank: Option<Rank>,
    explicit_priority: Option<i32>,
    ready_position: Option<(usize, u64)>,
    // A Ready ticket awaiting admission to the automatic index. A carrier
    // leaving its previous step and a late executor grant can each enable it.
    pending_ticket: Option<(usize, u64)>,
    policy_hint: Option<PolicyHint>,
    carriers: usize,
    executor_bound: bool,
    manual_ready: bool,
    managed_timer: bool,
    pending_notifications: usize,
    backpressure_paused: bool,
    borrow_watch: Option<iface_object::BorrowWatch>,
}

impl Entry {
    pub(super) fn reserve_wake(
        id: ObjectId,
        start: Start,
        attachment: iface_activity::ActivityAttachment,
        counter: Arc<dyn iface_event::UnobservedPublications>,
    ) -> Box<Self> {
        let mut attachments = Vec::with_capacity(2);
        attachments.push(attachment);
        let mut entry = Self::prepare(id, start, attachments, Some(counter));
        entry.category = Some(ExecutorClass::HARNESS.category);
        entry.executor_bound = true;
        Box::new(entry)
    }

    pub(super) fn accept_wake(
        &mut self,
        cause: &ObjectId,
        stamp: Stamp,
        pin: iface_activity::ActivityAttachment,
    ) {
        let snapshot = Arc::get_mut(&mut self.activity).expect("private prepared activity");
        snapshot.start.cause.as_mut().unwrap().random = cause.random;
        snapshot.state = State::Ready;
        self.manual_ready = stamp.manual_claims;
        self.attachment.push(pin);
        self.since_ns = stamp.time_ns;
        self.ready_since = stamp.time_ns;
    }

    pub(super) fn pin_before_enqueue(&mut self, cpu: CpuId) {
        self.affinity = Some(cpu);
        self.explicit_priority = Some(0);
    }

    pub fn prepare(
        id: ObjectId,
        start: Start,
        attachment: Vec<iface_activity::ActivityAttachment>,
        observer: Option<Arc<dyn iface_event::UnobservedPublications>>,
    ) -> Self {
        iface_measure::names::register(&start.agent.kind);
        iface_measure::names::register(&start.environment.kind);
        if let Some(cause) = &start.cause {
            iface_measure::names::register(&cause.kind);
        }
        let activity = Arc::new(Activity {
            id,
            resume: start.resume.clone(),
            start,
            state: State::Created,
        });
        Self {
            observer,
            identity: None,
            owner_number: activity.start.agent.random,
            activity,
            pending_state: None,
            pending_resume: None,
            reclamation: None,
            attachment,
            category: None,
            since_ns: 0,
            ready_since: 0,
            reply_cpu: None,
            affinity: None,
            rank: None,
            explicit_priority: None,
            ready_position: None,
            pending_ticket: None,
            policy_hint: None,
            carriers: 0,
            executor_bound: false,
            manual_ready: false,
            managed_timer: false,
            pending_notifications: 0,
            backpressure_paused: false,
            reply_exit: ReplyExit::None,
            group: None,
            used_group: false,
            coordinated_release: false,
            in_released_tree: false,
            has_deferred_children: false,
            borrow_watch: None,
        }
    }
    fn state(&self) -> &State {
        self.pending_state.as_ref().unwrap_or(&self.activity.state)
    }

    fn replace_state(&mut self, state: State) -> State {
        if matches!((&state, &self.activity.state),
            (State::Running { cpu }, State::Running { cpu: old }) if cpu == old)
            && let Some(previous) = self.pending_state.take()
        {
            return previous;
        }
        if self.pending_state.is_none()
            && let Some(snapshot) = Arc::get_mut(&mut self.activity)
        {
            return core::mem::replace(&mut snapshot.state, state);
        }
        self.pending_state
            .replace(state)
            .unwrap_or_else(|| self.activity.state.clone())
    }

    fn set_resume(&mut self, resume: ResumeState) {
        // Empty system continuations often yield and resume the same step.
        // The current public snapshot already owns exactly that continuation.
        if let (
            ResumeState::System { step, saved },
            ResumeState::System {
                step: old,
                saved: previous,
            },
        ) = (&resume, &self.activity.resume)
            && step == old
            && saved.is_empty()
            && previous.is_empty()
        {
            self.pending_resume = None;
            return;
        }
        if let Some(snapshot) = Arc::get_mut(&mut self.activity) {
            snapshot.resume = resume;
            self.pending_resume = None;
        } else {
            self.pending_resume = Some(resume);
        }
    }

    fn queued(&self) -> crate::ready::Queued {
        crate::ready::Queued::new(self.activity.id.random, &self.activity.start.agent)
    }

    fn lane_order(&self, fifo: bool, owners: &BTreeMap<ObjectId, i32>) -> LaneOrder {
        LaneOrder {
            required: self.affinity,
            priority: if fifo {
                Default::default()
            } else {
                (
                    self.explicit_priority
                        .or_else(|| owners.get(&self.activity.start.agent).copied())
                        .unwrap_or(0),
                    0,
                    0,
                )
            },
        }
    }

    fn ranked_row(&self, lane: usize, key: rows::RowKey) -> RankedRow {
        RankedRow {
            lane,
            key,
            home: self.affinity.unwrap_or(lane as CpuId),
            ready_ns: self.since_ns,
            lines: [
                core::ptr::addr_of!(self.carriers).addr(),
                core::ptr::addr_of!(self.activity).addr(),
                Arc::as_ptr(&self.activity).addr().saturating_sub(1),
                core::ptr::addr_of!(self.activity.state).addr(),
            ],
        }
    }

    fn leave_rank(&mut self, ranked: &mut Option<Ranked>) {
        if let Some(rank) = self.rank.take()
            && let Some(order) = ranked
        {
            order.remove(rank);
        }
    }

    fn invalidate_hint(&mut self, policy: &mut Option<Policy>, revision: &mut u64) {
        if let Some(policy) = policy
            && (self.owner_number != policy.watch.owner.random
                || self.activity.start.agent.kind != policy.watch.owner.kind)
        {
            *revision = revision.wrapping_add(1);
            policy.dirty = true;
            self.policy_hint = None;
        }
    }

    fn transition_notice(
        &mut self,
        from: State,
        stamp: Stamp,
        endpoint: Option<&ReadyEndpoint>,
        max_pending: &mut usize,
        changes: &mut LinkedList<Change>,
    ) {
        if let Some([notice]) = count_notices(self.observer.as_deref(), endpoint, stamp.cpu) {
            if let (Some(id), Some(ep), Some(counter)) =
                (notice, endpoint, self.observer.as_deref())
            {
                ep.counted_state(
                    id,
                    counter,
                    &self.activity,
                    Some(&from),
                    self.state(),
                    stamp,
                    self.since_ns,
                );
            }
        } else {
            if self.identity.is_none() {
                self.identity = Some(Identity::new(&self.activity));
            }
            let identity = self.identity.as_ref().expect("notification identity");
            self.pending_notifications += 1;
            *max_pending = (*max_pending).max(self.pending_notifications);
            changes.push_back(Change::new(
                identity,
                self.state(),
                Some(from),
                stamp,
                self.since_ns,
            ));
        }
        self.since_ns = stamp.time_ns;
        if let Some(watch) = &self.reclamation
            && matches!(self.state(), State::Ended(_))
        {
            watch.ended_at.call_once(|| stamp.time_ns);
        }
    }

    #[cold]
    #[inline(never)]
    fn record_claim(&self, endpoint: Option<&ReadyEndpoint>) {
        // transition_notice sets since_ns to the same stamp as the running
        // notification. The locked row still owns its original start descriptor.
        let State::Running { cpu } = *self.state() else {
            return;
        };
        endpoint
            .expect("claim attribution requires a recorder")
            .record_claim(&self.activity, cpu, self.since_ns);
    }

    fn claim_snapshot(&mut self) -> Arc<Activity> {
        self.managed_timer = false;
        self.view().clone()
    }

    fn view(&mut self) -> &Arc<Activity> {
        if self.pending_state.is_some() || self.pending_resume.is_some() {
            let state = self.pending_state.take();
            let resume = self.pending_resume.take();
            if let Some(snapshot) = Arc::get_mut(&mut self.activity) {
                if let Some(state) = state {
                    snapshot.state = state;
                }
                if let Some(resume) = resume {
                    snapshot.resume = resume;
                }
            } else {
                self.activity = Arc::new(Activity {
                    id: self.activity.id.clone(),
                    start: self.activity.start.clone(),
                    state: state.unwrap_or_else(|| self.activity.state.clone()),
                    resume: resume.unwrap_or_else(|| self.activity.resume.clone()),
                });
            }
        }
        &self.activity
    }
}

#[derive(Default)]
struct Reclamation {
    result: spin::Once<EndState>,
    ended_at: spin::Once<u64>,
}

impl iface_activity::ReclamationResult for Reclamation {
    fn terminal(&self) -> Option<EndState> {
        self.result.get().cloned()
    }

    fn ended_at_ns(&self) -> Option<u64> {
        self.ended_at.get().copied()
    }
}

#[derive(Clone, Copy)]
struct PolicyHint {
    generation: u64,
    priority: i32,
    cpu: Option<CpuId>,
}

struct Policy {
    watch: ScheduleWatch,
    dirty: bool,
    notified: bool,
}

#[derive(Default)]
pub struct ActivityState {
    pub(super) dispatch: Option<Arc<crate::CarrierDispatch>>,
    requests: Vec<crate::carrier::Request>,
    pub(super) ready_endpoint: Option<Arc<ReadyEndpoint>>,
    pub(super) fifo: bool,
    pub(super) executors:
        BTreeMap<ExecutorCategory, (ExecutorClass, alloc::sync::Arc<dyn EntryExecutor>)>,
    pub(super) bindings: BTreeMap<(ObjectId, u64), ExecutorCategory>,
    pub(super) records: Rows,
    // This index stays on the caller's shard, including across row transactions.
    pub(super) reply_receivers: BTreeMap<u128, ObjectId>,
    children: BTreeMap<ObjectId, Vec<ObjectId>>,
    parents: BTreeMap<ObjectId, ObjectId>,
    released: BTreeSet<ObjectId>,
    release_with_parent: BTreeMap<ObjectId, ObjectId>,
    release_children: BTreeMap<ObjectId, BTreeSet<ObjectId>>,
    pub(super) waiters: Waiters,
    pub(super) retired_source_waits: Vec<iface_event::SourceWait>,
    event_wait_count: usize,
    notification_backpressure_pauses: u64,
    max_pending_notifications: usize,
    pub(super) winners: BTreeMap<ObjectId, ObjectId>,
    pub(super) owner_priorities: BTreeMap<ObjectId, i32>,
    policy: Option<Policy>,
    hint_generation: u64,
    schedule_revision: u64,
    pub(super) ready_queue: Ready,
    ranked: Option<Ranked>,
    pub(super) changes: LinkedList<Change>,
    pub(super) emitting: bool,
    pub(super) terminals: Vec<(
        alloc::sync::Arc<dyn iface_activity::EntryExecutor>,
        alloc::sync::Arc<Activity>,
    )>,
}

impl ActivityState {
    pub fn with_wait_scheduling(mut self, enabled: bool) -> Self {
        self.fifo = !enabled;
        self
    }

    pub(super) fn select(
        &self,
        revision: &iface_object::ObjectVersion,
        accepts: impl Fn(&ExecutorClass) -> bool,
    ) -> Result<Option<ExecutorCategory>, ActivityError> {
        if let Some(category) = self.bindings.get(&(revision.id.clone(), revision.version)) {
            return Ok(Some(*category));
        }
        let mut matches = self
            .executors
            .values()
            .map(|(class, _)| class)
            .filter(|c| accepts(c));
        let Some(best) = matches.clone().max_by_key(|c| c.precedence) else {
            return Ok(None);
        };
        if matches.any(|c| c.precedence == best.precedence && c.category != best.category) {
            return Err(ActivityError::InvalidTransition);
        }
        Ok(Some(best.category))
    }
    pub(super) fn category(&self, id: &ObjectId) -> Option<ExecutorCategory> {
        self.records.get(id)?.category
    }
    pub(super) fn watch_schedule(
        &mut self,
        watch: Option<ScheduleWatch>,
    ) -> Result<(), ActivityError> {
        if self.fifo {
            return Ok(());
        }
        if let (Some(old), Some(new)) = (&self.policy, &watch)
            && old.watch.owner != new.owner
        {
            return Err(ActivityError::InvalidTransition);
        }
        self.schedule_revision = self.schedule_revision.wrapping_add(1);
        self.invalidate_order();
        self.next_hint_generation();
        self.policy = watch.map(|watch| Policy {
            watch,
            dirty: self.ready_queue.first(false).is_some() || !self.waiters.is_empty(),
            notified: false,
        });
        Ok(())
    }

    pub(super) fn needs_policy_notice(&self) -> bool {
        self.policy.as_ref().is_some_and(|p| p.dirty && !p.notified)
    }

    /// One sender owns the committed prefix while publishers may re-enter.
    pub(super) fn begin_notifications(&mut self) -> Option<LinkedList<Change>> {
        if self.emitting || self.changes.is_empty() {
            return None;
        }
        self.emitting = true;
        Some(core::mem::take(&mut self.changes))
    }

    pub(super) fn policy_notice(&mut self) -> Option<ScheduleWatch> {
        let policy = self.policy.as_mut()?;
        if !policy.dirty || policy.notified {
            return None;
        }
        policy.notified = true;
        Some(policy.watch.clone())
    }

    pub(super) fn retry_notice(&mut self, watch: &ScheduleWatch) {
        if let Some(p) = &mut self.policy
            && alloc::sync::Arc::ptr_eq(&watch.notify, &p.watch.notify)
        {
            p.notified = false;
            self.next_hint_generation();
            self.invalidate_order();
        }
    }

    pub(super) fn snapshot(&mut self, owner: &ObjectId) -> Result<ScheduleSnapshot, ActivityError> {
        let p = self
            .policy
            .as_mut()
            .filter(|p| &p.watch.owner == owner)
            .ok_or(ActivityError::Unknown)?;
        p.dirty = false;
        p.notified = false;
        let revision = self.schedule_revision;
        let ready = self
            .ready_queue
            .snapshot()
            .into_iter()
            .filter_map(|(_, _, id)| {
                let agent = &self.records[&id].activity.start.agent;
                (agent != owner).then(|| (id, agent.clone()))
            })
            .collect();
        Ok(ScheduleSnapshot {
            revision,
            ready,
            graph: self.graph(),
        })
    }

    // Replacing a policy batch invalidates omitted rows as well. Its ready
    // entries keep just the two scheduling fields and expire on transition.
    fn next_hint_generation(&mut self) -> u64 {
        self.hint_generation = self
            .hint_generation
            .checked_add(1)
            .expect("policy generation exhausted");
        self.hint_generation
    }

    pub(super) fn submit_hints(
        &mut self,
        owner: &ObjectId,
        revision: u64,
        hints: Vec<ScheduleHint>,
    ) -> Result<bool, ActivityError> {
        self.policy
            .as_ref()
            .filter(|p| &p.watch.owner == owner)
            .ok_or(ActivityError::Unknown)?;
        if revision != self.schedule_revision {
            return Ok(false);
        }
        if hints.iter().any(|h| {
            !self
                .records
                .get(&h.activity)
                .is_some_and(|e| matches!(e.state(), State::Ready))
        }) {
            return Err(ActivityError::InvalidTransition);
        }
        let generation = self.next_hint_generation();
        for h in hints {
            self.records
                .get_mut(&h.activity)
                .expect("validated ready row")
                .policy_hint = Some(PolicyHint {
                generation,
                priority: h.priority,
                cpu: h.cpu,
            });
        }
        self.invalidate_order();
        Ok(true)
    }
    pub(super) fn earliest_deadline(&self) -> Option<u64> {
        self.waiters.earliest_deadline()
    }
    pub(super) fn running_times(&self, id: &ObjectId) -> Option<(u64, u64)> {
        let entry = self.records.get(id)?;
        matches!(entry.state(), State::Running { .. })
            .then_some((entry.ready_since, entry.since_ns))
    }

    pub(super) fn activity_state(&self, id: &ObjectId) -> Result<&State, ActivityError> {
        self.records
            .get(id)
            .map(Entry::state)
            .ok_or(ActivityError::Unknown)
    }

    pub(super) fn shared(&mut self, id: &ObjectId) -> Result<Arc<Activity>, ActivityError> {
        self.records
            .get_mut(id)
            .map(|entry| entry.view().clone())
            .ok_or(ActivityError::Unknown)
    }

    pub(super) fn is_cancelled(&self, id: &ObjectId) -> bool {
        matches!(
            self.activity_state(id),
            Ok(State::Ended(EndState::Cancelled))
        )
    }

    pub(super) fn watch_reclamation(
        &mut self,
        id: &ObjectId,
    ) -> Result<iface_activity::ReclamationWatch, ActivityError> {
        let entry = self.records.get_mut(id).ok_or(ActivityError::Unknown)?;
        let ended = matches!(entry.state(), State::Ended(_)).then_some(entry.since_ns);
        let watch = entry.reclamation.get_or_insert_with(Default::default);
        if let Some(at) = ended {
            watch.ended_at.call_once(|| at);
        }
        Ok(iface_activity::ReclamationWatch {
            result: watch.clone(),
            attachment: entry.attachment.first().cloned(),
        })
    }

    pub(super) fn enter(
        &mut self,
        id: &ObjectId,
    ) -> Option<(Arc<dyn EntryExecutor>, Arc<Activity>, u64)> {
        let entry = self.records.get_mut(id)?;
        let State::Running { .. } = *entry.state() else {
            return None;
        };
        if entry.carriers != 0 || !matches!(entry.reply_exit, ReplyExit::None) {
            return None;
        }
        let executor = self.executors.get(&entry.category?)?.1.clone();
        if self.dispatch.is_some() {
            // Entering establishes that the executor can run a later step. The
            // claim mode sampled at that step's ready transition selects its owner.
            entry.executor_bound = true;
        }
        entry.carriers += 1;
        Some((executor, entry.view().clone(), entry.ready_since))
    }
    pub(super) fn finish_after_reply(&mut self, id: &ObjectId, caller: ObjectId) -> bool {
        let Some(entry) = self.records.get_mut(id) else {
            return false;
        };
        if entry.carriers != 1
            || !matches!(entry.state(), State::Running { .. })
            || !matches!(entry.reply_exit, ReplyExit::None)
        {
            return false;
        }
        entry.reply_exit = ReplyExit::Handoff(caller);
        true
    }

    pub(super) fn leave(&mut self, id: &ObjectId) -> (Option<ObjectId>, bool) {
        let entry = self.records.get_mut(id).unwrap();
        entry.carriers -= 1;
        let caller = if matches!(entry.reply_exit, ReplyExit::Handoff(_)) {
            let ReplyExit::Handoff(caller) =
                core::mem::replace(&mut entry.reply_exit, ReplyExit::Closing)
            else {
                unreachable!()
            };
            matches!(entry.state(), State::Running { .. }).then_some(caller)
        } else {
            None
        };
        let sweep = entry.in_released_tree
            && entry.carriers == 0
            && matches!(entry.state(), State::Ended(_));
        self.promote_ready(id);
        self.queue_terminal(id);
        self.request_carrier(id);
        (caller, sweep)
    }

    fn queue_terminal(&mut self, id: &ObjectId) {
        let entry = self.records.get_mut(id).expect("known terminal activity");
        if entry.carriers == 0
            && matches!(entry.state(), State::Ended(_))
            && let Some(category) = entry.category
            && let Some((_, executor)) = self.executors.get(&category)
        {
            self.terminals
                .push((executor.clone(), entry.view().clone()));
        }
    }

    pub(super) fn try_wake(
        &mut self,
        number: u128,
        slot: &mut Option<Box<Entry>>,
        cause: &ObjectId,
        program: &iface_object::WeakVersion,
        stamp: Stamp,
        pools: &crate::ready::Pools,
        handoff: &mut dyn FnMut(),
    ) -> bool {
        let Some(entry) = slot.as_ref() else {
            return false;
        };
        if self
            .owner_priorities
            .contains_key(&entry.activity.start.agent)
            || entry.activity.id.random != number
            || entry.activity.start.program != program.revision
        {
            return false;
        }
        let Some(target) = self.records.vacant_direct(number) else {
            return false;
        };
        pools.try_enqueue(stamp.cpu, entry.queued(), stamp.time_ns, !stamp.manual_claims, |enqueue| {
            program.try_with_pin(|pin| {
                let counter = slot.as_ref().unwrap().observer.as_ref().unwrap();
                let Some(notices) = count_notices::<2>(Some(counter.as_ref()), self.ready_endpoint.as_deref(), stamp.cpu) else {
                    return false;
                };
                let mut entry = slot.take().unwrap();
                entry.accept_wake(cause, stamp, pin);
                handoff();
                target.replace((number, entry));
                let position = enqueue();
                let row = target.as_mut().unwrap().1.as_mut();
                row.ready_position = Some(position);
                if let Some(ep) = &self.ready_endpoint {
                    let counter = row.observer.as_deref().unwrap();
                    if let Some(id) = notices[0] {
                        ep.counted_state(id, counter, &row.activity, None, &State::Created, stamp, stamp.time_ns);
                    }
                    row.ready_since = ep.record(|| &row.activity).unwrap_or(stamp.time_ns);
                    if let Some(id) = notices[1] {
                        ep.counted_state(id, counter, &row.activity, Some(&State::Created), &State::Ready, stamp, stamp.time_ns);
                    }
                }
                true
            })
        })
    }

    pub(super) fn create(
        &mut self,
        mut entry: Entry,
        stamp: Stamp,
    ) -> Result<ObjectId, ActivityError> {
        let start = &entry.activity.start;
        let id = entry.activity.id.clone();
        if self.records.get(&id).is_some() {
            return Err(ActivityError::Exhausted);
        }
        entry.category = self.select(&start.program, |class| (class.continuation)(start))?;
        if let Some(parent) = &start.parent {
            let parent_row = self.records.get_mut(parent).ok_or(ActivityError::Unknown)?;
            if matches!(parent_row.state(), State::Ended(_)) {
                return Err(ActivityError::InvalidTransition);
            }
            parent_row.coordinated_release = true;
            entry.in_released_tree = parent_row.in_released_tree;
            self.children
                .entry(parent.clone())
                .or_default()
                .push(id.clone());
            self.parents.insert(id.clone(), parent.clone());
        }
        entry.since_ns = stamp.time_ns;
        let endpoint = self.ready_endpoint.as_deref();
        if let Some([notice]) = count_notices(entry.observer.as_deref(), endpoint, stamp.cpu) {
            if let (Some(id), Some(ep), Some(counter)) =
                (notice, endpoint, entry.observer.as_deref())
            {
                ep.counted_state(
                    id,
                    counter,
                    &entry.activity,
                    None,
                    &State::Created,
                    stamp,
                    stamp.time_ns,
                );
            }
        } else {
            // Most activities are unobserved, so defer cloning event identity until needed.
            let identity = entry
                .identity
                .get_or_insert_with(|| Identity::new(&entry.activity));
            entry.pending_notifications += 1;
            self.max_pending_notifications = self
                .max_pending_notifications
                .max(entry.pending_notifications);
            self.changes.push_back(Change::new(
                identity,
                &State::Created,
                None,
                stamp,
                stamp.time_ns,
            ));
        }
        self.records.insert(&id, entry);
        self.enqueue(&id, stamp);
        Ok(id)
    }

    fn change(&mut self, id: &ObjectId, state: State, stamp: Stamp) {
        let key = self.records.key(id).expect("known activity");
        self.change_row(key, state, stamp);
    }

    fn change_row(&mut self, key: rows::RowKey, state: State, stamp: Stamp) {
        let entry = self.records.at_mut(key).expect("known activity");
        let from = entry.replace_state(state);
        if let Some(p) = &self.ready_queue.pools {
            if let State::Running { cpu } = &from {
                p.running(*cpu, false);
            }
            if let State::Running { cpu } = entry.state() {
                p.running(*cpu, true);
            }
        }
        if matches!(from, State::Ready) {
            entry.ready_position = None;
            entry.pending_ticket = None;
            entry.leave_rank(&mut self.ranked);
        }
        if matches!(entry.state(), State::Ready) {
            entry.manual_ready = stamp.manual_claims;
            // A carrier cannot claim this row until the Ready transition commits.
            // Take its timing endpoint here, independently of ordered event delivery.
            entry.ready_since = self
                .ready_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.record(|| entry.view().as_ref()))
                .unwrap_or(stamp.time_ns);
        }
        if matches!(from, State::Waiting(WaitCondition::BorrowReleased { .. })) {
            entry.borrow_watch = None;
        }
        if let State::Waiting(WaitCondition::EventSources(wait)) = &from {
            self.retired_source_waits.push(wait.clone());
        }
        let affects_graph = |s: &State| matches!(s, State::Ready | State::Waiting(_));
        if affects_graph(&from) || affects_graph(entry.state()) {
            entry.invalidate_hint(&mut self.policy, &mut self.schedule_revision);
        }
        entry.transition_notice(
            from,
            stamp,
            self.ready_endpoint.as_deref(),
            &mut self.max_pending_notifications,
            &mut self.changes,
        );
        if matches!(entry.state(), State::Ended(_)) {
            let id = entry.activity.id.clone();
            self.queue_terminal(&id);
        } else if agent_base::timing::claim_attribution_enabled() {
            entry.record_claim(self.ready_endpoint.as_deref());
        }
    }

    fn enqueue(&mut self, id: &ObjectId, stamp: Stamp) {
        self.change(id, State::Ready, stamp);
        let automatic = self.available(id, true);
        let entry = self.records.get_mut(id).expect("ready activity");
        let home = match entry.reply_cpu.take() {
            Some(caller) => entry.affinity.unwrap_or(caller),
            None => stamp.cpu,
        };
        let order = entry.lane_order(self.fifo, &self.owner_priorities);
        let (lane, ticket) =
            self.ready_queue.push(home, entry.queued(), stamp.time_ns, automatic, order);
        entry.ready_position = Some((lane, ticket));
        entry.pending_ticket = (!automatic).then_some((lane, ticket));
        if self.ranked.is_some() {
            let rank = self.rank(id, ticket);
            let key = self.records.key(id).expect("queued activity");
            let entry = self.records.at_mut(key).unwrap();
            entry.rank = Some(rank);
            self.ranked
                .as_mut()
                .unwrap()
                .insert(rank, entry.ranked_row(lane, key), automatic);
        }
        self.request_carrier(id);
    }

    pub(super) fn ready(&mut self, id: &ObjectId, stamp: Stamp) -> Result<(), ActivityError> {
        match self.activity_state(id)? {
            State::Ready => Ok(()), // Retrying a ready record preserves its queue position.
            State::Created | State::Running { .. } => {
                self.enqueue(id, stamp);
                Ok(())
            }
            State::Waiting(_) | State::Ended(_) => Err(ActivityError::InvalidTransition),
        }
    }

    pub(super) fn yield_ready(
        &mut self,
        id: &ObjectId,
        resume: ResumeState,
        stamp: Stamp,
    ) -> Result<(), ActivityError> {
        let entry = self.records.get_mut(id).ok_or(ActivityError::Unknown)?;
        if !matches!(entry.state(), State::Running { .. }) {
            return Err(ActivityError::InvalidTransition);
        }
        entry.set_resume(resume);
        self.enqueue(id, stamp);
        Ok(())
    }

    pub(super) fn set_owner_priority(&mut self, owner: &ObjectId, priority: Option<i32>) {
        if let Some(value) = priority {
            self.owner_priorities.insert(owner.clone(), value);
        } else {
            self.owner_priorities.remove(owner);
        }
        // An owner policy change can update existing tickets once. Future tickets
        // use this shard's policy without consulting the coordinator.
        for entry in self
            .records
            .values()
            .filter(|e| &e.activity.start.agent == owner)
        {
            if let Some((lane, ticket)) = entry.ready_position {
                self.ready_queue.set_order(
                    lane,
                    ticket,
                    entry.queued(),
                    entry.lane_order(self.fifo, &self.owner_priorities),
                );
            }
        }
        self.invalidate_order();
    }

    pub(super) fn hint(&mut self, hint: ScheduleHint) -> Result<(), ActivityError> {
        if matches!(self.activity_state(&hint.activity)?, State::Ended(_)) {
            return Err(ActivityError::InvalidTransition);
        }
        let id = hint.activity.clone();
        let entry = self.records.get_mut(&id).unwrap();
        let changed = entry.affinity != hint.cpu;
        entry.affinity = hint.cpu;
        entry.explicit_priority =
            (hint.cpu.is_some() || hint.priority != 0).then_some(hint.priority);
        if let Some((lane, ticket)) = entry.ready_position {
            self.ready_queue.set_order(
                lane,
                ticket,
                entry.queued(),
                entry.lane_order(self.fifo, &self.owner_priorities),
            );
        }
        if changed {
            self.request_carrier(&id);
        }
        self.invalidate_order();
        Ok(())
    }

    pub(super) fn hint_wait_chain(
        &mut self,
        path: &[ObjectId],
        priority: i32,
    ) -> Result<bool, ActivityError> {
        let Some(leaf) = path.last() else {
            return Ok(false);
        };
        if !self
            .records
            .get(leaf)
            .is_some_and(|entry| matches!(entry.state(), State::Ready))
        {
            return Ok(false);
        }
        for edge in path.windows(2) {
            let Some(entry) = self.records.get(&edge[0]) else {
                return Ok(false);
            };
            if entry.group.is_some()
                || !matches!(entry.state(), State::Waiting(WaitCondition::Activity(id)) if id == &edge[1])
            {
                return Ok(false);
            }
        }
        // Each newly unblocked predecessor retains the policy's priority until
        // it finishes. The normal ready index still arbitrates between chains.
        for activity in path {
            let cpu = self.records[activity].affinity;
            self.hint(ScheduleHint {
                activity: activity.clone(),
                priority,
                cpu,
            })?;
        }
        Ok(true)
    }

    pub(super) fn bind_executor(&mut self, id: &ObjectId) -> bool {
        if let Some(entry) = self.records.get_mut(id)
            && !entry.executor_bound
        {
            entry.executor_bound = true;
            agent_base::record_executor_binding(id.random);
            self.promote_ready(id);
            return true;
        }
        false
    }

    fn promote_ready(&mut self, id: &ObjectId) {
        let Some(entry) = self.records.get(id) else {
            return;
        };
        let Some((lane, ticket)) = entry.pending_ticket else {
            return;
        };
        if !self.eligible(entry, true) {
            return;
        }
        let rank = entry.rank;
        self.ready_queue
            .promote(lane, ticket, self.records[id].queued());
        if let Some(order) = &mut self.ranked {
            order.promote(
                rank.expect("ranked Ready row"),
                entry.ranked_row(lane, self.records.key(id).unwrap()),
            );
        }
        self.records.get_mut(id).unwrap().pending_ticket = None;
    }

    pub(super) fn enable_category(&mut self, category: ExecutorCategory) {
        let enabled: Vec<_> = self
            .records
            .values()
            .filter(|e| e.pending_ticket.is_some() && e.executor_bound && e.category == Some(category))
            .map(|e| e.activity.id.clone())
            .collect();
        for id in enabled {
            self.promote_ready(&id);
            self.request_carrier(&id);
        }
    }

    pub(super) fn request_carrier(&mut self, id: &ObjectId) {
        if let Some(affinity) = self.carrier_affinity(id) {
            if let Some(entry) = self.records.get_mut(id) {
                entry.backpressure_paused = false;
            }
            let home = self.records.get(id).and_then(|entry| entry.ready_position.map(|(lane, _)| lane as CpuId));
            self.requests.push(crate::carrier::Request { affinity, home });
        } else if let Some(entry) = self.records.get_mut(id)
            && entry.carriers == 0
            && matches!(entry.state(), State::Ready)
            && !entry.manual_ready
            && (entry.managed_timer
                || (entry.executor_bound && entry.category.is_some_and(|c| self.executors.contains_key(&c))))
            && entry.pending_notifications
                > NOTIFICATION_BACKLOG_LIMIT - DISPATCH_NOTIFICATION_RESERVE
            && !entry.backpressure_paused
        {
            entry.backpressure_paused = true;
            self.notification_backpressure_pauses += 1;
        }
    }

    pub(super) fn carrier_affinity(&self, id: &ObjectId) -> Option<Option<CpuId>> {
        self.dispatch.as_ref()?;
        let entry = self.records.get(id)?;
        (entry.carriers == 0
            && matches!(entry.state(), State::Ready)
            && entry.pending_notifications
                <= NOTIFICATION_BACKLOG_LIMIT - DISPATCH_NOTIFICATION_RESERVE
            && self.automatic(entry))
        .then_some(entry.affinity)
    }
    pub(super) fn has_deferred_work(&self) -> bool {
        !(self.terminals.is_empty()
            && self.changes.is_empty()
            && self.requests.is_empty()
            && self.retired_source_waits.is_empty())
    }

    pub(super) fn take_requests(&mut self) -> Option<crate::carrier::Requests> {
        if self.requests.is_empty() {
            return None;
        }
        Some((
            self.dispatch.as_ref()?.clone(),
            core::mem::take(&mut self.requests),
        ))
    }

    pub(super) fn notification_sender_request(&self) -> Option<crate::carrier::Requests> {
        self.dispatch
            .as_ref()
            .map(|dispatch| (dispatch.clone(), vec![crate::carrier::Request { affinity: None, home: None }]))
    }
    pub(super) fn available(&self, id: &ObjectId, executor_only: bool) -> bool {
        self.records
            .get(id)
            .is_some_and(|entry| self.eligible(entry, executor_only))
    }

    fn eligible(&self, entry: &Entry, executor_only: bool) -> bool {
        entry.carriers == 0
            && entry.pending_notifications
                <= NOTIFICATION_BACKLOG_LIMIT - DISPATCH_NOTIFICATION_RESERVE
            && (!executor_only || self.automatic(entry))
    }

    pub(super) fn available_on(&self, key: rows::RowKey, cpu: CpuId, executor_only: bool) -> bool {
        self.records.at(key).is_some_and(|entry| {
            entry.affinity.is_none_or(|target| target == cpu) && self.eligible(entry, executor_only)
        })
    }

    pub(super) fn available_row(&self, key: rows::RowKey, executor_only: bool) -> bool {
        self.records
            .at(key)
            .is_some_and(|entry| self.eligible(entry, executor_only))
    }

    pub(super) fn notification_sent(&mut self, id: &ObjectId) {
        let Some(entry) = self.records.get_mut(id) else {
            return;
        };
        entry.pending_notifications = entry.pending_notifications.saturating_sub(1);
        let enabled = entry.pending_ticket.is_some()
            && entry.pending_notifications
                == NOTIFICATION_BACKLOG_LIMIT - DISPATCH_NOTIFICATION_RESERVE;
        if entry.backpressure_paused
            && entry.pending_notifications < NOTIFICATION_RESUME_BELOW
            && matches!(entry.state(), State::Ready)
        {
            entry.backpressure_paused = false;
            self.promote_ready(id);
            self.request_carrier(id);
        } else if enabled {
            self.promote_ready(id);
        }
    }

    fn automatic(&self, entry: &Entry) -> bool {
        !entry.manual_ready
            && (entry.managed_timer
                || (entry.executor_bound && entry.category.is_some_and(|c| self.executors.contains_key(&c))))
    }

    pub(super) fn ranked_head(
        &self,
        cpu: CpuId,
        automatic: bool,
        now: u64,
    ) -> Option<(usize, u64, rows::RowKey)> {
        self.ranked.as_ref()?.best(cpu, automatic, |row| {
            self.ready_queue.can_claim(cpu, now, row)
        })
    }

    pub(super) fn automatic_search_complete(&self) -> bool {
        self.ranked.is_some() || self.ready_queue.first(true).is_none()
    }

    pub(super) fn next(
        &mut self,
        cpu: CpuId,
        stamp: Stamp,
        executor_only: bool,
    ) -> Option<Arc<Activity>> {
        let (lane, ticket, key, changed) = if self.simple_order() {
            let mut below = None;
            loop {
                let (selection, lane, id, changed) =
                    self.ready_queue.select(cpu, stamp.time_ns, executor_only, below)?;
                let key = self.records.number_key(id)?;
                if self.available_row(key, executor_only) {
                    let (_, core::cmp::Reverse(ticket)) = selection;
                    break (lane, ticket, key, changed);
                }
                below = Some(selection);
            }
        } else {
            self.prepare_order();
            let (lane, ticket, key) = self.ranked.as_ref()?.best(cpu, executor_only, |row| {
                self.ready_queue.can_claim(cpu, stamp.time_ns, row) && self.available_row(row.key, executor_only)
            })?;
            (lane, ticket, key, false)
        };
        let number = self.ready_queue.take(lane, ticket)?;
        debug_assert_eq!(number, key.number);
        if changed {
            if let Some(p) = &self.ready_queue.pools {
                p.record_choice(cpu, true);
            } else {
                self.ready_queue.changed += 1;
            }
        }
        Some(self.claim_row(key, cpu, stamp))
    }

    pub(super) fn simple_order(&self) -> bool {
        self.policy.is_none()
    }

    pub(super) fn invalidate_order(&mut self) {
        self.ranked = None;
    }

    fn rank(&self, id: &ObjectId, ticket: u64) -> Rank {
        let entry = &self.records[id];
        let policy = entry
            .policy_hint
            .filter(|h| h.generation == self.hint_generation);
        let priority = entry
            .explicit_priority
            .or_else(|| policy.map(|h| h.priority))
            .or_else(|| {
                self.owner_priorities
                    .get(&entry.activity.start.agent)
                    .copied()
            })
            .unwrap_or(0);
        Rank {
            required: entry.affinity,
            preferred: if self.fifo {
                None
            } else {
                policy.and_then(|h| h.cpu)
            },
            priority: if self.fifo {
                Default::default()
            } else {
                (priority, 0, 0)
            },
            ticket,
        }
    }

    fn prepare_order(&mut self) {
        if self.ranked.is_some() {
            return;
        }
        let mut order = Ranked::default();
        for (lane, ticket, id) in self.ready_queue.snapshot() {
            let rank = self.rank(&id, ticket);
            let key = self.records.key(&id).expect("queued activity");
            let entry = self.records.at_mut(key).unwrap();
            entry.rank = Some(rank);
            order.insert(
                rank,
                entry.ranked_row(lane, key),
                entry.pending_ticket.is_none(),
            );
        }
        self.ranked = Some(order);
    }

    pub(super) fn claim_ready(&mut self, id: &ObjectId, cpu: CpuId, stamp: Stamp) -> Arc<Activity> {
        let key = self.records.key(id).expect("ready activity");
        self.claim_row(key, cpu, stamp)
    }

    // The coordinator owns rank and notification order. A partitioned
    // dispatcher lends the selected row directly while both locks are held.
    pub(super) fn claim_ranked_entry(
        &mut self,
        entry: &mut Entry,
        lane: usize,
        ticket: u64,
        number: u128,
        cpu: CpuId,
        executor_only: bool,
        stamp: Stamp,
    ) -> Option<Arc<Activity>> {
        if !self.eligible(entry, executor_only) {
            return None;
        }
        let actual = self
            .ready_queue
            .take(lane, ticket)
            .expect("ranked ready ticket");
        debug_assert_eq!(actual, number);
        let from = entry.replace_state(State::Running { cpu });
        if let Some(p) = &self.ready_queue.pools {
            p.running(cpu, true);
        }
        debug_assert!(matches!(from, State::Ready));
        entry.ready_position = None;
        entry.pending_ticket = None;
        entry.leave_rank(&mut self.ranked);
        entry.invalidate_hint(&mut self.policy, &mut self.schedule_revision);
        entry.transition_notice(
            from,
            stamp,
            self.ready_endpoint.as_deref(),
            &mut self.max_pending_notifications,
            &mut self.changes,
        );
        if agent_base::timing::claim_attribution_enabled() {
            entry.record_claim(self.ready_endpoint.as_deref());
        }
        Some(entry.claim_snapshot())
    }

    pub(super) fn claim_row(
        &mut self,
        key: rows::RowKey,
        cpu: CpuId,
        stamp: Stamp,
    ) -> Arc<Activity> {
        self.change_row(key, State::Running { cpu }, stamp);
        let entry = self.records.at_mut(key).expect("claimed activity");
        entry.claim_snapshot()
    }

    pub(super) fn end_independent(
        &mut self,
        id: &ObjectId,
        result: EndState,
        stamp: Stamp,
    ) -> bool {
        self.change(id, State::Ended(result), stamp);
        let entry = &self.records[id];
        entry.has_deferred_children || (entry.in_released_tree && entry.carriers == 0)
    }

    pub(super) fn independent_finish(&self, id: &ObjectId) -> bool {
        self.records
            .get(id)
            .is_some_and(|e| !e.used_group && matches!(e.state(), State::Running { .. }))
    }

    pub(super) fn wait(
        &mut self,
        id: &ObjectId,
        resume: ResumeState,
        on: WaitCondition,
        stamp: Stamp,
        borrow_watch: Option<iface_object::BorrowWatch>,
    ) -> Result<(), ActivityError> {
        let State::Running { cpu } = *self.activity_state(id)? else {
            return Err(ActivityError::InvalidTransition);
        };
        let satisfied = match &on {
            WaitCondition::Activity(target) => {
                match self.records.get(target) {
                    // Reclaimed records are terminal by definition. A waiter
                    // registered after reclamation must not sleep forever.
                    None => true,
                    Some(activity) => {
                        if self.reaches(target, id) {
                            return Err(ActivityError::DependencyCycle);
                        }
                        matches!(activity.state(), State::Ended(_))
                    }
                }
            }
            WaitCondition::BorrowReleased { .. }
                if borrow_watch.as_ref().is_some_and(|w| w.released()) =>
            {
                true
            }
            WaitCondition::BorrowReleased { holder, .. } => {
                self.activity_state(holder)?;
                if self.reaches(holder, id) {
                    return Err(ActivityError::DependencyCycle);
                }
                false
            }
            WaitCondition::Timer { deadline_ns } => *deadline_ns <= stamp.time_ns,
            _ => false,
        };
        // Transfer the continuation after validating dependencies and state. Wait records own their data.
        self.winners.remove(id);
        let entry = self.records.get_mut(id).expect("running waiter");
        entry.reply_cpu = matches!(&on, WaitCondition::InterfaceReply(_)).then_some(cpu);
        // A caller can drive a continuation manually. Only an executor which
        // handed off a timer opts that resumption into autonomous carrier dispatch.
        entry.managed_timer = entry.carriers != 0 && matches!(on, WaitCondition::Timer { .. });
        entry.set_resume(resume);
        let deadline = self.waiters.deadline(&on);
        if satisfied || deadline.is_some_and(|at| at <= stamp.time_ns) {
            self.enqueue(id, stamp);
        } else {
            self.records
                .get_mut(id)
                .expect("running waiter")
                .borrow_watch = borrow_watch;
            if matches!(&on, WaitCondition::Event { .. }) {
                self.event_wait_count += 1;
            }
            self.waiters.add(&on, id.clone());
            self.change(id, State::Waiting(on), stamp);
        }
        Ok(())
    }

    pub(super) fn local_wait(&self, id: &ObjectId) -> bool {
        self.records.get(id).is_some_and(|entry| !entry.used_group)
    }
    pub(super) fn release_external(
        &mut self,
        id: &ObjectId,
        on: &WaitCondition,
        stamp: Stamp,
    ) -> bool {
        if self
            .activity_state(id)
            .is_ok_and(|state| matches!(state, State::Waiting(key) if key == on))
        {
            self.enqueue(id, stamp);
            true
        } else {
            false
        }
    }
    pub(super) fn wait_rows(&self, id: &ObjectId, targets: &[ObjectId]) -> Mask {
        if !targets.is_empty() && self.waiters.has_incoming(id) {
            ALL
        } else {
            targets
                .iter()
                .fold(rows::bit(id), |mask, target| mask | rows::bit(target))
        }
    }

    pub(super) fn finish_rows(&self, id: &ObjectId) -> Mask {
        self.waiters
            .for_key(&WaitCondition::Activity(id.clone()), |ids| {
                ids.into_iter()
                    .flat_map(|ids| ids.iter())
                    .fold(rows::bit(id), |mask, waiter| mask | rows::bit(waiter))
            })
    }

    pub(super) fn signal_rows(&self, on: &WaitCondition) -> Mask {
        if matches!(on, WaitCondition::Timer { .. }) {
            return if self.waiters.partitions.is_some() || self.earliest_deadline().is_some() {
                ALL
            } else {
                0
            };
        }
        let target = match on {
            WaitCondition::Activity(id) => rows::bit(id),
            WaitCondition::EventSources(wait) => rows::bit(&wait.activity),
            _ => 0,
        };
        self.waiters.for_key(on, |ids| {
            ids.into_iter()
                .flat_map(|ids| ids.iter())
                .fold(target, |mask, id| mask | rows::bit(id))
        })
    }

    pub(super) fn has_event_waiters(&self) -> bool {
        self.event_wait_count != 0
    }

    fn reaches(&self, start: &ObjectId, target: &ObjectId) -> bool {
        if start == target {
            return true;
        }
        // A new outgoing edge can close a cycle only if the waiter already has an incoming edge.
        if !self.waiters.has_incoming(target) {
            return false;
        }
        let mut stack = vec![start];
        let mut seen = BTreeSet::new();
        while let Some(at) = stack.pop() {
            if at == target {
                return true;
            }
            if !seen.insert(at) {
                continue;
            }
            if let Some(members) = &self.records[at].group {
                stack.extend(members);
            } else if let State::Waiting(
                WaitCondition::Activity(next) | WaitCondition::BorrowReleased { holder: next, .. },
            ) = self.records[at].state()
            {
                stack.push(next);
            }
        }
        false
    }

    pub(super) fn wait_any(
        &mut self,
        id: &ObjectId,
        resume: ResumeState,
        members: &[ObjectId],
        stamp: Stamp,
    ) -> Result<(), ActivityError> {
        let first = members.first().ok_or(ActivityError::InvalidTransition)?;
        if !matches!(self.activity_state(id)?, State::Running { .. }) {
            return Err(ActivityError::InvalidTransition);
        }
        let mut winner = None;
        for member in members {
            if matches!(self.activity_state(member)?, State::Ended(_)) && winner.is_none() {
                winner = Some(member.clone());
            }
        }
        if winner.is_none() && members.iter().any(|m| self.reaches(m, id)) {
            return Err(ActivityError::DependencyCycle);
        }
        let entry = self.records.get_mut(id).unwrap();
        entry.used_group = true;
        entry.set_resume(resume);
        self.winners.remove(id);
        if let Some(member) = winner {
            self.winners.insert(id.clone(), member);
            self.enqueue(id, stamp);
        } else {
            for member in members {
                self.waiters
                    .add(&WaitCondition::Activity(member.clone()), id.clone());
            }
            self.records.get_mut(id).unwrap().group = Some(members.to_vec());
            self.change(
                id,
                State::Waiting(WaitCondition::Activity(first.clone())),
                stamp,
            );
        }
        Ok(())
    }

    fn unindex(&mut self, id: &ObjectId, on: &WaitCondition) {
        if self.waiters.unlink(on, id) && matches!(on, WaitCondition::Event { .. }) {
            self.event_wait_count -= 1;
        }
    }

    fn unindex_group(&mut self, id: &ObjectId) {
        if let Some(members) = self.records.get_mut(id).unwrap().group.take() {
            for member in members {
                self.unindex(id, &WaitCondition::Activity(member));
            }
        }
    }

    pub(super) fn interrupt_wait(
        &mut self,
        id: &ObjectId,
        expected: &WaitCondition,
        stamp: Stamp,
    ) -> bool {
        if !self
            .waiters
            .for_key(expected, |ids| ids.is_some_and(|set| set.contains(id)))
        {
            return false;
        }
        self.unindex_group(id);
        self.unindex(id, expected);
        self.enqueue(id, stamp);
        true
    }

    fn release_waiters_for_condition(
        &mut self,
        condition: &WaitCondition,
        stamp: Stamp,
    ) -> Vec<ObjectId> {
        self.release_waiters(condition, stamp, false)
    }

    fn release_waiters(
        &mut self,
        condition: &WaitCondition,
        stamp: Stamp,
        verify_lease: bool,
    ) -> Vec<ObjectId> {
        let Some(waiters) = self.waiters.take(condition) else {
            return Vec::new();
        };
        if matches!(condition, WaitCondition::Event { .. }) {
            self.event_wait_count -= waiters.len();
        }
        let mut ready = Vec::new();
        for id in waiters.into_ids() {
            if verify_lease
                && self.records[&id]
                    .borrow_watch
                    .as_ref()
                    .is_some_and(|w| !w.released())
            {
                // A notification from an earlier acquisition must not consume a newer wait.
                self.waiters.add(condition, id);
                continue;
            }
            if self.records[&id].group.is_some()
                && let WaitCondition::Activity(member) = condition
            {
                // A deadline attached to a single-target wait does not end a group member.
                if !matches!(self.records[member].state(), State::Ended(_)) {
                    self.waiters.add(condition, id);
                    continue;
                }
                self.unindex_group(&id);
                self.winners.insert(id.clone(), member.clone());
            }
            self.enqueue(&id, stamp);
            ready.push(id);
        }
        ready
    }

    pub(super) fn signal_subscriptions(&mut self, subscriptions: &[ObjectId], stamp: Stamp) {
        if !self.waiters.is_empty() {
            for subscription in subscriptions {
                self.release_waiters_for_condition(
                    &WaitCondition::Event {
                        subscription: subscription.clone(),
                    },
                    stamp,
                );
            }
        }
    }

    pub(super) fn signal(&mut self, condition: &WaitCondition, stamp: Stamp) -> Vec<ObjectId> {
        match condition {
            WaitCondition::BorrowReleased { .. } => self.release_waiters(condition, stamp, true),
            WaitCondition::Activity(target)
                if !self
                    .activity_state(target)
                    .is_ok_and(|state| matches!(state, State::Ended(_))) =>
            {
                Vec::new()
            }
            WaitCondition::Timer { deadline_ns } => {
                // Release every registration due by this tick. Later deadlines remain pending.
                let through = (*deadline_ns).min(stamp.time_ns);
                let due = self.waiters.due(through);
                due.iter()
                    .flat_map(|on| self.release_waiters_for_condition(on, stamp))
                    .collect()
            }
            _ => self.release_waiters_for_condition(condition, stamp),
        }
    }

    pub(super) fn finish(
        &mut self,
        id: &ObjectId,
        result: EndState,
        stamp: Stamp,
    ) -> Result<(), ActivityError> {
        let state = self.activity_state(id)?;
        if let State::Ended(already) = state {
            return if *already == result {
                Ok(())
            } else {
                Err(ActivityError::InvalidTransition)
            };
        }
        if result == EndState::Cancelled {
            return self.cancel(id, stamp);
        }
        if !matches!(state, State::Running { .. }) {
            return Err(ActivityError::InvalidTransition);
        }
        self.winners.remove(id);
        self.change(id, State::Ended(result), stamp);
        self.release_waiters_for_condition(&WaitCondition::Activity(id.clone()), stamp);
        Ok(())
    }

    pub(super) fn cancel(&mut self, root: &ObjectId, stamp: Stamp) -> Result<(), ActivityError> {
        self.activity_state(root)?;
        let mut stack = vec![root.clone()];
        let mut cancelled = BTreeMap::new();
        while let Some(id) = stack.pop() {
            if let Some(children) = self.children.get(&id) {
                stack.extend(children.iter().cloned());
            }
            match self.records[&id].state() {
                State::Ended(_) => continue, // An ended node may still have active descendants.
                State::Waiting(on) => {
                    let on = on.clone();
                    self.unindex(&id, &on);
                    self.unindex_group(&id);
                }
                _ => {}
            }
            self.winners.remove(&id);
            self.change(&id, State::Ended(EndState::Cancelled), stamp);
            cancelled.insert(id.random, id);
        }
        // Cancel the entire subtree before waking external waiters so its members cannot become ready mid-cancellation.
        self.ready_queue.retain(|id| !cancelled.contains_key(id));
        for id in cancelled.into_values() {
            self.release_waiters_for_condition(&WaitCondition::Activity(id), stamp);
        }
        Ok(())
    }

    pub(super) fn release(
        &mut self,
        id: &ObjectId,
        when: iface_activity::ReleaseWhen,
    ) -> Result<(), ActivityError> {
        let entry = self.records.get_mut(id).ok_or(ActivityError::Unknown)?;
        entry.coordinated_release = true;
        let parent = entry.activity.start.parent.clone();
        match when {
            iface_activity::ReleaseWhen::Now => {
                self.unindex_release_with_parent(id);
                self.mark_released(id.clone());
            }
            iface_activity::ReleaseWhen::WithParent => {
                let parent = parent.as_ref().ok_or(ActivityError::InvalidTransition)?;
                if self
                    .records
                    .get(parent)
                    .is_some_and(|parent| matches!(parent.state(), State::Ended(_)))
                {
                    self.unindex_release_with_parent(id);
                    self.mark_released(id.clone());
                } else if !self.released.contains(id) {
                    self.unindex_release_with_parent(id);
                    if let Some(row) = self.records.get_mut(parent) {
                        row.has_deferred_children = true;
                    }
                    self.release_with_parent.insert(id.clone(), parent.clone());
                    self.release_children
                        .entry(parent.clone())
                        .or_default()
                        .insert(id.clone());
                }
            }
        }
        Ok(())
    }

    fn mark_released(&mut self, root: ObjectId) {
        if !self.released.insert(root.clone()) {
            return;
        }
        // The transaction owns every row in this subtree. A concurrent exit
        // either observes its mark or is already visible to the registering sweep.
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            let Some(row) = self.records.get_mut(&id) else {
                continue;
            };
            if !row.in_released_tree {
                row.in_released_tree = true;
                if let Some(children) = self.children.get(&id) {
                    pending.extend(children.iter().cloned());
                }
            }
        }
    }

    fn unindex_release_with_parent(&mut self, id: &ObjectId) {
        let Some(parent) = self.release_with_parent.remove(id) else {
            return;
        };
        let remove_parent = self
            .release_children
            .get_mut(&parent)
            .is_some_and(|children| {
                children.remove(id);
                children.is_empty()
            });
        if remove_parent {
            self.release_children.remove(&parent);
        }
    }

    pub(super) fn notification_backpressure(&self) -> iface_activity::NotificationBackpressure {
        iface_activity::NotificationBackpressure {
            pause_count: self.notification_backpressure_pauses,
            max_pending: self.max_pending_notifications,
        }
    }

    pub(super) fn owner_idle(&self, owner: &ObjectId, shards: core::ops::Range<usize>) -> bool {
        shards
            .flat_map(|i| self.records.possible_owner_rows(i, owner.random))
            .all(|row| {
                row.owner_number != owner.random
                    || row.activity.start.agent.kind != owner.kind
                    || matches!(row.state(), State::Ended(_))
            })
    }

    pub(super) fn activity_usage(&self) -> iface_activity::ActivityUsage {
        iface_activity::ActivityUsage {
            records: self.records.len(),
            children: self.children.values().map(Vec::len).sum(),
            entries: self
                .records
                .values()
                .map(|entry| {
                    let activity = Activity {
                        id: entry.activity.id.clone(),
                        start: entry.activity.start.clone(),
                        state: entry.state().clone(),
                        resume: entry
                            .pending_resume
                            .as_ref()
                            .unwrap_or(&entry.activity.resume)
                            .clone(),
                    };
                    let id = &activity.id;
                    iface_activity::ActivityRecordUsage {
                        category: entry.category,
                        release_requested: self.released.contains(id),
                        waiting_for_parent: self.release_with_parent.contains_key(id),
                        active_carriers: entry.carriers,
                        child_records: self.children.get(id).map_or(0, Vec::len),
                        activity,
                    }
                })
                .collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn has_child(&self, parent: &ObjectId, child: &ObjectId) -> bool {
        self.children
            .get(parent)
            .is_some_and(|children| children.contains(child))
    }

    #[cfg(test)]
    pub(super) fn child_link_count(&self) -> usize {
        self.children.values().map(Vec::len).sum()
    }

    fn release_tree(&self, root: &ObjectId) -> Result<(Vec<ObjectId>, bool, bool), ActivityError> {
        let mut stack = vec![root.clone()];
        let mut seen = BTreeSet::new();
        let mut tree = Vec::new();
        let mut all_terminal = true;
        let mut has_carrier = false;
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let entry = self.records.get(&id).ok_or(ActivityError::Unknown)?;
            all_terminal &= matches!(entry.state(), State::Ended(_));
            has_carrier |= entry.carriers != 0;
            tree.push(id.clone());
            if let Some(children) = self.children.get(&id) {
                stack.extend(children.iter().cloned());
            }
        }
        Ok((tree, all_terminal, has_carrier))
    }

    fn remove_released_tree(
        &mut self,
        tree: &[ObjectId],
    ) -> Vec<iface_activity::ActivityAttachment> {
        let members: BTreeSet<_> = tree.iter().cloned().collect();
        let mut attachments = Vec::new();
        for id in tree {
            self.unindex_release_with_parent(id);
            if let Some(children) = self.release_children.remove(id) {
                for child in children {
                    self.release_with_parent.remove(&child);
                }
            }
        }
        for id in tree {
            if let Some(parent) = self.records[id].activity.start.parent.as_ref()
                && !members.contains(parent)
                && let Some(children) = self.children.get_mut(parent)
            {
                children.retain(|child| child != id);
            }
        }
        for id in tree {
            attachments.extend(self.remove_released_record(id));
        }
        attachments
    }

    fn remove_released_record(&mut self, id: &ObjectId) -> Vec<iface_activity::ActivityAttachment> {
        self.children.remove(id);
        self.parents.remove(id);
        self.winners.remove(id);
        self.released.remove(id);
        self.release_with_parent.remove(id);
        let Some(mut entry) = self.records.remove(id) else {
            return Vec::new();
        };
        if let Some(watch) = entry.reclamation.take() {
            let State::Ended(end) = entry.state() else {
                unreachable!("reclaimed nonterminal record")
            };
            watch.result.call_once(|| end.clone());
        }
        entry.attachment
    }

    pub(super) fn sweep_released(&mut self) -> Vec<iface_activity::ActivityAttachment> {
        let mut attachments = Vec::new();
        let waiting: Vec<_> = self
            .release_with_parent
            .iter()
            .map(|(id, parent)| (id.clone(), parent.clone()))
            .collect();
        for (id, parent) in waiting {
            if self
                .records
                .get(&parent)
                .is_some_and(|entry| matches!(entry.state(), State::Ended(_)))
            {
                self.unindex_release_with_parent(&id);
                self.mark_released(id);
            } else if self.records.get(&id).is_none() {
                self.unindex_release_with_parent(&id);
            }
        }

        let roots: Vec<_> = self.released.iter().cloned().collect();
        for root in roots {
            if self.records.get(&root).is_none() {
                self.released.remove(&root);
                self.release_with_parent.remove(&root);
                continue;
            }
            match self.release_tree(&root) {
                Ok((tree, true, false)) => {
                    attachments.extend(self.remove_released_tree(&tree));
                }
                Ok(_) => {}
                Err(ActivityError::Unknown) => {} // A descendant's shard is not loaned yet.
                Err(_) => unreachable!("release tree only fails for missing records"),
            }
        }
        attachments
    }

    fn activity_tree_rows_mask(&self, root: &ObjectId) -> rows::Mask {
        if self.children.get(root).is_none_or(Vec::is_empty) {
            return rows::bit(root);
        }
        let mut mask = 0;
        let mut stack = vec![root.clone()];
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            mask |= rows::bit(&id);
            if let Some(children) = self.children.get(&id) {
                stack.extend(children.iter().cloned());
            }
        }
        mask
    }

    pub(super) fn release_operation_rows_mask(&self, id: &ObjectId) -> rows::Mask {
        let mut mask = self.activity_tree_rows_mask(id);
        if let Some(parent) = self.parents.get(id) {
            mask |= rows::bit(parent);
        }
        mask
    }

    pub(super) fn release_rows_mask_for(&self, id: &ObjectId) -> rows::Mask {
        if self.released.is_empty() && self.release_with_parent.is_empty() {
            return 0;
        }
        let mut mask = 0;
        // Parent links are installed only when creating a new child. Walking
        // towards older, immutable parents cannot revisit this activity.
        let mut current = Some(id);
        while let Some(activity) = current {
            if self.released.contains(activity) {
                mask |= self.activity_tree_rows_mask(activity);
            }
            current = self.parents.get(activity);
        }
        if let Some(children) = self.release_children.get(id) {
            mask |= rows::bit(id);
            for child in children {
                mask |= self.activity_tree_rows_mask(child);
            }
        }
        if let Some(parent) = self.release_with_parent.get(id) {
            mask |= rows::bit(parent) | self.activity_tree_rows_mask(id);
        }
        mask
    }

    pub(super) fn reclaim_ended_root(
        &mut self,
        id: &ObjectId,
    ) -> Option<Vec<iface_activity::ActivityAttachment>> {
        let entry = self.records.get(id)?;
        if entry.coordinated_release
            || entry.used_group
            || entry.activity.start.parent.is_some()
            || entry.carriers != 0
            || entry.pending_notifications != 0
            || !matches!(entry.state(), State::Ended(_))
        {
            return None;
        }
        Some(self.remove_released_record(id))
    }

    pub(super) fn sweep_released_for(
        &mut self,
        id: &ObjectId,
    ) -> Vec<iface_activity::ActivityAttachment> {
        if !self.parents.contains_key(id)
            && self.children.get(id).is_none_or(Vec::is_empty)
            && !self.release_children.contains_key(id)
            && !self.release_with_parent.contains_key(id)
        {
            if self.released.contains(id) {
                match self.records.get(id) {
                    Some(e) if e.carriers == 0 && matches!(e.state(), State::Ended(_)) => {
                        return self.remove_released_record(id);
                    }
                    None => {
                        self.released.remove(id);
                    }
                    _ => {}
                }
            }
            return Vec::new();
        }
        let mut roots = BTreeSet::new();
        let mut current = Some(id);
        while let Some(activity) = current {
            if self.released.contains(activity) {
                roots.insert(activity.clone());
            }
            current = self.parents.get(activity);
        }

        if self
            .records
            .get(id)
            .is_some_and(|entry| matches!(entry.state(), State::Ended(_)))
        {
            let children: Vec<_> = self
                .release_children
                .get(id)
                .into_iter()
                .flat_map(|children| children.iter().cloned())
                .collect();
            for child in children {
                self.unindex_release_with_parent(&child);
                self.mark_released(child.clone());
                roots.insert(child);
            }
        }
        if let Some(parent) = self.release_with_parent.get(id).cloned()
            && self
                .records
                .get(&parent)
                .is_some_and(|entry| matches!(entry.state(), State::Ended(_)))
        {
            self.unindex_release_with_parent(id);
            self.mark_released(id.clone());
            roots.insert(id.clone());
        }

        let mut attachments = Vec::new();
        for root in roots {
            if self.records.get(&root).is_none() {
                self.released.remove(&root);
                self.unindex_release_with_parent(&root);
                continue;
            }
            if let Ok((tree, true, false)) = self.release_tree(&root) {
                attachments.extend(self.remove_released_tree(&tree));
            }
        }
        attachments
    }

    pub(super) fn release_rows_mask(&self) -> rows::Mask {
        let mut mask = 0;
        let mut stack: Vec<_> = self.released.iter().cloned().collect();
        for (id, parent) in &self.release_with_parent {
            stack.push(id.clone());
            mask |= rows::bit(parent);
        }
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            mask |= rows::bit(&id);
            if let Some(children) = self.children.get(&id) {
                stack.extend(children.iter().cloned());
            }
        }
        mask
    }

    pub(super) fn graph(&self) -> WaitGraph {
        let mut dependencies = Vec::new();
        let mut remaining = BTreeMap::<ObjectId, usize>::new();
        let mut parents = BTreeMap::<ObjectId, Vec<ObjectId>>::new();
        for (condition, waiters) in &self.waiters.snapshot() {
            let mut add = |target: &ObjectId| {
                for waiter in waiters.iter() {
                    dependencies.push((waiter.clone(), target.clone()));
                }
            };
            match condition {
                WaitCondition::Activity(target)
                | WaitCondition::Model(target)
                | WaitCondition::BorrowReleased { holder: target, .. } => add(target),
                WaitCondition::EventSources(wait) => {
                    for key in wait.sources.iter() {
                        add(&key.source);
                    }
                }
                _ => {}
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        for (waiter, target) in &dependencies {
            *remaining.entry(waiter.clone()).or_default() += 1;
            parents
                .entry(target.clone())
                .or_default()
                .push(waiter.clone());
        }
        let waiting_on = parents
            .iter()
            .map(|(target, ids)| (target.clone(), ids.len()))
            .collect();
        // Work from leaves back to waiters. Group waits can have several outgoing edges.
        let mut leaves: Vec<_> = parents
            .keys()
            .filter(|id| !remaining.contains_key(*id))
            .cloned()
            .collect();
        let mut longest = BTreeMap::<ObjectId, (usize, ObjectId)>::new();
        while let Some(target) = leaves.pop() {
            let length = longest.get(&target).map_or(2, |(n, _)| n + 1);
            for parent in parents.remove(&target).unwrap_or_default() {
                let best = longest
                    .entry(parent.clone())
                    .or_insert((length, target.clone()));
                if length > best.0 || (length == best.0 && target < best.1) {
                    *best = (length, target.clone());
                }
                let left = remaining.get_mut(&parent).unwrap();
                *left -= 1;
                if *left == 0 {
                    leaves.push(parent);
                }
            }
        }
        let mut longest_chain = Vec::new();
        let mut at = longest
            .iter()
            .max_by_key(|(_, (length, _))| *length)
            .map(|(id, _)| id);
        while let Some(id) = at {
            longest_chain.push(id.clone());
            at = longest.get(id).map(|(_, next)| next);
        }
        WaitGraph {
            dependencies,
            longest_chain,
            waiting_on,
        }
    }
}
