#![no_std]
#![forbid(unsafe_code)]

//! Activity lifecycle, suspended state, dependencies and placement hints.

extern crate alloc;
mod executor;
pub use executor::{EntryExecutor, ExecutorCategory, ExecutorClass, ExecutorStep};

use alloc::{string::String, sync::Arc, vec::Vec};
use core::any::Any;
use iface_object::{ContentHash, ObjectId, ObjectVersion};
use iface_stream::{BoundaryFrame, Exit};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WaitCondition {
    Event { subscription: ObjectId },
    EventSources(iface_event::SourceWait),
    Activity(ObjectId),
    BorrowReleased { object: ObjectId, holder: ObjectId },
    Model(ObjectId),
    Timer { deadline_ns: u64 },
    InterfaceReply(ObjectId),
    Code { flow: ObjectId, edge: Exit },
    Binding { environment: ObjectId, name: String },
    StreamFault { activity: ObjectId },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EndState {
    Completed(Option<ObjectId>),
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    Created,
    Waiting(WaitCondition),
    Ready,
    Running { cpu: u32 },
    Ended(EndState),
}

/// An owned continuation survives releasing its carrier and stack.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResumeState {
    System {
        step: u64,
        saved: Vec<u8>,
    },
    Stream {
        fragment: ContentHash,
        instruction: u32,
        frame: BoundaryFrame,
    },
    Linux {
        pc: u64,
        registers: Vec<u64>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Start {
    pub agent: ObjectId,
    pub program: ObjectVersion,
    pub environment: ObjectId,
    pub input: Option<ObjectId>,
    pub cause: Option<ObjectId>,
    pub parent: Option<ObjectId>,
    pub resume: ResumeState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Activity {
    pub id: ObjectId,
    pub start: Start,
    pub state: State,
    pub resume: ResumeState,
}

/// Storage prepared on the receiving carrier. Its identifier first becomes an
/// activity when the scheduler accepts the corresponding delivery.
pub struct WakeReservation {
    pub id: ObjectId,
    pub bytes: usize,
    pub storage: alloc::boxed::Box<dyn Any + Send + Sync>,
}

/// A notification may admit a receiver only in automatic mode. An explicit
/// consumer may install a ready root under manual claims.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum WakeConsumer {
    Automatic,
    Manual,
}

/// A fresh ID and its original start parameters, owned until publication.
/// Dropping the reservation discards it. No activity record, witness, event,
/// or ready entry exists until the issuing provider accepts it.
pub struct ActivityReservation {
    id: ObjectId,
    start: Start,
    issuer: Arc<()>,
}

impl ActivityReservation {
    /// The provider keeps its issuer allocation private and draws a fresh ID
    /// from its ordinary ID source for every reservation, including discarded ones.
    pub fn new(id: ObjectId, start: Start, issuer: &Arc<()>) -> Self {
        Self { id, start, issuer: issuer.clone() }
    }

    pub fn id(&self) -> &ObjectId {
        &self.id
    }

    pub fn redeem(self, issuer: &Arc<()>) -> Result<(ObjectId, Start), ActivityError> {
        if !Arc::ptr_eq(&self.issuer, issuer) {
            return Err(ActivityError::InvalidTransition);
        }
        Ok((self.id, self.start))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReservationError {
    Unsupported,
    Activity(ActivityError),
}

impl From<ActivityError> for ReservationError {
    fn from(error: ActivityError) -> Self {
        Self::Activity(error)
    }
}

pub type ActivityAttachment = Arc<dyn Any + Send + Sync>;
/// Optional diagnostic endpoints for an Agent interface call made by a stream.
/// Both hooks run on the caller's carrier and must neither block nor allocate.
pub trait AgentCallObserver: Send + Sync {
    fn dispatched(&self, activity: &ObjectId, at_ns: u64);
    fn written_back(&self, activity: &ObjectId, at_ns: u64);
}

/// Set exactly when the dispatcher removes the terminal activity record.
pub trait ReclamationResult: Send + Sync {
    fn terminal(&self) -> Option<EndState>;
    /// A constant-time liveness check at the terminal transition. Providers
    /// without an immediate observation leave the existing wake path in place.
    fn is_live(&self) -> Option<bool> {
        None
    }
    /// Guest clock at the terminal transition, independently of later reclamation.
    fn ended_at_ns(&self) -> Option<u64> {
        None
    }
}

/// Read-only witness for one activity. A wait, yield or terminal transition
/// invalidates frame credentials even if the same CPU takes the activity again.
pub trait ActivityGeneration: Send + Sync {
    fn current(&self) -> u64;
}

impl ActivityGeneration for core::sync::atomic::AtomicU64 {
    fn current(&self) -> u64 {
        self.load(core::sync::atomic::Ordering::Acquire)
    }
}

pub struct ReclamationWatch {
    pub result: Arc<dyn ReclamationResult>,
    pub attachment: Option<ActivityAttachment>,
}
/// Called under the activity row lock at the Ready transition. An observer
/// must return without blocking or calling back into the scheduler.
pub type ReadyObserver = Arc<dyn Fn(&Activity, u64, u32) + Send + Sync>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduleHint {
    pub activity: ObjectId,
    pub priority: i32,
    pub cpu: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaitGraph {
    pub dependencies: Vec<(ObjectId, ObjectId)>,
    pub longest_chain: Vec<ObjectId>,
    pub waiting_on: Vec<(ObjectId, usize)>,
}

#[derive(Clone)]
pub struct ScheduleWatch {
    pub owner: ObjectId,
    /// Called outside dispatcher locks. True when the wake has been accepted.
    pub notify: Arc<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Clone, Debug)]
pub struct ScheduleSnapshot {
    pub revision: u64,
    /// (activity, owner) in FIFO order.
    pub ready: Vec<(ObjectId, ObjectId)>,
    pub graph: WaitGraph,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivityError {
    Unknown,
    InvalidTransition,
    DependencyCycle,
    Exhausted,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NotificationBackpressure {
    pub pause_count: u64,
    pub max_pending: usize,
}

/// A point-in-time census of scheduler-owned activity records and parent links.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActivityUsage {
    pub records: usize,
    pub children: usize,
    /// Owned record details for diagnosing why terminal activities remain live.
    pub entries: Vec<ActivityRecordUsage>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityRecordUsage {
    pub activity: Activity,
    /// None for a manually claimed activity without a matching executor.
    pub category: Option<ExecutorCategory>,
    pub release_requested: bool,
    pub waiting_for_parent: bool,
    pub active_carriers: usize,
    pub child_records: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseWhen {
    /// Release as soon as this activity and its descendants are terminal.
    Now,
    /// Release when this activity's parent becomes terminal.
    WithParent,
}

/// Read-only proof of one successfully written Agent reply. Rechecking it
/// does not claim the result. Revocation or a stale request must fail closed.
pub trait AgentReplyReceipt: Send + Sync {
    fn matches(
        &self,
        caller: &ObjectId,
        request: &ObjectId,
        recipient: &ObjectId,
        generation: u64,
    ) -> bool;
}

/// Sent after result publication. A scheduler can retain the receipt alongside
/// its existing handoff and check it against the identities from that handoff.
pub struct PublishedAgentReply<'a> {
    pub caller: &'a ObjectId,
    pub request: &'a ObjectId,
    pub recipient: &'a ObjectId,
    pub generation: u64,
    pub receipt: &'a Arc<dyn AgentReplyReceipt>,
}

pub mod carrier;
pub use carrier::CarrierService;

pub trait Activities: Send + Sync {
    /// Obtain a witness once and read it without taking the scheduler row lock.
    /// A provider without a witness supports scoped reads on a single drive.
    fn activity_generation(&self, _id: &ObjectId) -> Option<Arc<dyn ActivityGeneration>> {
        None
    }

    /// Live Agent output graph shared by event routes and in-flight calls.
    fn agent_subscriptions(&self) -> Option<Arc<dyn iface_event::AgentSubscriptions>> {
        None
    }

    /// Committed dispatches in which the graph changed the eligible winner.
    fn subscription_reorders(&self) -> u64 {
        0
    }

    fn prepare_wake(
        &self,
        _start: Start,
        _attachment: ActivityAttachment,
    ) -> Option<WakeReservation> {
        None
    }

    /// Try once to install a prepared root and enqueue it. The caller holds the
    /// inbox and owner, and installs the frame in the infallible handoff.
    fn try_admit_wake(
        &self,
        _reservation: &mut WakeReservation,
        _cause: &ObjectId,
        _program: &iface_object::WeakVersion,
        _handoff: &mut dyn FnMut(),
    ) -> bool {
        false
    }

    /// Existing providers handle automatic notifications through their original
    /// entry. Manual consumers fall back to ordinary admission unless supported.
    fn try_admit_wake_for(
        &self,
        consumer: WakeConsumer,
        reservation: &mut WakeReservation,
        cause: &ObjectId,
        program: &iface_object::WeakVersion,
        handoff: &mut dyn FnMut(),
    ) -> bool {
        consumer == WakeConsumer::Automatic
            && self.try_admit_wake(reservation, cause, program, handoff)
    }

    fn set_ready_observer(&self, _observer: Option<ReadyObserver>) -> bool {
        false
    }

    fn register_category(
        &self,
        _class: ExecutorClass,
        _executor: Arc<dyn EntryExecutor>,
    ) -> Result<(), iface_object::ObjectError> {
        Err(iface_object::ObjectError::Unsupported)
    }
    fn bind_program_category(
        &self,
        _revision: &ObjectVersion,
        _category: ExecutorCategory,
    ) -> Result<(), iface_object::ObjectError> {
        Err(iface_object::ObjectError::Unsupported)
    }
    fn activity_category(&self, _id: &ObjectId) -> Option<ExecutorCategory> {
        None
    }
    fn launch_program(
        &self,
        _caller: &iface_kernel::CallContext,
        _revision: &ObjectVersion,
        _entry: &iface_program::Entry,
        _environment: &ObjectId,
        _input: Option<&ObjectId>,
    ) -> Result<ObjectId, iface_object::ObjectError> {
        Err(iface_object::ObjectError::Unsupported)
    }
    fn execute(&self, _activity: &Activity) -> Result<(), String> {
        Err("activity executor unavailable".into())
    }
    fn watch_schedule(&self, _watch: Option<ScheduleWatch>) -> Result<(), ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    fn schedule_snapshot(&self, _owner: &ObjectId) -> Result<ScheduleSnapshot, ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Atomically replace this policy's hints; false means the queue changed meanwhile.
    fn submit_hints(
        &self,
        _owner: &ObjectId,
        _revision: u64,
        _hints: Vec<ScheduleHint>,
    ) -> Result<bool, ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Allocate a single-use activity ID. No scheduler lock is held by the reservation.
    fn reserve_creation(&self, _start: Start) -> Result<ActivityReservation, ReservationError> {
        Err(ReservationError::Unsupported)
    }
    /// Make the reserved activity visible with its initial CPU hint and resources.
    /// Check the original parent at publication. An error consumes the reservation
    /// and leaves the ID absent, so the caller can roll back its prepared state.
    fn publish_reserved(
        &self,
        _reservation: ActivityReservation,
        _attachments: Vec<ActivityAttachment>,
        _cpu: Option<u32>,
    ) -> Result<ObjectId, ReservationError> {
        Err(ReservationError::Unsupported)
    }

    fn create(&self, start: Start) -> Result<ObjectId, ActivityError>;
    /// Atomically create an activity with creator-owned data attached to its
    /// record. The scheduler retains the Arc until the activity is reclaimed.
    fn create_with_attachment(
        &self,
        _start: Start,
        _attachment: ActivityAttachment,
    ) -> Result<ObjectId, ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Atomically attach several creator-owned resources. The first remains
    /// the primary value returned by `attachment`; all are released together.
    fn create_with_attachments(
        &self,
        start: Start,
        attachments: Vec<ActivityAttachment>,
    ) -> Result<ObjectId, ActivityError> {
        let mut attachments = attachments.into_iter();
        let Some(primary) = attachments.next() else {
            return self.create(start);
        };
        if attachments.next().is_some() {
            return Err(ActivityError::InvalidTransition);
        }
        self.create_with_attachment(start, primary)
    }
    /// Clone creator-owned data attached to a live activity record.
    fn attachment(&self, _id: &ObjectId) -> Option<ActivityAttachment> {
        None
    }
    /// Observe reclamation of this live record without delaying it. The
    /// primary attachment is captured under the same row lock so its final
    /// result remains available to the watcher after removal.
    fn watch_reclamation(&self, _id: &ObjectId) -> Result<Option<ReclamationWatch>, ActivityError> {
        Ok(None)
    }
    /// Clone every creator-owned resource attached to a live activity.
    fn attachments(&self, id: &ObjectId) -> Vec<ActivityAttachment> {
        self.attachment(id).into_iter().collect()
    }
    /// A wake receiver has staged the executor's input and already owns a
    /// carrier. It can claim the new activity at creation if it is first in
    /// normal scheduling order. Otherwise the receiver must delegate or cancel
    /// the returned ID. Any returned claim belongs to that ID alone.
    fn create_on_carrier(
        &self,
        start: Start,
        _cpu: u32,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create(start).map(|id| (id, None))
    }
    /// Atomically create an activity with an attachment and optionally claim
    /// its first step on the receiving carrier. Implementations without a
    /// carrier fast path still preserve attachment-before-publication ordering.
    fn create_on_carrier_with_attachment(
        &self,
        start: Start,
        _cpu: u32,
        attachment: ActivityAttachment,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_with_attachment(start, attachment)
            .map(|id| (id, None))
    }
    /// Carrier-aware counterpart to `create_with_attachments`.
    fn create_on_carrier_with_attachments(
        &self,
        start: Start,
        cpu: u32,
        attachments: Vec<ActivityAttachment>,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        let mut attachments = attachments.into_iter();
        let Some(primary) = attachments.next() else {
            return self.create_on_carrier(start, cpu);
        };
        if attachments.next().is_some() {
            return Err(ActivityError::InvalidTransition);
        }
        self.create_on_carrier_with_attachment(start, cpu, primary)
    }
    /// Return the previous mode and select explicit claims for each step that
    /// becomes ready while enabled, including continuations of running activities.
    fn set_manual_claims(&self, _manual: bool) -> bool {
        true
    }
    /// Explicit drivers own wake admission while they control activity claims.
    fn manual_claims_enabled(&self) -> bool {
        false
    }
    /// The host has bound this activity's state and permits its registered
    /// executor to advance it whenever the scheduler selects it.
    fn delegate_to_executor(&self, _id: &ObjectId) {}
    /// Explicit service loops can claim manual work as well. Select the same FIFO
    /// head as next_shared, and enable subsequent automatic steps for the new root.
    fn claim_and_delegate(&self, id: &ObjectId, cpu: u32) -> Option<Arc<Activity>> {
        let claimed = self.next_shared(cpu);
        self.delegate_to_executor(id);
        claimed
    }
    /// A receiver already owns a carrier. Bind the admitted activity and let the
    /// scheduler select an eligible automatic step for that CPU in normal order.
    fn delegate_on_carrier(&self, id: &ObjectId, _cpu: u32) -> Option<Arc<Activity>> {
        self.delegate_to_executor(id);
        None
    }
    fn ready(&self, id: &ObjectId) -> Result<(), ActivityError>;
    fn next(&self, cpu: u32) -> Option<Activity>;
    /// Immutable claim for a carrier which only borrows the running snapshot.
    fn next_shared(&self, cpu: u32) -> Option<Arc<Activity>> {
        self.next(cpu).map(Arc::new)
    }
    /// Claim for a dispatched carrier. The dispatcher can refill it after its
    /// registered executor hands off a continuation.
    fn next_for_carrier(&self, cpu: u32) -> Option<Activity> {
        self.next(cpu)
    }
    /// Optional clock for tracing the interval from submitting a carrier to its entry.
    fn carrier_timestamp(&self) -> Option<u64> {
        None
    }
    fn claim_submitted_carrier(&self, cpu: u32, _submitted: Option<u64>) -> Option<Activity> {
        self.next_for_carrier(cpu)
    }
    /// Atomically replace the running continuation and enqueue it at the tail.
    /// An implementation without checkpoint support rejects the transition.
    fn yield_ready(&self, _id: &ObjectId, _resume: ResumeState) -> Result<(), ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    fn wait(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        on: WaitCondition,
    ) -> Result<(), ActivityError>;
    /// Hand off the running continuation and register a one-shot wait for any
    /// exact (kind, source) pair. Then recheck the actual source state. If the
    /// condition is already satisfied, call interrupt_wait(id, &condition)
    /// with the returned value. That operation also unregisters the wait.
    /// A concurrent publication or cancellation wins at most once. The next
    /// executor claim rechecks the predicate and may register another wait.
    /// These edges appear in the wait graph and are recreated after restart.
    fn wait_for_events(
        &self,
        _id: &ObjectId,
        _resume: ResumeState,
        _sources: &[iface_event::EventSource],
    ) -> Result<WaitCondition, ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Resume when any listed activity ends. An already-ended member wins in input order.
    fn wait_any(
        &self,
        _id: &ObjectId,
        _resume: ResumeState,
        _members: &[ObjectId],
    ) -> Result<(), ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Consume the winner of the last group wait exactly once.
    fn take_wait_winner(&self, _id: &ObjectId) -> Option<ObjectId> {
        None
    }
    /// Arm or cancel an absolute deadline on an exact wait, including before registration.
    fn set_wait_deadline(
        &self,
        _on: &WaitCondition,
        _deadline_ns: Option<u64>,
    ) -> Result<(), ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    fn signal(&self, condition: &WaitCondition) -> Vec<ObjectId>;
    fn signal_agent_reply(&self, reply: PublishedAgentReply<'_>) {
        self.signal(&WaitCondition::InterfaceReply(reply.request.clone()));
    }

    /// Resume this waiter only if it still has the expected condition registered.
    fn interrupt_wait(&self, _id: &ObjectId, _expected: &WaitCondition) -> bool {
        false
    }
    /// When available, this flag is true while a registered wait can consume a
    /// subscription match. Publishers may skip building that notification when false.
    fn subscription_wait_interest(&self) -> Option<Arc<core::sync::atomic::AtomicBool>> {
        None
    }
    fn signal_subscriptions(&self, subscriptions: &[ObjectId]) {
        for subscription in subscriptions {
            self.signal(&WaitCondition::Event {
                subscription: subscription.clone(),
            });
        }
    }
    /// Accept the completion of a still-executing receiver which has published
    /// its reply. On success the dispatcher owns its terminal transition.
    fn finish_after_reply(&self, _receiver: &ObjectId, _caller: ObjectId) -> bool {
        false
    }
    /// Independently close receivers that have left their executor after publishing a reply.
    fn reclaim_reply_receivers(&self) {}
    fn finish(&self, id: &ObjectId, result: EndState) -> Result<(), ActivityError>;
    fn cancel(&self, id: &ObjectId) -> Result<(), ActivityError>;
    /// Release an activity record for reclamation. Reclamation waits until this
    /// activity and all descendants are terminal. WithParent releases when the
    /// parent becomes terminal. The creator is expected to call this; no
    /// authorization check is performed.
    fn release(&self, _id: &ObjectId, _when: ReleaseWhen) -> Result<(), ActivityError> {
        Err(ActivityError::Unknown)
    }
    fn notification_backpressure(&self) -> NotificationBackpressure {
        NotificationBackpressure::default()
    }
    /// Return the scheduler's current record and parent-index counts.
    /// Includes ready, running and waiting activities. Unknown providers
    /// conservatively leave the receiver on the normal message path.
    fn owner_idle(&self, _owner: &ObjectId) -> Option<bool> {
        None
    }

    fn activity_usage(&self) -> Result<ActivityUsage, ActivityError> {
        Err(ActivityError::InvalidTransition)
    }
    /// Guest timestamps of the most recent Ready transition and carrier claim.
    /// The sample is available only while this activity is running.
    fn running_times(&self, _id: &ObjectId) -> Option<(u64, u64)> {
        None
    }

    fn get(&self, id: &ObjectId) -> Result<Activity, ActivityError>;
    fn get_shared(&self, id: &ObjectId) -> Result<Arc<Activity>, ActivityError> {
        self.get(id).map(Arc::new)
    }
    /// Query a caller's lifetime without materializing its saved continuation.
    fn is_ended(&self, id: &ObjectId) -> Result<bool, ActivityError> {
        self.get_shared(id)
            .map(|a| matches!(a.state, State::Ended(_)))
    }
    fn ready_queue(&self) -> Vec<ObjectId>;
    /// Number of ready activities across all CPU queues.
    fn ready_count(&self) -> usize {
        self.ready_queue().len()
    }
    fn graph(&self) -> WaitGraph;
    fn hint(&self, hint: ScheduleHint) -> Result<(), ActivityError>;
    /// Submit a priority for an observed dependency path, ordered from blocked
    /// root to ready leaf. Preserve CPU bindings. A stale path changes no hints.
    fn hint_wait_chain(&self, _path: &[ObjectId], _priority: i32) -> Result<bool, ActivityError> {
        Ok(false)
    }
    /// Default for this owner's activities when no per-activity priority was submitted.
    fn hint_owner(&self, _owner: &ObjectId, _priority: Option<i32>) -> Result<(), ActivityError> {
        Err(ActivityError::InvalidTransition)
    }

    /// Dispatch selections that entered subscription ranking, including ties.
    fn subscription_rank_scans(&self) -> u64 {
        0
    }
}
