use super::{id, std::sync::Mutex};
use crate::{EnvironmentComponent, EnvironmentServices, EnvironmentState};
use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_activity::{
    Activities, Activity, ActivityError, EndState, ResumeState, ScheduleHint, Start, State,
    WaitCondition, WaitGraph,
};
use iface_event::{Candidate, Delivery, Event, EventError, Events, Subscription};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface};
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
    Objects, TypeProvider, VersionHandle,
};
use iface_platform::{Clock, Entropy, Locked, PlatformError};

#[derive(Default)]
pub(super) struct MemoryStore {
    records: Mutex<BTreeMap<ObjectId, Vec<Option<Arc<ObjectData>>>>>,
    pub(super) last_immutable: Mutex<Option<Arc<dyn iface_object::ImmutableRegionBytes>>>,
    lists: AtomicU64,
    pub(super) paging_bytes: AtomicU64,
    pub(super) retained_reads: Arc<AtomicU64>,
    pub(super) after_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(super) before_delete: Mutex<Option<Box<dyn FnOnce() -> Result<(), ObjectError> + Send>>>,
}

impl MemoryStore {
    fn row(&self, id: &ObjectId, version: Option<u64>) -> Result<(u64, Arc<ObjectData>), ObjectError> {
        let records = self.records.lock().unwrap();
        let versions = records.get(id).ok_or(ObjectError::NotFound)?;
        let version = version.unwrap_or(versions.len() as u64);
        let row = version.checked_sub(1)
            .and_then(|v| usize::try_from(v).ok())
            .and_then(|v| versions.get(v))
            .and_then(Option::as_ref)
            .ok_or(ObjectError::NotFound)?;
        Ok((version, row.clone()))
    }

    pub(super) fn collect(&self) {
        for versions in self.records.lock().unwrap().values_mut() {
            let old = versions.len().saturating_sub(2);
            for row in &mut versions[..old] {
                if row.as_ref().is_some_and(|data| Arc::strong_count(data) == 1) {
                    *row = None;
                }
            }
        }
    }
}

impl ObjectStore for MemoryStore {
    fn write_immutable_region(
        &self, id: &ObjectId, source: Arc<dyn iface_object::ImmutableRegionBytes>, refs: Vec<iface_object::Reference>,
    ) -> Result<u64, ObjectError> {
        let data = ObjectData::try_copy_parts(source.as_bytes(), source.reference_prefix(), &refs)?;
        let version = self.write(id, data)?;
        *self.last_immutable.lock().unwrap() = Some(source);
        Ok(version)
    }
    fn write(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        let mut records = self.records.lock().unwrap();
        let versions = records.entry(id.clone()).or_default();
        versions.push(Some(Arc::new(data)));
        Ok(versions.len() as u64)
    }
    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        let (version, data) = self.row(id, version)?;
        let hook = self.after_read.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data: (*data).clone(),
        })
    }
    fn region_source(&self, revision: &ObjectVersion) -> Result<Option<ObjectVersion>, ObjectError> {
        let (_, row) = self.row(&revision.id, Some(revision.version))?;
        if row.references.is_empty() {
            Ok(None)
        } else {
            crate::region::source_revision(&row).map(Some).map_err(|_| ObjectError::InvalidData)
        }
    }
    fn read_for_paging(&self, revision: &ObjectVersion) -> Result<ObjectRecord, ObjectError> {
        let row = self.read(&revision.id, Some(revision.version))?;
        self.paging_bytes.fetch_add(row.data.bytes.len() as u64, Ordering::Relaxed);
        Ok(row)
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        let (_, data) = self.row(&revision.id, Some(revision.version))?;
        let revision = revision.clone();
        let reads = self.retained_reads.clone();
        Ok(VersionHandle::new(revision.clone(), move || {
            reads.fetch_add(1, Ordering::Relaxed);
            Ok(ObjectRecord {
                revision: revision.clone(),
                data: (*data).clone(),
            })
        }))
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        let hook = self.before_delete.lock().unwrap().take();
        if let Some(hook) = hook {
            hook()?;
        }
        self.records
            .lock()
            .unwrap()
            .remove(id)
            .map(drop)
            .ok_or(ObjectError::NotFound)
    }
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.lists.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id.kind == kind)
            .map(|(id, versions)| ObjectVersion {
                id: id.clone(),
                version: versions.len() as u64,
            })
            .collect())
    }
    fn put_block(&self, _: &[u8]) -> Result<ContentHash, ObjectError> {
        unreachable!()
    }
    fn get_block(&self, _: ContentHash) -> Result<Vec<u8>, ObjectError> {
        unreachable!()
    }
}

#[derive(Default)]
pub(super) struct MemoryObjects {
    plain: Arc<MemoryStore>,
    providers: Mutex<BTreeMap<String, Arc<dyn TypeProvider>>>,
    next: AtomicU64,
    pub(super) reads: AtomicU64,
    pub(super) lists: AtomicU64,
    pub(super) full_env_updates: AtomicU64,
    pub(super) full_env_bytes: AtomicU64,
    pub(super) suffix_updates: AtomicU64,
    pub(super) next_suffix_error: Mutex<Option<ObjectError>>,
    pub(super) before_conditional_update: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(super) fail_create: Mutex<Option<String>>,
}

impl MemoryObjects {
    fn provider(&self, kind: &str) -> Option<Arc<dyn TypeProvider>> {
        self.providers.lock().unwrap().get(kind).cloned()
    }
}

impl Objects for MemoryObjects {
    fn register(&self, provider: Box<dyn TypeProvider>) -> Result<(), ObjectError> {
        let mut providers = self.providers.lock().unwrap();
        if providers.contains_key(provider.kind()) {
            return Err(ObjectError::AlreadyExists);
        }
        providers.insert(provider.kind().into(), provider.into());
        Ok(())
    }
    fn create(&self, kind: &str, data: ObjectData) -> Result<ObjectVersion, ObjectError> {
        let mut fail = self.fail_create.lock().unwrap();
        if fail.as_deref() == Some(kind) {
            *fail = None;
            return Err(ObjectError::Storage);
        }
        drop(fail);
        let id = id(kind, self.next.fetch_add(1, Ordering::Relaxed).into());
        let version = match self.provider(kind) {
            Some(p) => p.create(&id, data)?,
            None => self.plain.write(&id, data)?,
        };
        Ok(ObjectVersion { id, version })
    }
    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        match self.provider(&id.kind) {
            Some(p) => p.read(id, version),
            None => self.plain.read(id, version),
        }
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        match self.provider(&revision.id.kind) {
            Some(p) => p.retain_version(revision),
            None => self.plain.retain_version(revision),
        }
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
        match self.provider(&id.kind) {
            Some(p) => p.update(id, data),
            None => {
                self.plain.read(id, None)?;
                self.plain.write(id, data)
            }
        }
    }
    fn update_if_version(
        &self,
        id: &ObjectId,
        expected: u64,
        data: ObjectData,
    ) -> Result<u64, ObjectError> {
        if id.kind == crate::ENVIRONMENT_KIND {
            self.full_env_updates.fetch_add(1, Ordering::Relaxed);
            self.full_env_bytes.fetch_add(data.bytes.len() as u64, Ordering::Relaxed);
        }
        let hook = self.before_conditional_update.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let p = self.provider(&id.kind);
        let current = match &p {
            Some(p) => p.read(id, None)?,
            None => self.plain.read(id, None)?,
        };
        if current.revision.version != expected {
            return Err(ObjectError::Conflict);
        }
        match p {
            Some(p) => p.update(id, data),
            None => self.plain.write(id, data),
        }
    }
    fn replace_reference_suffix(
        &self, id: &ObjectId, expected: u64, refs: Vec<iface_object::Reference>,
    ) -> Result<u64, ObjectError> {
        if let Some(error) = self.next_suffix_error.lock().unwrap().take() {
            return Err(error);
        }
        let version = self.provider(&id.kind).ok_or(ObjectError::Unsupported)?.replace_reference_suffix(id, expected, refs)?;
        self.suffix_updates.fetch_add(1, Ordering::Relaxed);
        Ok(version)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        match self.provider(&id.kind) {
            Some(p) => p.delete(id),
            None => self.plain.delete(id),
        }
    }
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.lists.fetch_add(1, Ordering::Relaxed);
        match self.provider(kind) {
            Some(p) => p.list(),
            None => self.plain.list(kind),
        }
    }
}

pub(super) struct HostLock<T>(Mutex<T>, Arc<core::sync::atomic::AtomicUsize>);
impl<T> Locked<T> for HostLock<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.1.fetch_add(1, Ordering::Relaxed);
        f(&mut self.0.lock().unwrap())
    }
}

#[derive(Default)]
pub(super) struct Published {
    subscriptions: Mutex<BTreeMap<ObjectId, Subscription>>,
    pub(super) events: Mutex<Vec<Event>>,
    pub(super) attempts: Mutex<Vec<ObjectId>>,
    pub(super) fail_next: AtomicBool,
    pub(super) before_publish_failure: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(super) at_capacity: AtomicBool,
    pub(super) capacity_watch: Mutex<Option<alloc::sync::Weak<dyn Fn() + Send + Sync>>>,
    pub(super) inbox: Mutex<Vec<Event>>,
    pub(super) inbox_overflow: AtomicBool,
    pub(super) drains: core::sync::atomic::AtomicUsize,
}
impl Events for Published {
    fn publish_activity(&self, event: &Event, capacity: Option<&iface_event::CapacityNotice>)
        -> Result<iface_event::ActivityPublication, EventError>
    {
        if self.at_capacity.load(Ordering::Relaxed) {
            if let Some(watch) = capacity {
                *self.capacity_watch.lock().unwrap() = Some(Arc::downgrade(watch));
            }
            return Ok(iface_event::ActivityPublication::AtCapacity);
        }
        self.publish(event.clone()).map(iface_event::ActivityPublication::Published)
    }

    fn publish(&self, event: Event) -> Result<Vec<Candidate>, EventError> {
        self.attempts.lock().unwrap().push(event.id.clone());
        if self.fail_next.swap(false, Ordering::Relaxed) {
            let notify = self.before_publish_failure.lock().unwrap().take();
            if let Some(notify) = notify {
                notify();
            }
            return Err(EventError::Exhausted);
        }
        self.events.lock().unwrap().push(event);
        Ok(Vec::new())
    }
    fn subscribe(&self, sub: Subscription) -> Result<(), EventError> {
        self.subscriptions
            .lock()
            .unwrap()
            .insert(sub.id.clone(), sub);
        Ok(())
    }
    fn unsubscribe(&self, id: &ObjectId) -> Result<(), EventError> {
        self.subscriptions.lock().unwrap().remove(id);
        Ok(())
    }
    fn subscriptions(&self, owner: &ObjectId) -> Vec<Subscription> {
        self.subscriptions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.owner == *owner)
            .cloned()
            .collect()
    }
    fn resolve(&self, _: Candidate, _: bool) -> Result<(), EventError> {
        unreachable!()
    }
    fn has_pending_delivery(&self, _: &ObjectId) -> bool {
        !self.inbox.lock().unwrap().is_empty()
    }
    fn drain_with_overflow(&self, _: &ObjectId, mode: Delivery, limit: usize) -> (Vec<Event>, bool) {
        self.drains.fetch_add(1, Ordering::Relaxed);
        let mut inbox = self.inbox.lock().unwrap();
        let end = inbox.len().min(limit);
        let lost = mode == Delivery::Inbox && limit != 0 && self.inbox_overflow.swap(false, Ordering::Relaxed);
        (inbox.drain(..end).collect(), lost)
    }
    fn remove_owner(&self, _: &ObjectId) {
        unreachable!()
    }
}

#[derive(Default)]
pub(super) struct CallGraph(pub(super) Mutex<Vec<(u128, u128, bool)>>);
impl iface_event::AgentSubscriptions for CallGraph {
    fn route(&self, _: &ObjectId, _: &ObjectId, _: bool) {}
    fn change(&self, publisher: u128, subscriber: u128, added: bool) {
        self.0.lock().unwrap().push((publisher, subscriber, added));
    }
}

#[derive(Default)]
pub(super) struct HostActivities {
    pub(super) graph: Arc<CallGraph>,
    records: Mutex<BTreeMap<ObjectId, Activity>>,
    pub(super) before_wait: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HostActivities {
    pub(super) fn running(&self, id_: &ObjectId, env: &ObjectId, resume: ResumeState) {
        let start = Start {
            agent: id("agent", 1),
            program: ObjectVersion {
                id: id("program", 2),
                version: 1,
            },
            environment: env.clone(),
            input: None,
            cause: None,
            parent: None,
            resume: resume.clone(),
        };
        self.records.lock().unwrap().insert(
            id_.clone(),
            Activity {
                id: id_.clone(),
                start,
                state: State::Running { cpu: 0 },
                resume,
            },
        );
    }
}
impl Activities for HostActivities {
    fn agent_subscriptions(&self) -> Option<Arc<dyn iface_event::AgentSubscriptions>> {
        Some(self.graph.clone())
    }
    fn wait(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        on: WaitCondition,
    ) -> Result<(), ActivityError> {
        let hook = self.before_wait.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let mut records = self.records.lock().unwrap();
        let activity = records.get_mut(id).ok_or(ActivityError::Unknown)?;
        if !matches!(activity.state, State::Running { .. }) {
            return Err(ActivityError::InvalidTransition);
        }
        activity.state = State::Waiting(on);
        activity.resume = resume;
        Ok(())
    }
    fn signal(&self, wait: &WaitCondition) -> Vec<ObjectId> {
        let mut ready = Vec::new();
        for activity in self.records.lock().unwrap().values_mut() {
            if matches!(&activity.state, State::Waiting(condition) if condition == wait) {
                activity.state = State::Ready;
                ready.push(activity.id.clone());
            }
        }
        ready
    }
    fn get(&self, id: &ObjectId) -> Result<Activity, ActivityError> {
        self.records
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(ActivityError::Unknown)
    }
    fn create(&self, _: Start) -> Result<ObjectId, ActivityError> {
        unreachable!()
    }
    fn ready(&self, _: &ObjectId) -> Result<(), ActivityError> {
        unreachable!()
    }
    fn next(&self, _: u32) -> Option<Activity> {
        unreachable!()
    }
    fn finish(&self, _: &ObjectId, _: EndState) -> Result<(), ActivityError> {
        unreachable!()
    }
    fn cancel(&self, id: &ObjectId) -> Result<(), ActivityError> {
        self.records.lock().unwrap().get_mut(id).ok_or(ActivityError::Unknown)?.state = State::Ended(EndState::Cancelled);
        Ok(())
    }
    fn ready_queue(&self) -> Vec<ObjectId> {
        unreachable!()
    }
    fn graph(&self) -> WaitGraph {
        unreachable!()
    }
    fn hint(&self, _: ScheduleHint) -> Result<(), ActivityError> {
        unreachable!()
    }
}

#[derive(Default)]
pub(super) struct Echo(Mutex<Vec<(CallContext, Call)>>);
impl KernelInterface for Echo {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let values = call.arguments.clone();
        self.0.lock().unwrap().push((caller.clone(), call));
        Ok(CallOutcome::Returned(values))
    }
}
impl Echo {
    pub(super) fn calls(&self) -> Vec<(CallContext, Call)> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Platform(AtomicU64);
impl Clock for Platform {
    fn now_ns(&self) -> u64 {
        17
    }
}
impl Entropy for Platform {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        let value = u128::from(self.0.fetch_add(1, Ordering::Relaxed)).to_le_bytes();
        bytes.copy_from_slice(&value);
        Ok(())
    }
}

pub(super) struct Fixture {
    pub(super) env: Arc<EnvironmentComponent<HostLock<EnvironmentState>>>,
    pub(super) registry_locks: Arc<core::sync::atomic::AtomicUsize>,
    pub(super) objects: Arc<MemoryObjects>,
    pub(super) store: Arc<MemoryStore>,
    pub(super) events: Arc<Published>,
    pub(super) activities: Arc<HostActivities>,
    pub(super) kernel: Arc<Echo>,
}

impl Fixture {
    pub(super) fn object(&self, kind: &str, len: usize) -> ObjectId {
        self.objects
            .create(
                kind,
                ObjectData {
                    bytes: alloc::vec![0; len],
                    references: Vec::new(),
                },
            )
            .unwrap()
            .id
    }
    pub(super) fn new() -> Self {
        let store = Arc::new(MemoryStore::default());
        let objects = Arc::new(MemoryObjects {
            plain: store.clone(),
            ..Default::default()
        });
        let events = Arc::new(Published::default());
        let activities = Arc::new(HostActivities::default());
        let kernel = Arc::new(Echo::default());
        let platform = Arc::new(Platform::default());
        let registry_locks = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let env = EnvironmentComponent::register(
            EnvironmentServices {
                objects: objects.clone(),
                store: store.clone(),
                events: events.clone(),
                activities: activities.clone(),
                kernel: kernel.clone(),
                clock: platform.clone(),
                entropy: platform,
            },
            |state| HostLock(Mutex::new(state), registry_locks.clone()),
        )
        .unwrap();
        Self {
            env: Arc::new(env),
            registry_locks,
            objects,
            store,
            events,
            activities,
            kernel,
        }
    }
}

#[test]
fn stored_environment_heads_use_the_requested_row() {
    use iface_environment::Environments;

    let fixture = Fixture::new();
    let env = fixture.env.create().unwrap();
    let file = fixture.object(crate::TRIAL_REGION_KIND, 4);
    let saved = fixture.env.save(&env).unwrap();
    let provider = fixture.objects.provider(&env.kind).unwrap();
    let region = fixture.objects.provider(&file.kind).unwrap();
    let listed = fixture.store.lists.load(Ordering::Relaxed);
    assert_eq!(provider.current_version(&env), Ok(saved.version));
    assert_eq!(region.current_version(&file), Ok(1));
    assert_eq!(provider.current_version(&file), Err(ObjectError::NotFound));
    assert_eq!(region.current_version(&env), Err(ObjectError::NotFound));
    fixture.env.release_save(&saved).unwrap();
    fixture.env.destroy(&env).unwrap();
    assert_eq!(provider.current_version(&env), Err(ObjectError::NotFound));
    assert_eq!(fixture.store.lists.load(Ordering::Relaxed), listed);
}
