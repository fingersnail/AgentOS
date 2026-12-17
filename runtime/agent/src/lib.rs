#![no_std]
#![forbid(unsafe_code)]

//! The Rust harness host stores sleeping agent descriptors in the object provider and fetches them
//! when a wake subscription matches. The kernel calls run_step on a carrier it already holds.

extern crate alloc;
#[cfg(test)]
extern crate std;

mod admission;
mod capacity;
mod agent;
mod direct;
mod lifecycle;
mod prefetch;
mod prepared;
mod receive;
pub use lifecycle::{Eviction, Lifecycle};
pub use receive::{WakeFailure, WakeObserver, WakeReceiver, WakeSubmission};
pub mod contention;
pub mod console;
use contention::{Layer, Profiled};
mod step;
#[cfg(test)]
mod tests;

use agent::AgentType;
pub use agent::{AGENT_KIND, AgentSpec};
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_activity::{Activities, Activity, ActivityError, ResumeState, Start, WaitCondition};
use iface_event::{Candidate, Cause, Event, EventError, Events, MESSAGE_KIND};
use iface_harness::{Harness, Reply};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{ObjectError, ObjectId, ObjectVersion, Objects, TypeProvider};
use iface_platform::{Clock, Entropy, Locked, PlatformError};

use iface_kernel::{AGENT_CREATE as CREATE, AGENT_DELETE as DELETE, AGENT_SEND as SEND};

#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeError {
    Environment(iface_environment::EnvironmentError),
    Object(ObjectError),
    ObjectAt {
        error: ObjectError,
        callsite: &'static str,
        object: ObjectId,
    },
    Event(EventError),
    Activity(ActivityError),
    Platform(PlatformError),
    UnknownProgram,
    UnknownActivation,
    Busy,
    Failed(String),
}

fn release_when_finished(activity: &iface_activity::Activity) -> iface_activity::ReleaseWhen {
    if activity.start.parent.is_some() {
        iface_activity::ReleaseWhen::WithParent
    } else {
        iface_activity::ReleaseWhen::Now
    }
}
impl From<ObjectError> for RuntimeError {
    fn from(e: ObjectError) -> Self {
        Self::Object(e)
    }
}
impl From<EventError> for RuntimeError {
    fn from(e: EventError) -> Self {
        Self::Event(e)
    }
}
impl From<ActivityError> for RuntimeError {
    fn from(e: ActivityError) -> Self {
        Self::Activity(e)
    }
}
impl From<PlatformError> for RuntimeError {
    fn from(e: PlatformError) -> Self {
        Self::Platform(e)
    }
}

pub struct Services {
    pub objects: Arc<dyn Objects>,
    pub events: Arc<dyn iface_event::WakeEvents>,
    pub activities: Arc<dyn Activities>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub interfaces: Arc<dyn KernelInterface>,
    pub semantic_candidates: Arc<dyn Fn(Vec<Candidate>) + Send + Sync>,
}

struct Frame {
    wake_root: bool,
    owner: ObjectId,
    context: ObjectId,
    harness: Arc<dyn Harness>,
    trigger: Option<Arc<Event>>,
    wake_inputs: iface_event::WakeInputs,
    batch_permit: Option<Arc<iface_event::WakePermit>>,
    pending_calls: Option<Box<step::PendingCalls>>,
    results: Vec<Reply>,
    step: u64,
    executing: bool,
    waiting_on: Option<WaitCondition>,
}

struct WarmImage {
    context: ObjectId,
    last_use: u64,
    indexed_use: u64,
}

// Only Agent identities enter this registry; keep the kind check at lookup
// so a different object with the same random bits cannot receive messages.
#[derive(Default)]
struct LiveAgents(BTreeSet<u128>);

impl LiveAgents {
    fn contains(&self, id: &ObjectId) -> bool {
        id.kind == AGENT_KIND && self.0.contains(&id.random)
    }

    fn insert(&mut self, id: &ObjectId) {
        debug_assert_eq!(id.kind, AGENT_KIND);
        self.0.insert(id.random);
    }

    fn remove(&mut self, id: &ObjectId) {
        if id.kind == AGENT_KIND {
            self.0.remove(&id.random);
        }
    }
}

// Ordinary concurrent starts share this per-shard reserve. A larger burst
// may grow the vector, but its last bind or cancellation gives the excess back.
const STARTING_RESERVE: usize = 4;

#[derive(Clone, Copy, Default)]
struct ActiveTurns {
    frames: usize,
    roots: usize,
}

// A sole active owner needs no allocation. Other owners sharing this hash
// partition remain independently addressable even while their roots wait.
#[derive(Default)]
struct TurnIndex {
    first: Option<(u128, ActiveTurns)>,
    others: BTreeMap<u128, ActiveTurns>,
}

impl TurnIndex {
    fn for_owner(&self, id: &ObjectId) -> ActiveTurns {
        if id.kind != AGENT_KIND {
            return ActiveTurns::default();
        }
        if let Some((owner, turns)) = self.first
            && owner == id.random
        {
            return turns;
        }
        self.others.get(&id.random).copied().unwrap_or_default()
    }

    fn add(&mut self, frame: &Frame) {
        let owner = frame.owner.random;
        let turns = if self.first.is_none() && self.others.is_empty() {
            &mut self.first.insert((owner, ActiveTurns::default())).1
        } else if let Some((id, turns)) = &mut self.first
            && *id == owner
        {
            turns
        } else {
            self.others.entry(owner).or_default()
        };
        turns.frames += 1;
        turns.roots += usize::from(frame.wake_root);
    }

    fn remove(&mut self, frame: &Frame) {
        let owner = frame.owner.random;
        let first = self.first.as_mut().filter(|(id, _)| *id == owner);
        let turns = match first {
            Some((_, turns)) => turns,
            None => self.others.get_mut(&owner).expect("indexed activity frame"),
        };
        turns.frames -= 1;
        turns.roots -= usize::from(frame.wake_root);
        if turns.frames == 0 {
            self.forget(owner);
        }
    }

    fn forget(&mut self, owner: u128) {
        if self.first.is_some_and(|(id, _)| id == owner) {
            self.first = self.others.pop_first();
        } else {
            self.others.remove(&owner);
        }
    }
}

#[derive(Default)]
struct OwnerState {
    direct: BTreeMap<ObjectId, Arc<direct::Binding>>,
    // One idle preparation per shard bounds retained storage even with many owners.
    prepared: Option<prepared::PreparedWake>,
    last_finished: Option<u128>,
    preparing: bool,
    revision: u64,
    live: LiveAgents,
    programs: Arc<Programs>,
    // A receipt reserves its owner until create returns. These are only the
    // concurrent creates in this shard. Each frame already holds both keys.
    starting: Vec<Frame>,
    turns: TurnIndex,
    frames: BTreeMap<ObjectId, Frame>,
    // A receipt reserves one owner. Keep its oldest waiting event here until
    // the previous root ends or takes it as part of its initial input batch.
    parked_wakes: BTreeMap<ObjectId, admission::Receipt>,
    warm: BTreeMap<ObjectId, WarmImage>,
    by_last_use: BTreeSet<(u64, u128)>,
}

type Programs = BTreeMap<ObjectVersion, Arc<RegisteredProgram>>;

struct RegisteredProgram {
    harness: Arc<dyn Harness>,
    inputs: iface_event::WakeInputs,
    current: Option<iface_object::WeakVersion>,
}

impl RegisteredProgram {
    fn pin(
        &self,
        objects: &dyn Objects,
        version: &ObjectVersion,
    ) -> Result<iface_activity::ActivityAttachment, ObjectError> {
        // Registration is not a lease. Revalidate the exact revision before
        // taking the activity's pin; older revisions use ordinary retention.
        if let Some(current) = &self.current {
            let mut pin = None;
            if current.try_with_pin(|lease| {
                pin = Some(lease);
                true
            }) && let Some(lease) = pin
            {
                return Ok(lease);
            }
        }
        objects
            .retain_version(version)
            .map(|handle| Arc::new(handle) as _)
    }
}

#[derive(Default)]
struct HostState {
    programs: Arc<Programs>,
    cancel: VecDeque<ObjectId>,
    retired: VecDeque<ObjectId>,
    deleted_images: BTreeSet<ObjectId>,
    cleanup: VecDeque<ObjectId>,
    resource_counters: Arc<Vec<iface_object::ResourceCounter>>,
    resource_releases: Vec<Arc<dyn Fn(&ObjectId) + Send + Sync>>,
    retired_resource_owners: VecDeque<ObjectId>,
    resource_batches_in_flight: usize,
}

impl OwnerState {
    fn wake_root_busy(&self, owner: &ObjectId) -> bool {
        self.turns.for_owner(owner).roots != 0
    }

    fn next_wake_after_root(&mut self, owner: &ObjectId) -> Option<admission::Receipt> {
        if self.parked_wakes.is_empty() || self.wake_root_busy(owner) {
            return None;
        }
        self.parked_wakes.remove(owner)
    }

    fn touch_warm(&mut self, owner: &ObjectId, now: u64) {
        if let Some(row) = self.warm.get_mut(owner) {
            row.last_use = row.last_use.max(now);
        }
    }

    // Each indexed time is a lower bound for the owner's last use. Move a
    // stale key forward only when reclaim reaches it, then compare it again
    // with the heads of all shards before evicting. One key per warm image.
    fn current_candidate(&mut self, owner: &ObjectId, selected: u64) -> bool {
        let Some(row) = self.warm.get_mut(owner) else {
            return false;
        };
        if row.indexed_use != selected {
            return false;
        }
        if row.last_use == selected {
            return true;
        }
        self.by_last_use.remove(&(selected, owner.random));
        self.by_last_use.insert((row.last_use, owner.random));
        row.indexed_use = row.last_use;
        false
    }

    fn remove_warm(&mut self, owner: &ObjectId) -> Option<(ObjectId, u64)> {
        self.invalidate_prepared(owner);
        let entry = self.warm.remove(owner)?;
        self.by_last_use.remove(&(entry.indexed_use, owner.random));
        Some((entry.context, entry.last_use))
    }

    fn insert_warm(&mut self, owner: &ObjectId, context: &ObjectId, now: u64) {
        if let Some(row) = self.warm.get_mut(owner) {
            if &row.context != context {
                row.context.clone_from(context);
            }
            row.last_use = row.last_use.max(now);
        } else {
            self.warm.insert(
                owner.clone(),
                WarmImage {
                    context: context.clone(),
                    last_use: now,
                    indexed_use: now,
                },
            );
            self.by_last_use.insert((now, owner.random));
        }
    }

    fn start_frame(&mut self, frame: Frame) {
        self.turns.add(&frame);
        self.starting.push(frame);
    }

    fn remove_frame(&mut self, id: &ObjectId) -> Option<Frame> {
        let frame = self.frames.remove(id)?;
        self.turns.remove(&frame);
        Some(frame)
    }

    fn remove_start(&mut self, owner: &ObjectId, event: &ObjectId) -> Option<Frame> {
        let frame = self.take_start(owner, event)?;
        self.turns.remove(&frame);
        Some(frame)
    }

    fn take_start(&mut self, owner: &ObjectId, event: &ObjectId) -> Option<Frame> {
        let index = self.starting.iter().position(|f| {
            &f.owner == owner && f.trigger.as_ref().is_some_and(|e| &e.id == event)
        })?;
        let frame = self.starting.swap_remove(index);
        self.trim_idle_starts();
        Some(frame)
    }

    fn trim_idle_starts(&mut self) {
        if self.starting.is_empty() && self.starting.capacity() > STARTING_RESERVE {
            self.starting.shrink_to(STARTING_RESERVE);
        }
    }

    fn bind(&mut self, owner: &ObjectId, event: &ObjectId, activity: &ObjectId) {
        if let Some(frame) = self.take_start(owner, event) {
            self.frames.insert(activity.clone(), frame);
        }
    }
}

struct OwnerShard {
    rows: Profiled<OwnerState>,
    has_frames: core::sync::atomic::AtomicBool,
    has_prepared: core::sync::atomic::AtomicBool,
}

impl OwnerShard {
    fn update<R>(&self, state: &mut OwnerState, f: impl FnOnce(&mut OwnerState) -> R) -> R {
        use core::sync::atomic::Ordering::{Relaxed, Release};
        let result = f(state);
        let has_frames = !state.frames.is_empty() || !state.starting.is_empty();
        let prepared = state.prepared.as_ref().is_some_and(|w| w.frame.is_some());
        if self.has_frames.load(Relaxed) != has_frames {
            self.has_frames.store(has_frames, Release);
        }
        if self.has_prepared.load(Relaxed) != prepared {
            self.has_prepared.store(prepared, Release);
        }
        result
    }
}

impl Locked<OwnerState> for OwnerShard {
    fn with<R>(&self, f: impl FnOnce(&mut OwnerState) -> R) -> R {
        self.rows.with(|s| self.update(s, f))
    }
    fn try_with<R>(&self, f: impl FnOnce(&mut OwnerState) -> R) -> Option<R> {
        self.rows.try_with(|s| self.update(s, f))
    }
}

struct Host {
    idle_pager: Option<Arc<dyn iface_object::AgentPaging>>,
    swap_enabled: core::sync::atomic::AtomicBool,
    owners: Box<[OwnerShard]>,
    cleanup_pending: core::sync::atomic::AtomicBool,
    deliveries: admission::Admissions,
    state: Profiled<HostState>,
    events: Arc<dyn Events>,
    entropy: Arc<dyn Entropy>,
}
impl Host {
    fn owner(&self, owner: &ObjectId) -> &OwnerShard {
        &self.owners[iface_event::wake_partition(owner)]
    }

    fn defer<R>(&self, f: impl FnOnce(&mut HostState) -> R) -> R {
        self.state.with(|s| {
            let result = f(s);
            self.cleanup_pending
                .store(true, core::sync::atomic::Ordering::Release);
            result
        })
    }

    fn id(&self, kind: &str) -> Result<ObjectId, PlatformError> {
        ObjectId::generate(kind, self.entropy.as_ref())
    }
    fn program(&self, version: &ObjectVersion) -> Result<Arc<dyn Harness>, RuntimeError> {
        self.state
            .with(|s| {
                s.programs
                    .get(version)
                    .map(|program| program.harness.clone())
            })
            .ok_or(RuntimeError::UnknownProgram)
    }
}

pub struct Runtime {
    direct_counts: direct::Counts,
    direct_wakes: core::sync::atomic::AtomicBool,
    reads_pending: core::sync::atomic::AtomicBool,
    reader: ThreadLock<Option<Arc<prefetch::Reader>>>,
    delivery_reads: core::sync::atomic::AtomicBool,
    host: Arc<Host>,
    services: Services,
    lifecycle: Option<Lifecycle>,
    environments: ThreadLock<Option<alloc::sync::Weak<dyn iface_environment::Environments>>>,
    publication_wait:
        ThreadLock<Option<alloc::sync::Weak<dyn iface_event::ActivityPublicationWait>>>,
}

impl iface_object::AgentResourceOwners for Runtime {
    fn on_retirement(&self, release: Arc<dyn Fn(&ObjectId) + Send + Sync>) {
        self.host.state.with(|s| s.resource_releases.push(release));
    }

    fn register_resource_counter(&self, counter: iface_object::ResourceCounter) {
        self.host.state.with(|s| Arc::make_mut(&mut s.resource_counters).push(counter));
    }

    fn is_live(&self, agent: &ObjectId) -> bool {
        self.host.owner(agent).with(|s| s.live.contains(agent))
    }
}

impl Runtime {
    /// Storage holds versioned agent objects. A volatile store starts empty on each boot.
    pub fn install(
        services: Services,
        storage: Box<dyn TypeProvider>,
    ) -> Result<Arc<Self>, RuntimeError> {
        Self::install_with(services, storage, None)
    }
    pub fn install_with(
        services: Services,
        storage: Box<dyn TypeProvider>,
        lifecycle: Option<Lifecycle>,
    ) -> Result<Arc<Self>, RuntimeError> {
        if storage.kind() != AGENT_KIND {
            return Err(ObjectError::UnknownType.into());
        }
        let host = Arc::new(Host {
            idle_pager: lifecycle.as_ref().map(|l| l.pager.clone()),
            swap_enabled: true.into(),
            // Construct one shard at a time in the heap allocation. Building
            // the whole array on the boot stack also copies every inline frame.
            owners: (0..iface_event::WAKE_PARTITIONS)
                .map(|_| OwnerShard {
                    rows: Profiled::new(
                        Layer::Frames,
                        OwnerState {
                            starting: Vec::with_capacity(STARTING_RESERVE),
                            ..OwnerState::default()
                        },
                    ),
                    has_frames: false.into(),
                    has_prepared: false.into(),
                })
                .collect(),
            cleanup_pending: false.into(),
            deliveries: admission::Admissions::new(),
            state: Profiled::new(Layer::HostState, HostState::default()),
            events: services.events.clone(),
            entropy: services.entropy.clone(),
        });
        let graph = services.activities.agent_subscriptions();
        let provider = AgentType {
            graph: graph.clone(),
            storage,
            host: host.clone(),
            cleanup_pager: lifecycle.is_some(),
        };
        let existing = provider.list()?;
        let mut added = Vec::new();
        let registration = (|| {
            for revision in existing {
                if !services.events.subscriptions(&revision.id).iter().any(|s| {
                    *s == iface_event::Subscription::messages_to(s.id.clone(), revision.id.clone())
                }) {
                    added.push(provider.subscribe(&revision.id)?);
                }
                if let Some(g) = &graph {
                    g.register_owner(revision.id.random, true);
                }
                host.owner(&revision.id)
                    .with(|s| s.live.insert(&revision.id));
            }
            services.objects.register(Box::new(provider))?;
            Ok::<(), RuntimeError>(())
        })();
        if let Err(err) = registration {
            for id in added {
                let _ = services.events.unsubscribe(&id);
            }
            return Err(err);
        }
        let activities = Arc::downgrade(&services.activities);
        let event_waiters = activities.clone();
        services
            .events
            .set_source_wait_listener(Arc::new(move |wait| {
                if let Some(dispatcher) = event_waiters.upgrade() {
                    dispatcher.interrupt_wait(
                        &wait.activity,
                        &iface_activity::WaitCondition::EventSources(wait.clone()),
                    );
                }
            }));
        services.events.set_match_batch_interest(
            services.activities.subscription_wait_interest(),
            Arc::new(move |subscriptions| {
                if let Some(activities) = activities.upgrade() {
                    activities.signal_subscriptions(subscriptions);
                }
            }),
        );
        let runtime = Arc::new(Self {
            direct_counts: Default::default(),
            reads_pending: false.into(),
            direct_wakes: false.into(),
            reader: ThreadLock::new(None),
            delivery_reads: core::sync::atomic::AtomicBool::new(false),
            host,
            services,
            lifecycle,
            environments: ThreadLock::new(None),
            publication_wait: ThreadLock::new(None),
        });
        let targets: Arc<dyn iface_event::capacity::WaitTargets> = runtime.clone();
        runtime.services.events.set_capacity_wait_targets(Arc::downgrade(&targets));
        Ok(runtime)
    }

    pub fn register_harness(
        &self,
        version: &ObjectVersion,
        harness: Arc<dyn Harness>,
    ) -> Result<(), RuntimeError> {
        self.register_wake_inputs(version, harness, iface_event::WakeInputs::Single)
    }

    pub fn attach_publication_wait(
        &self,
        wait: alloc::sync::Weak<dyn iface_event::ActivityPublicationWait>,
    ) {
        if let Some(graph) = self.services.activities.agent_subscriptions() {
            graph.set_call_index(wait.clone());
        }
        self.publication_wait.with(|slot| *slot = Some(wait));
    }

    pub fn register_wake_inputs(
        &self,
        version: &ObjectVersion,
        harness: Arc<dyn Harness>,
        inputs: iface_event::WakeInputs,
    ) -> Result<(), RuntimeError> {
        let current = self.services.objects.weak_version(version);
        self.host.state.with(|s| {
            if s.programs.contains_key(version) {
                return Err(ObjectError::AlreadyExists.into());
            }
            self.services.activities.bind_program_category(
                version, iface_activity::ExecutorClass::HARNESS.category,
            )?;
            Arc::make_mut(&mut s.programs).insert(
                version.clone(),
                Arc::new(RegisteredProgram {
                    harness,
                    inputs,
                    current,
                }),
            );
            for shard in &self.host.owners {
                shard.with(|owner| owner.programs = s.programs.clone());
            }
            Ok(())
        })
    }
    pub fn create(&self, spec: AgentSpec) -> Result<ObjectId, RuntimeError> {
        let trace = self.turn_probe().map(|p| (p, spec.context.clone()));
        let owner = self.services.objects.create(AGENT_KIND, spec.encode())?.id;
        if let Some((p, context)) = trace {
            let t = p.now_ns();
            p.span("owner", &owner, Some(&context), t, t, 0);
        }
        Ok(owner)
    }

    fn turn_probe(&self) -> Option<&dyn iface_object::TurnProbe> {
        self.lifecycle.as_ref()?.pager.paging_probe()?.turns()
    }
    pub fn delete(&self, owner: &ObjectId) -> Result<(), RuntimeError> {
        if owner.kind != AGENT_KIND {
            return Err(ObjectError::UnknownType.into());
        }
        let deleted = self.services.objects.delete(owner);
        self.reap_deleted()?;
        Ok(deleted?)
    }

    /// Cancel activities after the provider callback leaves the object-management lock so state-event handlers can reenter.
    pub fn reap_deleted(&self) -> Result<(), RuntimeError> {
        if !self
            .host
            .cleanup_pending
            .load(core::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let retired = self.host.state.with(|s| {
            if s.retired_resource_owners.is_empty() {
                None
            } else {
                s.resource_batches_in_flight += 1;
                Some((core::mem::take(&mut s.retired_resource_owners), s.resource_releases.clone()))
            }
        });
        if let Some((owners, releases)) = retired {
            for owner in owners {
                for release in &releases {
                    release(&owner);
                }
            }
            self.host.state.with(|s| s.resource_batches_in_flight -= 1);
        }
        while let Some(id) = self.host.state.with(|s| s.cleanup.pop_front()) {
            if let Err(e) = self.services.objects.delete(&id)
                && e != ObjectError::NotFound
            {
                self.host.defer(|s| s.cleanup.push_front(id));
                return Err(e.into());
            }
        }
        while let Some(owner) = self.host.state.with(|s| s.retired.pop_front()) {
            if let Err(err) = self.services.events.retire_owner(&owner) {
                self.host.defer(|s| s.retired.push_front(owner));
                return Err(err.into());
            }
        }
        while let Some(id) = self.host.state.with(|s| s.cancel.pop_front()) {
            if let Err(err) = self.services.activities.cancel(&id)
                && err != ActivityError::Unknown
            {
                self.host.defer(|s| s.cancel.push_front(id));
                return Err(err.into());
            }
        }
        if let Some(lifecycle) = &self.lifecycle {
            let mut images = self
                .host
                .state
                .with(|s| core::mem::take(&mut s.deleted_images));
            while let Some(id) = images.pop_first() {
                if let Err(error) = lifecycle.pager.discard(&id, (lifecycle.current_cpu)()) {
                    self.host.defer(|s| {
                        s.deleted_images.insert(id);
                    });
                    if error != ObjectError::Conflict {
                        self.host.defer(|s| s.deleted_images.append(&mut images));
                        return Err(error.into());
                    }
                }
            }
        }
        self.host.state.with(|s| {
            self.host.cleanup_pending.store(
                !(s.resource_batches_in_flight == 0
                    && s.retired_resource_owners.is_empty()
                    && s.cleanup.is_empty()
                    && s.retired.is_empty()
                    && s.cancel.is_empty()
                    && s.deleted_images.is_empty()),
                core::sync::atomic::Ordering::Release,
            );
        });
        Ok(())
    }
    pub fn active_count(&self, owner: &ObjectId) -> usize {
        self.host
            .owner(owner)
            .with(|s| s.turns.for_owner(owner).frames)
    }

    fn resume_parked_wake(&self, owner: &ObjectId, next: Option<admission::Receipt>) {
        if let Some(receipt) = next {
            self.host.deliveries.resume(receipt, || {
                self.host.owner(owner).with(|s| s.live.contains(owner))
            });
        }
    }
    /// The dispatcher calls this after the last carrier leaves the activity.
    pub fn harness_terminated(&self, activity: &iface_activity::Activity) {
        let _ = self
            .services
            .activities
            .release(&activity.id, release_when_finished(activity));
        let owner = &activity.start.agent;
        let shard = self.host.owner(owner);
        if !shard.has_frames.load(core::sync::atomic::Ordering::Acquire) {
            return;
        }
        let prepare_wakes = self
            .direct_wakes
            .load(core::sync::atomic::Ordering::Relaxed)
            || self.services.activities.manual_claims_enabled();
        let ended = shard.with(|s| {
            let frame = s.remove_frame(&activity.id).or_else(|| {
                // Cancellation can win between Activities::create and bind.
                let cause = activity.start.cause.as_ref()?;
                s.remove_start(owner, cause)
            })?;
            s.touch_warm(owner, self.services.clock.now_ns());
            let next = s.next_wake_after_root(owner);
            let prepare = if prepare_wakes
                && frame.wake_root
                && frame.wake_inputs == iface_event::WakeInputs::Single
                && s.last_finished.replace(owner.random) == Some(owner.random)
                && !s.preparing
            {
                s.preparing = true;
                Some((s.revision, s.prepared.take()))
            } else {
                None
            };
            Some((frame, next, prepare))
        });
        // A frame can own a wake permit whose destructor calls the receiver.
        if let Some((frame, next, prepare)) = ended {
            self.resume_parked_wake(owner, next);
            if let Some((revision, retired)) = prepare {
                self.prepare_next_wake(activity, frame, revision, retired);
            }
        }
    }

    // Cancellation can precede the terminal callback while a carrier is running.
    fn activity_ended(&self, id: &ObjectId) -> bool {
        match self.services.activities.get_shared(id) {
            Ok(activity) => matches!(activity.state, iface_activity::State::Ended(_)),
            Err(ActivityError::Unknown) => true,
            Err(_) => false,
        }
    }

    pub fn send(
        &self,
        source: &ObjectId,
        target: &ObjectId,
        cause: Option<Cause>,
        content: Value,
    ) -> Result<ObjectId, RuntimeError> {
        let event = self.message_event(source, target, cause, content)?;
        let id = event.id.clone();
        let candidates = self.services.events.publish(event)?;
        if !candidates.is_empty() {
            (self.services.semantic_candidates)(candidates);
        }
        Ok(id)
    }

    fn message_event(
        &self,
        source: &ObjectId,
        target: &ObjectId,
        cause: Option<Cause>,
        content: Value,
    ) -> Result<Event, RuntimeError> {
        if !self.host.owner(target).with(|s| s.live.contains(target)) {
            return Err(ObjectError::NotFound.into());
        }
        Ok(Event {
            id: self.host.id("event")?,
            kind: MESSAGE_KIND.into(),
            source: source.clone(),
            related: vec![target.clone()],
            time_ns: self.services.clock.now_ns(),
            cause,
            attributes: Vec::new(),
            content,
        })
    }

    /// Claim one wake and create one activity. On failure, retry the event before claiming the next one.
    pub fn wake_one(&self) -> Result<Option<ObjectId>, RuntimeError> {
        if self.services.activities.manual_claims_enabled()
            && let Some(lifecycle) = &self.lifecycle
        {
            self.reap_deleted()?;
            let cpu = (lifecycle.current_cpu)() as usize;
            let start = cpu.wrapping_mul(iface_event::WAKE_PARTITIONS / 2 + 1)
                % iface_event::WAKE_PARTITIONS;
            if let Some(lane) = self.services.events.oldest_partition(start, 0)
                && self.host.owners[lane]
                    .has_prepared
                    .load(core::sync::atomic::Ordering::Acquire)
            {
                let mut dispatch = None;
                if self.try_transfer_wake(lane, iface_activity::WakeConsumer::Manual, &mut dispatch)
                {
                    return Ok(dispatch.map(|(_, id)| id));
                }
            }
        }
        self.wake_one_with(|_, _| {})
    }

    /// Observe the admitted recipient outside the delivery and host locks.
    pub fn wake_one_with(
        &self,
        mut received: impl FnMut(&ObjectId, &Event),
    ) -> Result<Option<ObjectId>, RuntimeError> {
        self.receive(
            false,
            |owner, event, _, _| received(owner, event),
            |id| self.services.activities.delegate_to_executor(id),
        )
    }

    /// Admit and execute independently. A ready resumption can run without a new
    /// receipt, and another CPU may already have taken an activity we admitted.
    pub fn service_carrier(
        &self,
        cpu: iface_platform::CpuId,
        mut observer: Option<&mut dyn FnMut(ObjectId, u64, u64)>,
    ) -> Result<(usize, usize), RuntimeError> {
        let mut admitted = 0;
        let mut executed = 0;
        // Check the inbox between every pair of steps. Independent deadline
        // carriers handle timers while a busy carrier uses its eight-step turn.
        for _ in 0..8 {
            let mut claimed = None;
            let mut timing = (0, 0);
            let next = self.receive(
                observer.is_some(),
                |_, _, requested, locked| {
                    timing = (requested, locked);
                },
                |id| {
                    // This carrier is already running. Claim the oldest eligible
                    // activity before submitting any newly bound work. Delegation
                    // still arms later resumptions when we claimed this very ID.
                    claimed = self.services.activities.claim_and_delegate(id, cpu);
                },
            )?;
            if let Some(id) = next.as_ref() {
                admitted += 1;
                if let Some(report) = observer.as_deref_mut() {
                    report(id.clone(), timing.0, timing.1);
                }
            } else {
                claimed = self.services.activities.next_shared(cpu);
            }
            if let Some(activity) = claimed {
                contention::execution(cpu, || self.services.activities.execute(&activity))
                    .map_err(RuntimeError::Failed)?;
                executed += 1;
            } else if next.is_none() {
                break;
            }
        }
        Ok((admitted, executed))
    }

    fn receive(
        &self,
        timed: bool,
        mut received: impl FnMut(&ObjectId, &Event, u64, u64),
        mut bound: impl FnMut(&ObjectId),
    ) -> Result<Option<ObjectId>, RuntimeError> {
        let clock = timed.then(|| self.services.clock.as_ref());
        let requested = clock.map_or(0, Clock::now_ns);
        self.reap_deleted()?;
        let mut blocked = BTreeSet::new();
        while let Ok(receipt) = self.reserve_wake(clock, &mut blocked) {
            received(&receipt.owner, &receipt.event, requested, receipt.locked);
            let owner = receipt.owner.clone();
            match self.activate_reserved(receipt, &mut bound) {
                Err(RuntimeError::Object(ObjectError::Conflict)) => {
                    blocked.insert(Arc::unwrap_or_clone(owner));
                }
                Ok(None) => {}
                other => return other,
            }
        }
        Ok(None)
    }

    fn reserve_wake(
        &self,
        clock: Option<&dyn Clock>,
        blocked: &mut BTreeSet<ObjectId>,
    ) -> Result<admission::Receipt, admission::Miss> {
        loop {
            let cpu = self
                .lifecycle
                .as_ref()
                .map_or(0, |l| (l.current_cpu)() as usize);
            let probe = self.turn_probe();
            let claim_start = probe.map_or(0, |p| p.now_ns());
            let receipt = self.host.deliveries.claim(
                self.services.events.as_ref(), blocked, cpu, clock,
            )?;
            let owner = &receipt.owner;
            if let Some(p) = probe {
                p.span(
                    "receive",
                    &receipt.event.id,
                    Some(owner),
                    claim_start,
                    p.now_ns(),
                    0,
                );
            }
            let shard = self.host.owner(owner);
            // The receipt already reserves this owner. A partition with no
            // starting or bound frames has no earlier wake root to park behind.
            if !shard.has_frames.load(core::sync::atomic::Ordering::Acquire) {
                return Ok(receipt);
            }
            let available = shard.with(|s| {
                if s.wake_root_busy(&receipt.owner) {
                    // Only a parked root needs owned keys in both indexes.
                    blocked.insert((*receipt.owner).clone());
                    let previous = s.parked_wakes.insert((*receipt.owner).clone(), receipt);
                    debug_assert!(previous.is_none(), "two admissions reserved the same owner");
                    None
                } else {
                    Some(receipt)
                }
            });
            if let Some(receipt) = available {
                return Ok(receipt);
            }
        }
    }

    fn activate_reserved(
        &self,
        mut receipt: admission::Receipt,
        bound: &mut impl FnMut(&ObjectId),
    ) -> Result<Option<ObjectId>, RuntimeError> {
        let owner = receipt.owner.clone();
        let event = receipt.event.clone();
        let activation =
            iface_object::TurnSpan::start(self.turn_probe(), "wake", &event.id, Some(&owner));
        let result = self.activate(&owner, &event, &mut receipt, bound);
        drop(activation);
        self.host.deliveries.finish(receipt, result.is_err(), || {
            self.host.owner(&owner).with(|s| s.live.contains(&owner))
        });
        if result.is_err() {
            let next = self
                .host
                .owner(&owner)
                .with(|s| s.next_wake_after_root(&owner));
            self.resume_parked_wake(&owner, next);
        }
        result
    }

    fn activate(
        &self,
        owner: &ObjectId,
        event: &Arc<Event>,
        receipt: &mut admission::Receipt,
        bound: &mut impl FnMut(&ObjectId),
    ) -> Result<Option<ObjectId>, RuntimeError> {
        let missing = || {
            if self
                .host
                .owner(owner)
                .with(|state| state.live.contains(owner))
            {
                Err(RuntimeError::Object(ObjectError::Conflict))
            } else {
                Ok(None)
            }
        };
        let image = if self.lifecycle.is_some() {
            match self.image(owner) {
                Err(RuntimeError::Object(ObjectError::NotFound))
                | Err(RuntimeError::ObjectAt {
                    error: ObjectError::NotFound,
                    ..
                }) => return missing(),
                other => Some(other?),
            }
        } else {
            None
        };
        let spec = match image.as_ref().map_or_else(
            || self.description(owner),
            |i| Ok(AgentSpec::decode(&i.agent.data)?),
        ) {
            Err(RuntimeError::Object(ObjectError::NotFound))
            | Err(RuntimeError::ObjectAt {
                error: ObjectError::NotFound,
                ..
            }) => return missing(),
            result => result?,
        };
        let admitted = self
            .host
            .owner(owner)
            .with(|s| -> Result<_, RuntimeError> {
                let program = s
                    .programs
                    .get(&spec.program)
                    .cloned()
                    .ok_or(RuntimeError::UnknownProgram)?;
                if !s.live.contains(owner) {
                    return Ok(None);
                }
                let wake_inputs = program.inputs;
                // An ordinary activation supersedes any unusable preparation.
                s.invalidate_prepared(owner);
                s.start_frame(Frame {
                    wake_root: true,
                    owner: owner.clone(),
                    context: spec.context,
                    wake_inputs,
                    batch_permit: if wake_inputs == iface_event::WakeInputs::Batch {
                        receipt.batch_permit()
                    } else {
                        None
                    },
                    harness: program.harness.clone(),
                    trigger: Some(event.clone()),
                    results: Vec::new(),
                    pending_calls: None,
                    step: 0,
                    executing: false,
                    waiting_on: None,
                });
                Ok(Some(program))
            })?;
        let Some(program) = admitted else {
            return Ok(None);
        };
        let create = iface_object::TurnSpan::start(self.turn_probe(), "create", &event.id, None);
        let start = Start {
            agent: owner.clone(),
            program: spec.program,
            environment: spec.environment,
            input: None,
            parent: None,
            cause: Some(event.id.clone()),
            resume: ResumeState::System {
                step: 0,
                saved: Vec::new(),
            },
        };
        let turn_slot: iface_activity::ActivityAttachment =
            Arc::new(iface_harness::TurnSlot::default());
        let program_pin = match program.pin(self.services.objects.as_ref(), &start.program) {
            Ok(pin) => pin,
            Err(error) => {
                self.host
                    .owner(owner)
                    .with(|s| s.remove_start(owner, &event.id));
                return Err(error.into());
            }
        };
        let attachments = alloc::vec![turn_slot, program_pin];
        let result = self
            .services
            .activities
            .create_with_attachments(start, attachments);
        drop(create);
        let id = match result {
            Ok(id) => id,
            Err(err) => {
                self.host
                    .owner(owner)
                    .with(|s| s.remove_start(owner, &event.id));
                return Err(err.into());
            }
        };
        let live = self.host.owner(owner).with(|s| {
            s.bind(owner, &event.id, &id);
            s.live.contains(owner)
        });
        if !live {
            self.host.defer(|s| s.cancel.push_back(id.clone()));
            self.reap_deleted()?;
            return Ok(None);
        }
        bound(&id);
        if let Some(l) = &self.lifecycle
            && let Some(sample) = self.wake_sample(l, owner, &id, event)
        {
            l.measurements.record_fixed(sample);
        }
        Ok(Some(id))
    }

    fn wake_sample(
        &self,
        lifecycle: &Lifecycle,
        owner: &ObjectId,
        activity: &ObjectId,
        event: &Event,
    ) -> Option<iface_measure::FixedRecord> {
        use iface_measure::{FixedRecord, TraceId};
        if !lifecycle.measurements.enabled() {
            return None;
        }
        let time_ns = self.services.clock.now_ns();
        Some(FixedRecord {
            time_ns,
            cpu: (lifecycle.current_cpu)(),
            kind: "agent.wake.latency",
            object: Some(TraceId::from_object(owner)),
            activity: Some(TraceId::from_object(activity)),
            cause: Some(TraceId::from_object(&event.id)),
            value: time_ns.saturating_sub(event.time_ns),
        })
    }
}

impl iface_activity::CarrierService for Runtime {
    fn service_carrier(
        &self,
        cpu: u32,
        admitted: Option<&mut dyn FnMut(ObjectId, u64, u64)>,
    ) -> Result<(usize, usize), String> {
        Runtime::service_carrier(self, cpu, admitted).map_err(|e| format!("{e:?}"))
    }
}

impl iface_harness::HarnessHost for Runtime {
    fn register(&self, program: &ObjectVersion, harness: Arc<dyn Harness>) -> Result<(), String> {
        let inputs = if harness.supports_event_batch() {
            iface_event::WakeInputs::Batch
        } else {
            iface_event::WakeInputs::Single
        };
        self.register_wake_inputs(program, harness, inputs)
            .map_err(|e| format!("{e:?}"))
    }
    fn create(
        &self,
        program: ObjectVersion,
        context: ObjectId,
        environment: ObjectId,
    ) -> Result<ObjectId, String> {
        Runtime::create(
            self,
            AgentSpec {
                program,
                context,
                environment,
                private: vec![],
            },
        )
        .map_err(|e| format!("{e:?}"))
    }
    fn send(
        &self,
        source: &ObjectId,
        recipient: &ObjectId,
        cause: Option<Cause>,
        content: Value,
    ) -> Result<ObjectId, String> {
        Runtime::send(self, source, recipient, cause, content).map_err(|e| format!("{e:?}"))
    }
    fn wake_one(&self) -> Result<Option<ObjectId>, String> {
        match Runtime::wake_one(self) {
            // A pinned image can defer page-in while the event stays queued.
            Err(RuntimeError::Object(ObjectError::Conflict)) => Ok(None),
            result => result.map_err(|e| format!("{e:?}")),
        }
    }
    fn deliver_reply(&self, activity: &ObjectId, reply: Reply) -> Result<(), String> {
        Runtime::deliver_reply(self, activity, reply).map_err(|e| format!("{e:?}"))
    }
}

impl KernelInterface for Runtime {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let result = match (call.name.as_str(), call.arguments.as_slice()) {
            (
                CREATE,
                [
                    Value::Object(program),
                    Value::U64(version),
                    Value::Object(context),
                    Value::Object(environment),
                    resources @ ..,
                ],
            ) => {
                let private = resources
                    .iter()
                    .map(|v| match v {
                        Value::Object(id) => Ok(id.clone()),
                        _ => Err(CallError::InvalidArguments),
                    })
                    .collect::<Result<_, _>>()?;
                self.create(AgentSpec {
                    program: ObjectVersion {
                        id: program.clone(),
                        version: *version,
                    },
                    context: context.clone(),
                    environment: environment.clone(),
                    private,
                })
                .map(|id| vec![Value::Object(id)])
            }
            (DELETE, [Value::Object(owner)]) => self.delete(owner).map(|()| Vec::new()),
            (iface_kernel::AGENT_FORK, [Value::Object(parent)]) => {
                self.fork(parent).map(|id| vec![Value::Object(id)])
            }
            (SEND, [Value::Object(target), content]) => {
                let event = self
                    .message_event(
                        &caller.agent,
                        target,
                        Some(Cause::Activity(caller.activity.clone())),
                        content.clone(),
                    )
                    .map_err(|e| CallError::Failed(format!("{e:?}")))?;
                match self
                    .services
                    .events
                    .publish_activity(&event, None)
                    .map_err(|e| CallError::Failed(format!("{e:?}")))?
                {
                    iface_event::ActivityPublication::Published(candidates) => {
                        if !candidates.is_empty() {
                            (self.services.semantic_candidates)(candidates);
                        }
                        return Ok(CallOutcome::Returned(vec![Value::Object(event.id)]));
                    }
                    iface_event::ActivityPublication::AtCapacity => {
                        return self
                            .publication_wait
                            .with(|slot| slot.as_ref()?.upgrade())
                            .ok_or(CallError::UnknownInterface)?
                            .wait_to_publish(
                                caller,
                                event,
                                Some(self.services.semantic_candidates.clone()),
                            );
                    }
                }
            }
            (CREATE | DELETE | SEND | iface_kernel::AGENT_FORK, _) => {
                return Err(CallError::InvalidArguments);
            }
            _ => return self.services.interfaces.invoke(caller, call),
        };
        result
            .map(CallOutcome::Returned)
            .map_err(|err| CallError::Failed(format!("{err:?}")))
    }
}
