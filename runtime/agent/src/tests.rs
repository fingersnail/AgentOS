mod capacity;
use super::*;
use crate::console::{CONSOLE_WRITE, Console};
use alloc::{collections::BTreeMap, vec};
use iface_activity::{
    Activity, EndState, ReleaseWhen, ResumeState, ScheduleHint, Start, State, WaitGraph,
};
use iface_event::{Delivery, Subscription};
use iface_harness::{Continuation, Input, Step};
use iface_object::{ObjectData, ObjectRecord, ReferenceKind, Version, VersionHandle};
use iface_platform::{Carriers, CpuId};
use iface_program::{Program, Programs};
use iface_serial::{SerialDevice, SerialError};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
};

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}
fn data() -> ObjectData {
    ObjectData {
        bytes: Vec::new(),
        references: Vec::new(),
    }
}

#[test]
fn last_use_index_tracks_refresh_removal_and_equal_clock_values() {
    let mut shard = OwnerState::default();
    let (a, b, context) = (id("agent", 2), id("agent", 7), id("context", 1));
    shard.insert_warm(&b, &context, 10);
    shard.insert_warm(&a, &context, 10);
    assert_eq!(shard.by_last_use.first(), Some(&(10, 2)));
    shard.touch_warm(&a, 16);
    shard.touch_warm(&a, 16);
    assert!(!shard.current_candidate(&a, 10));
    assert_eq!(shard.by_last_use.first(), Some(&(10, 7)));
    assert!(shard.current_candidate(&b, 10));
    assert!(shard.remove_warm(&b).is_some());
    assert_eq!(
        shard.by_last_use.iter().copied().collect::<Vec<_>>(),
        vec![(16, 2)]
    );
    shard.touch_warm(&a, 20);
    assert_eq!(shard.remove_warm(&a), Some((context, 20)));
    assert!(shard.by_last_use.is_empty());
}

struct Storage(&'static str, Mutex<BTreeMap<ObjectId, ObjectData>>);
impl Storage {
    fn new(kind: &'static str) -> Self {
        Self(kind, Mutex::default())
    }
}
impl TypeProvider for Storage {
    fn kind(&self) -> &str {
        self.0
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.1.lock().unwrap().insert(id.clone(), data);
        Ok(1)
    }
    fn read(&self, id: &ObjectId, _: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version: 1,
            },
            data: self
                .1
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or(ObjectError::NotFound)?,
        })
    }
    fn update(&self, _: &ObjectId, _: ObjectData) -> Result<Version, ObjectError> {
        unreachable!()
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.1
            .lock()
            .unwrap()
            .remove(id)
            .map(|_| ())
            .ok_or(ObjectError::NotFound)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self
            .1
            .lock()
            .unwrap()
            .keys()
            .map(|id| ObjectVersion {
                id: id.clone(),
                version: 1,
            })
            .collect())
    }
}

type CarrierStep = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct FixtureGate(AtomicBool);

impl iface_event::ReleaseWakePermit for FixtureGate {
    fn release(&self, notify: Option<&iface_event::WakeReceiverNotice>, mask: u16) {
        self.0.store(false, SeqCst);
        if let Some(notify) = notify {
            notify(mask);
        }
    }
}

// Dispatch queues work for join to execute.
#[derive(Default)]
pub(super) struct HostFixture {
    joined: Mutex<Vec<(ObjectId, ObjectId)>>,
    counter: AtomicU64,
    providers: Mutex<BTreeMap<String, Box<dyn TypeProvider>>>,
    subs: Mutex<BTreeMap<ObjectId, Subscription>>,
    wakes: Arc<Mutex<VecDeque<(ObjectId, Event)>>>,
    wake_sequence_reads: AtomicU64,
    reservable_reads: AtomicU64,
    published: Mutex<Vec<Event>>,
    runtime: Mutex<alloc::sync::Weak<Runtime>>,
    categories: Mutex<BTreeMap<ObjectVersion, iface_activity::ExecutorCategory>>,
    activities: Mutex<BTreeMap<ObjectId, Activity>>,
    attachments: Mutex<BTreeMap<ObjectId, Vec<iface_activity::ActivityAttachment>>>,
    released: Mutex<Vec<(ObjectId, iface_activity::ReleaseWhen)>>,
    turn_slots: Mutex<Vec<bool>>,
    workers: Mutex<VecDeque<CarrierStep>>,
    wake_receiver: Arc<Mutex<Option<iface_event::WakeReceiverNotice>>>,
    manual: AtomicBool,
    refuse_carrier: AtomicBool,
    runs: AtomicU64,
    output: Mutex<Vec<u8>>,
    gates: Mutex<BTreeMap<ObjectId, Arc<FixtureGate>>>,
    fail_activity: AtomicBool,
    fail_subscribe: AtomicBool,
    fail_serial: AtomicBool,
}
impl HostFixture {
    fn fresh(&self, kind: &str) -> ObjectId {
        id(kind, self.counter.fetch_add(1, SeqCst).into())
    }
    fn join(&self) {
        loop {
            let step = self.workers.lock().unwrap().pop_front();
            let Some(step) = step else { break };
            self.runs.fetch_add(1, SeqCst);
            step();
        }
    }
}
impl Clock for HostFixture {
    fn now_ns(&self) -> u64 {
        1
    }
}
impl Entropy for HostFixture {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        bytes.copy_from_slice(&self.fresh("random").random.to_le_bytes());
        Ok(())
    }
}
impl Objects for HostFixture {
    fn register(&self, provider: Box<dyn TypeProvider>) -> Result<(), ObjectError> {
        self.providers
            .lock()
            .unwrap()
            .insert(provider.kind().into(), provider);
        Ok(())
    }
    fn create(&self, kind: &str, data: ObjectData) -> Result<ObjectVersion, ObjectError> {
        let id = self.fresh(kind);
        let version = self
            .providers
            .lock()
            .unwrap()
            .get(kind)
            .ok_or(ObjectError::UnknownType)?
            .create(&id, data)?;
        Ok(ObjectVersion { id, version })
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.providers
            .lock()
            .unwrap()
            .get(id.kind.as_str())
            .ok_or(ObjectError::UnknownType)?
            .read(id, version)
    }
    fn retain_version(
        &self,
        revision: &iface_object::ObjectVersion,
    ) -> Result<VersionHandle, ObjectError> {
        let revision = revision.clone();
        Ok(VersionHandle::new(revision.clone(), move || {
            Ok(ObjectRecord {
                revision: revision.clone(),
                data: data(),
            })
        }))
    }
    fn update(&self, _: &ObjectId, _: ObjectData) -> Result<Version, ObjectError> {
        unreachable!()
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        for r in Objects::read(self, id, None)?.data.references {
            if r.kind == ReferenceKind::Strong {
                Objects::delete(self, &r.target)?;
            }
        }
        self.providers
            .lock()
            .unwrap()
            .get(id.kind.as_str())
            .ok_or(ObjectError::UnknownType)?
            .delete(id)
    }
    fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.providers
            .lock()
            .unwrap()
            .get(kind)
            .ok_or(ObjectError::UnknownType)?
            .list()
    }
}
impl iface_event::PartitionedWakes for HostFixture {
    fn has_reservable_wake(&self, partition: usize) -> bool {
        self.reservable_reads.fetch_add(1, SeqCst);
        let wakes = self.wakes.lock().unwrap();
        let gates = self.gates.lock().unwrap();
        wakes.iter().any(|(owner, _)| {
            iface_event::wake_partition(owner) == partition
                && gates.get(owner).is_none_or(|gate| !gate.0.load(SeqCst))
        })
    }

    fn reserve_shared_wake(
        &self,
        partition: usize,
        blocked: &alloc::collections::BTreeSet<ObjectId>,
    ) -> Option<(Arc<ObjectId>, Arc<Event>, iface_event::WakePermit)> {
        let mut q = self.wakes.lock().unwrap();
        let mut gates = self.gates.lock().unwrap();
        let (owner, gate) = q.iter().find_map(|(owner, _)| {
            if iface_event::wake_partition(owner) != partition || blocked.contains(owner) {
                return None;
            }
            let gate = gates.entry(owner.clone()).or_default();
            (!gate.0.swap(true, SeqCst)).then(|| (owner.clone(), gate.clone()))
        })?;
        let target = owner.clone();
        let wakes = self.wakes.clone();
        let receiver = self.wake_receiver.clone();
        let notice = Arc::new(move |mask| {
            let pending = wakes.lock().unwrap().iter().any(|(owner, _)| owner == &target);
            let receiver = receiver.lock().unwrap().clone();
            if pending && let Some(notify) = receiver {
                notify(mask);
            }
        });
        let permit = iface_event::WakePermit::new(gate, Some(notice), 1 << partition);
        // The token can become available during the scan. Admission always takes
        // the owner's oldest event, even if a later one led to its reservation.
        let i = q.iter().position(|(o, _)| *o == owner)?;
        q.remove(i).map(|(o, e)| (Arc::new(o), Arc::new(e), permit))
    }

    fn first_sequence(&self, partition: usize) -> Option<u64> {
        self.wake_sequence_reads.fetch_add(1, SeqCst);
        self.wakes
            .lock()
            .unwrap()
            .iter()
            .find(|(a, _)| iface_event::wake_partition(a) == partition)
            .map(|(_, e)| e.id.random as u64 + 1)
    }

}
impl Events for HostFixture {
    fn recheck_joined_publisher(&self, child: &ObjectId) {
        let activities = self.activities.lock().unwrap();
        let parent = activities.values().find(|a| {
            matches!(&a.state, State::Waiting(WaitCondition::Activity(id)) if id == child)
        }).expect("Join must already be visible to the event service");
        self.joined.lock().unwrap().push((parent.id.clone(), child.clone()));
    }
    fn set_wake_receiver(&self, receiver: iface_event::WakeReceiverNotice) {
        *self.wake_receiver.lock().unwrap() = Some(receiver.clone());
        let mask = self.wakes.lock().unwrap().iter().fold(0, |mask, (owner, _)| {
            mask | (1 << iface_event::wake_partition(owner))
        });
        if mask != 0 {
            receiver(mask);
        }
    }
    fn partitioned_wakes(&self) -> Option<&dyn iface_event::PartitionedWakes> {
        Some(self)
    }
    fn subscribe(&self, sub: Subscription) -> Result<(), EventError> {
        if self.fail_subscribe.swap(false, SeqCst) {
            return Err(EventError::Exhausted);
        }
        assert_eq!(
            sub,
            Subscription::messages_to(sub.id.clone(), sub.owner.clone())
        );
        self.subs.lock().unwrap().insert(sub.id.clone(), sub);
        Ok(())
    }
    fn unsubscribe(&self, id: &ObjectId) -> Result<(), EventError> {
        self.subs
            .lock()
            .unwrap()
            .remove(id)
            .map(|_| ())
            .ok_or(EventError::UnknownSubscription)
    }
    fn publish(&self, event: Event) -> Result<Vec<Candidate>, EventError> {
        let mut mask = 0;
        for sub in self.subs.lock().unwrap().values() {
            if event.kind == MESSAGE_KIND && event.related.contains(&sub.owner) {
                mask |= 1 << iface_event::wake_partition(&sub.owner);
                self.wakes
                    .lock()
                    .unwrap()
                    .push_back((sub.owner.clone(), event.clone()));
            }
        }
        self.published.lock().unwrap().push(event);
        let receive = self.wake_receiver.lock().unwrap().clone();
        if mask != 0
            && let Some(receive) = receive
        {
            receive(mask);
        }
        Ok(Vec::new())
    }
    fn resolve(&self, _: Candidate, _: bool) -> Result<(), EventError> {
        unreachable!()
    }
    fn drain_with_overflow(&self, owner: &ObjectId, delivery: Delivery, limit: usize) -> (Vec<Event>, bool) {
        let mut batch = Vec::new();
        if delivery == Delivery::Wake {
            self.wakes.lock().unwrap().retain(|(target, event)| {
                if target == owner && batch.len() < limit {
                    batch.push(event.clone());
                    return false;
                }
                true
            });
        }
        (batch, false)
    }
    fn remove_owner(&self, owner: &ObjectId) {
        self.subs
            .lock()
            .unwrap()
            .retain(|_, sub| &sub.owner != owner);
        self.wakes.lock().unwrap().retain(|(id, _)| id != owner);
    }
}
impl Activities for HostFixture {
    fn bind_program_category(
        &self,
        revision: &ObjectVersion,
        category: iface_activity::ExecutorCategory,
    ) -> Result<(), ObjectError> {
        let mut categories = self.categories.lock().unwrap();
        let bound = categories.entry(revision.clone()).or_insert(category);
        if *bound == category { Ok(()) } else { Err(ObjectError::AlreadyExists) }
    }

    fn manual_claims_enabled(&self) -> bool {
        self.manual.load(SeqCst)
    }
    fn create(&self, start: Start) -> Result<ObjectId, ActivityError> {
        if self.fail_activity.swap(false, SeqCst) {
            return Err(ActivityError::Exhausted);
        }
        let id = self.fresh("activity");
        let activity = Activity {
            id: id.clone(),
            resume: start.resume.clone(),
            start,
            state: State::Ready,
        };
        self.activities.lock().unwrap().insert(id.clone(), activity);
        Ok(id)
    }
    fn create_with_attachment(
        &self,
        start: Start,
        attachment: iface_activity::ActivityAttachment,
    ) -> Result<ObjectId, ActivityError> {
        self.create_with_attachments(start, alloc::vec![attachment])
    }
    fn create_with_attachments(
        &self,
        start: Start,
        attachments: Vec<iface_activity::ActivityAttachment>,
    ) -> Result<ObjectId, ActivityError> {
        self.turn_slots.lock().unwrap().push(
            attachments
                .first()
                .is_some_and(|attachment| attachment.as_ref().is::<iface_harness::TurnSlot>()),
        );
        let id = Activities::create(self, start)?;
        self.attachments
            .lock()
            .unwrap()
            .insert(id.clone(), attachments);
        Ok(id)
    }
    fn create_on_carrier_with_attachment(
        &self,
        start: Start,
        _: CpuId,
        attachment: iface_activity::ActivityAttachment,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_with_attachment(start, attachment)
            .map(|id| (id, None))
    }
    fn create_on_carrier_with_attachments(
        &self,
        start: Start,
        _: CpuId,
        attachments: Vec<iface_activity::ActivityAttachment>,
    ) -> Result<(ObjectId, Option<Arc<Activity>>), ActivityError> {
        self.create_with_attachments(start, attachments)
            .map(|id| (id, None))
    }
    fn ready(&self, _: &ObjectId) -> Result<(), ActivityError> {
        unreachable!()
    }
    fn next(&self, cpu: CpuId) -> Option<Activity> {
        let mut activities = self.activities.lock().unwrap();
        let a = activities.values_mut().find(|a| a.state == State::Ready)?;
        a.state = State::Running { cpu };
        Some(a.clone())
    }
    fn wait(
        &self,
        id: &ObjectId,
        resume: ResumeState,
        on: WaitCondition,
    ) -> Result<(), ActivityError> {
        let mut activities = self.activities.lock().unwrap();
        let a = activities.get_mut(id).ok_or(ActivityError::Unknown)?;
        assert!(matches!(a.state, State::Running { .. }));
        a.state = State::Waiting(on);
        a.resume = resume;
        Ok(())
    }
    fn signal(&self, on: &WaitCondition) -> Vec<ObjectId> {
        self.activities
            .lock()
            .unwrap()
            .values_mut()
            .filter_map(|a| {
                if a.state != State::Waiting(on.clone()) {
                    return None;
                }
                a.state = State::Ready;
                Some(a.id.clone())
            })
            .collect()
    }
    fn finish(&self, id: &ObjectId, end: EndState) -> Result<(), ActivityError> {
        let snapshot = {
            let mut activities = self.activities.lock().unwrap();
            let activity = activities.get_mut(id).ok_or(ActivityError::Unknown)?;
            if matches!(activity.state, State::Ended(_)) {
                return Err(ActivityError::InvalidTransition);
            }
            activity.state = State::Ended(end);
            activity.clone()
        };
        let runtime = self.runtime.lock().unwrap().upgrade();
        if let Some(runtime) = runtime {
            runtime.harness_terminated(&snapshot);
        }
        Ok(())
    }
    fn cancel(&self, id: &ObjectId) -> Result<(), ActivityError> {
        self.finish(id, EndState::Cancelled)
    }
    fn release(
        &self,
        id: &ObjectId,
        when: iface_activity::ReleaseWhen,
    ) -> Result<(), ActivityError> {
        self.released.lock().unwrap().push((id.clone(), when));
        if when == iface_activity::ReleaseWhen::Now {
            self.attachments.lock().unwrap().remove(id);
        }
        Ok(())
    }
    fn get(&self, id: &ObjectId) -> Result<Activity, ActivityError> {
        self.activities
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(ActivityError::Unknown)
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
impl Carriers for HostFixture {
    fn dispatch(&self, _: CpuId, step: CarrierStep) -> Result<(), PlatformError> {
        if self.refuse_carrier.swap(false, SeqCst) {
            return Err(PlatformError::Busy);
        }
        self.workers.lock().unwrap().push_back(step);
        Ok(())
    }
}
impl Programs for HostFixture {
    fn register(&self, _: Program) -> Result<ObjectVersion, ObjectError> {
        Ok(ObjectVersion {
            id: self.fresh("program"),
            version: 1,
        })
    }
    fn read(&self, _: &ObjectVersion) -> Result<Program, ObjectError> {
        unreachable!()
    }
    fn run(
        &self,
        _: &CallContext,
        _: &ObjectVersion,
        _: &ObjectId,
        _: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        unreachable!()
    }
}
impl SerialDevice for HostFixture {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
        if self.fail_serial.load(SeqCst) {
            return Err(SerialError::Io);
        }
        self.output.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }
    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}
pub(super) fn setup() -> (Arc<Runtime>, Arc<HostFixture>) {
    let h = Arc::new(HostFixture::default());
    let services = Services {
        activities: h.clone(),
        events: h.clone(),
        clock: h.clone(),
        entropy: h.clone(),
        objects: h.clone(),
        interfaces: Arc::new(Console(h.clone())),
        semantic_candidates: Arc::new(|_| panic!("unexpected semantic candidate")),
    };
    let runtime = Runtime::install(services, Box::new(Storage::new(AGENT_KIND))).unwrap();
    *h.runtime.lock().unwrap() = Arc::downgrade(&runtime);
    (runtime, h)
}
fn message_pair(runtime: &Arc<Runtime>, host: &Arc<HostFixture>) -> Result<(), RuntimeError> {
    let create = |entry: &str, interface: &str, harness: Arc<dyn Harness>| {
        let program = Programs::register(host.as_ref(), Program {
            entry: iface_program::Entry::Builtin(entry.into()), interfaces: vec![interface.into()],
            origin: None, previous: None,
        })?;
        runtime.register_harness(&program, harness)?;
        runtime.create(AgentSpec { program, context: id("context", 1),
            environment: id("environment", 1), private: Vec::new() })
    };
    let sink = create("writer", CONSOLE_WRITE, Arc::new(HarnessFn(|input: Input| {
        Ok(Step { calls: vec![Call { name: CONSOLE_WRITE.into(),
            arguments: vec![input.events[0].content.clone()] }], continuation: Continuation::Finished })
    })))?;
    let source = create("sender", SEND, Arc::new(HarnessFn(move |input: Input| {
        Ok(Step { calls: vec![Call { name: SEND.into(),
            arguments: vec![Value::Object(sink.clone()), input.events[0].content.clone()] }],
            continuation: Continuation::Finished })
    })))?;
    runtime.send(&id("environment", 1), &source, None, Value::Text("round trip".into()))?;
    for _ in 0..2 {
        let id = runtime.wake_one()?.ok_or(RuntimeError::UnknownActivation)?;
        let result = Arc::new(Mutex::new(None));
        let slot = result.clone();
        let worker = runtime.clone();
        let queue = host.clone();
        host.dispatch(0, Box::new(move || {
            let activity = queue.next(0).unwrap();
            assert_eq!(activity.id, id);
            *slot.lock().unwrap() = Some(worker.run_step(&id));
        }))?;
        host.join();
        result.lock().unwrap().take().unwrap()?;
    }
    Ok(())
}
struct HarnessFn<F>(F);
impl<F: Fn(Input) -> Result<Step, String> + Send + Sync> Harness for HarnessFn<F> {
    fn step(&self, input: Input) -> Result<Step, String> {
        (self.0)(input)
    }
}
#[test]
fn registered_harness_only_holds_a_program_lease_for_the_active_root() {
    let objects = HostFixture::default();
    let revision = ObjectVersion {
        id: id("program", 4),
        version: 2,
    };
    let payload = Arc::new(31u32);
    let weak = Arc::downgrade(&payload);
    let current = iface_object::WeakVersion::new(revision.clone(), move |_, accept| {
        weak.upgrade().is_some_and(|value| accept(value))
    });
    let program = RegisteredProgram {
        harness: Arc::new(HarnessFn(|_| unreachable!())),
        inputs: iface_event::WakeInputs::Single,
        current: Some(current),
    };
    assert_eq!(Arc::strong_count(&payload), 1);
    let pin = program.pin(&objects, &revision).unwrap();
    assert_eq!(pin.downcast_ref::<u32>(), Some(&31));
    assert_eq!(Arc::strong_count(&payload), 2);
    drop(pin);
    drop(payload);
    let historical = program.pin(&objects, &revision).unwrap();
    assert_eq!(
        historical
            .downcast_ref::<VersionHandle>()
            .unwrap()
            .read()
            .unwrap()
            .revision,
        revision
    );
}

fn spec(runtime: &Runtime, harness: Arc<dyn Harness>) -> AgentSpec {
    spec_with_inputs(runtime, harness, iface_event::WakeInputs::Single)
}
fn spec_with_inputs(
    runtime: &Runtime,
    harness: Arc<dyn Harness>,
    inputs: iface_event::WakeInputs,
) -> AgentSpec {
    let program = ObjectVersion {
        id: id("program", 1),
        version: 3,
    };
    runtime
        .register_wake_inputs(&program, harness, inputs)
        .unwrap();
    AgentSpec {
        program,
        context: id("context", 2),
        environment: id("environment", 3),
        private: Vec::new(),
    }
}
fn finished() -> Result<Step, String> {
    Ok(Step {
        calls: vec![],
        continuation: Continuation::Finished,
    })
}

#[test]
fn initial_wake_batch_is_opt_in_ordered_and_scoped_to_its_owner() {
    struct Recorder {
        turns: Mutex<Vec<(ObjectId, Vec<ObjectId>)>>,
    }
    impl Harness for Recorder {
        fn step(&self, input: Input) -> Result<Step, String> {
            self.turns.lock().unwrap().push((
                input.caller.agent,
                input.events.into_iter().map(|event| event.id).collect(),
            ));
            finished()
        }
    }
    for accepts_batch in [false, true] {
        let (rt, host) = setup();
        let recorder = Arc::new(Recorder {
            turns: Mutex::default(),
        });
        let mode = if accepts_batch {
            iface_event::WakeInputs::Batch
        } else {
            iface_event::WakeInputs::Single
        };
        let description = spec_with_inputs(&rt, recorder.clone(), mode);
        let a = rt.create(description.clone()).unwrap();
        let b = rt.create(description).unwrap();
        let first = rt.send(&a, &a, None, Value::U64(1)).unwrap();
        let other = rt.send(&a, &b, None, Value::U64(2)).unwrap();
        let last = rt.send(&a, &a, None, Value::U64(3)).unwrap();
        host.fail_activity.store(true, SeqCst);
        assert!(rt.wake_one().is_err());
        while let Some(awake) = rt.wake_one().unwrap() {
            let activity = host.next(0).unwrap();
            assert_eq!(activity.id, awake);
            rt.run_step(&awake).unwrap();
        }
        let turns = recorder.turns.lock().unwrap();
        let expected = if accepts_batch {
            vec![(a, vec![first, last]), (b, vec![other])]
        } else {
            vec![(a.clone(), vec![first]), (b, vec![other]), (a, vec![last])]
        };
        assert_eq!(*turns, expected);
    }
}

#[test]
fn a_batch_keeps_its_oldest_input_when_another_carrier_checks_the_busy_root() {
    let (rt, host) = setup();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let recorder = HarnessFn(move |input: Input| {
        captured
            .lock()
            .unwrap()
            .extend(input.events.into_iter().map(|e| e.id));
        finished()
    });
    let owner = rt
        .create(spec_with_inputs(
            &rt,
            Arc::new(recorder),
            iface_event::WakeInputs::Batch,
        ))
        .unwrap();
    let events: Vec<_> = (0..3)
        .map(|i| rt.send(&owner, &owner, None, Value::U64(i)).unwrap())
        .collect();
    let root = rt.wake_one().unwrap().unwrap();
    assert!(rt.wake_one().unwrap().is_none());
    assert_eq!(host.next(0).unwrap().id, root);
    rt.run_step(&root).unwrap();
    assert_eq!(*seen.lock().unwrap(), events);
    assert!(rt.wake_one().unwrap().is_none());
}

#[test]
fn resuming_after_child_activity_reclamation_omits_unavailable_reply() {
    let (runtime, _) = setup();
    let seen = Arc::new(Mutex::new(None));
    let captured = seen.clone();
    let harness = HarnessFn(move |input: Input| {
        *captured.lock().unwrap() = Some(input.results);
        finished()
    });
    let input = Input {
        caller: CallContext {
            agent: id("agent", 1),
            activity: id("activity", 2),
        },
        context: id("context", 3),
        environment: id("environment", 4),
        events: vec![],
        results: vec![],
    };

    runtime
        .run_harness(
            &harness,
            input,
            Some(WaitCondition::Activity(id("activity", 999))),
        )
        .unwrap();

    assert_eq!(*seen.lock().unwrap(), Some(vec![]));
}

#[test]
fn failed_initial_agent_read_finishes_and_releases_unframed_activity() {
    let (runtime, host) = setup();
    let activity = runtime
        .services
        .activities
        .create(Start {
            agent: id("agent", 404),
            program: ObjectVersion {
                id: id("program", 1),
                version: 1,
            },
            environment: id("environment", 1),
            input: None,
            cause: None,
            parent: None,
            resume: ResumeState::System {
                step: 0,
                saved: vec![],
            },
        })
        .unwrap();

    assert!(runtime.run_step(&activity).is_err());
    assert!(matches!(
        runtime.services.activities.get(&activity).unwrap().state,
        State::Ended(EndState::Failed(_))
    ));
    assert!(
        host.released
            .lock()
            .unwrap()
            .contains(&(activity, ReleaseWhen::Now))
    );
}

#[test]
fn forwarded_messages_preserve_cause_and_release_each_activity() {
    let (runtime, host) = setup();
    message_pair(&runtime, &host).unwrap();
    assert_eq!(&*host.output.lock().unwrap(), b"round trip");
    assert_eq!(host.runs.load(SeqCst), 2);
    let events = host.published.lock().unwrap();
    assert_eq!(events.len(), 2);
    let acts = host.activities.lock().unwrap();
    assert_eq!(acts.len(), 2);
    let first = acts
        .values()
        .find(|a| a.start.cause.as_ref() == Some(&events[0].id))
        .unwrap();
    assert_eq!(events[1].source, first.start.agent);
    assert_eq!(events[1].cause, Some(Cause::Activity(first.id.clone())));
    for a in acts.values() {
        assert_eq!(a.state, State::Ended(EndState::Completed(None)));
        assert_eq!(runtime.active_count(&a.start.agent), 0);
    }
    assert_eq!(
        host.released.lock().unwrap().len(),
        acts.len(),
        "each completed Harness activity is released"
    );
    let slots = host.turn_slots.lock().unwrap();
    assert_eq!(slots.len(), acts.len());
    assert!(slots.iter().all(|attached| *attached));
}

#[test]
fn failed_console_write_fails_the_activity() {
    let (runtime, host) = setup();
    host.fail_serial.store(true, SeqCst);
    assert!(message_pair(&runtime, &host).is_err());
    assert!(host.output.lock().unwrap().is_empty());
    let activities = host.activities.lock().unwrap();
    assert!(
        activities
            .values()
            .any(|a| matches!(a.state, State::Ended(EndState::Failed(_)))),
        "activities after failed output: {:?}; releases: {:?}",
        activities
            .values()
            .map(|a| (a.id.clone(), a.state.clone()))
            .collect::<Vec<_>>(),
        *host.released.lock().unwrap()
    );
}

#[test]
fn concurrent_receivers_claim_each_message_once_in_recipient_order() {
    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let owners: Vec<_> = (0..24).map(|_| rt.create(spec.clone()).unwrap()).collect();
    let mut expected = BTreeMap::<ObjectId, Vec<ObjectId>>::new();
    for round in 0..32 {
        for owner in &owners {
            let message = rt.send(&owners[0], owner, None, Value::U64(round)).unwrap();
            expected.entry(owner.clone()).or_default().push(message);
        }
    }
    let delivered = Mutex::new(BTreeMap::<ObjectId, Vec<ObjectId>>::new());
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|workers| {
        for _ in 0..8 {
            workers.spawn(|| {
                start.wait();
                while let Some(turn) = rt
                    .wake_one_with(|owner, event| {
                        delivered
                            .lock()
                            .unwrap()
                            .entry(owner.clone())
                            .or_default()
                            .push(event.id.clone());
                        std::thread::yield_now();
                    })
                    .unwrap()
                {
                    host.cancel(&turn).unwrap();
                }
            });
        }
    });
    assert_eq!(delivered.into_inner().unwrap(), expected);
}

#[test]
fn overlapping_admissions_preserve_owner_order_and_allow_other_owners_to_run() {
    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let a = rt.create(spec.clone()).unwrap();
    let b = rt.create(spec).unwrap();
    let first = rt.send(&a, &a, None, Value::U64(1)).unwrap();
    let second = rt.send(&a, &a, None, Value::U64(2)).unwrap();
    let other = rt.send(&a, &b, None, Value::U64(3)).unwrap();
    let activity = rt
        .wake_one_with(|owner, event| {
            assert_eq!(owner, &a);
            assert_eq!(event.id, first);
            let nested = rt.wake_one().unwrap().unwrap();
            assert_eq!(
                host.get(&nested).unwrap().start.cause.as_ref(),
                Some(&other)
            );
            assert!(rt.wake_one().unwrap().is_none());
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        host.get(&activity).unwrap().start.cause.as_ref(),
        Some(&first)
    );
    assert!(rt.wake_one().unwrap().is_none());
    host.cancel(&activity).unwrap();
    let last = rt.wake_one().unwrap().unwrap();
    assert_eq!(host.get(&last).unwrap().start.cause.as_ref(), Some(&second));
    assert!(rt.wake_one().unwrap().is_none());
}

#[test]
fn a_busy_wake_root_waits_for_completion_before_retrying_its_next_event() {
    let (rt, host) = setup();
    let wait = WaitCondition::InterfaceReply(id("request", 44));
    let on = wait.clone();
    let harness = HarnessFn(move |_| {
        Ok(Step {
            calls: vec![],
            continuation: Continuation::Wait(on.clone()),
        })
    });
    let owner = rt.create(spec(&rt, Arc::new(harness))).unwrap();
    let first = rt.send(&owner, &owner, None, Value::U64(1)).unwrap();
    let root = rt.wake_one().unwrap().unwrap();
    assert_eq!(host.get(&root).unwrap().start.cause, Some(first));
    assert_eq!(host.next(0).unwrap().id, root);
    rt.run_step(&root).unwrap();
    assert_eq!(host.get(&root).unwrap().state, State::Waiting(wait));

    let receiver = rt.enable_wake_receiver(host.clone(), 4, || {}, None, |e| panic!("{e:?}"));
    let second = rt.send(&owner, &owner, None, Value::U64(2)).unwrap();
    let third = rt.send(&owner, &owner, None, Value::U64(3)).unwrap();
    host.join();
    assert_eq!(
        host.activities.lock().unwrap().len(),
        1,
        "the waiting root still owns this recipient"
    );
    receiver.retry_pending();
    assert!(
        host.workers.lock().unwrap().is_empty(),
        "a carrier became available while the same root still owned the turn"
    );

    host.cancel(&root).unwrap();
    assert!(rt.activity_ended(&root));
    host.join();
    let roots_for = |event: &ObjectId| -> Vec<_> {
        host.activities
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.start.cause.as_ref() == Some(event))
            .map(|a| a.id.clone())
            .collect()
    };
    let second_roots = roots_for(&second);
    assert_eq!(second_roots.len(), 1);
    assert!(roots_for(&third).is_empty());
    host.cancel(&second_roots[0]).unwrap();
    host.join();
    assert_eq!(roots_for(&third).len(), 1);
    assert!(rt.wake_one().unwrap().is_none());
}

#[test]
fn checking_for_pending_admission_preserves_busy_heads_without_ranking_them() {
    use iface_event::PartitionedWakes;

    let (rt, host) = setup();
    let owner = rt.create(spec(&rt, Arc::new(HarnessFn(|_| finished())))).unwrap();
    let lane = iface_event::wake_partition(&owner);
    let first = rt.send(&owner, &owner, None, Value::U64(1)).unwrap();
    let second = rt.send(&owner, &owner, None, Value::U64(2)).unwrap();
    let claim = || host.reserve_shared_wake(lane, &Default::default()).unwrap();
    let pending = || rt.host.deliveries.pending(host.as_ref(), admission::Miss(u16::MAX));
    let before = host.wake_sequence_reads.load(SeqCst);
    let (_, event, permit) = claim();
    assert_eq!(event.id, first);
    assert!(!pending());
    assert_eq!(host.wake_sequence_reads.load(SeqCst), before);
    let before_recheck = host.reservable_reads.load(SeqCst);
    let miss = rt.reserve_wake(None, &mut BTreeSet::new()).err().unwrap();
    assert_eq!(miss.0, 1 << lane);
    let before = host.wake_sequence_reads.load(SeqCst);
    drop(permit);
    assert!(rt.host.deliveries.pending(host.as_ref(), miss));
    assert_eq!(host.reservable_reads.load(SeqCst), before_recheck + 1);
    assert!(pending());
    assert_eq!(claim().1.id, second);
    assert!(!pending());
    assert_eq!(host.wake_sequence_reads.load(SeqCst), before);
    let empty = rt.reserve_wake(None, &mut BTreeSet::new()).err().unwrap();
    assert_eq!(empty.0, 0);
    let reads = host.reservable_reads.load(SeqCst);
    assert!(!rt.host.deliveries.pending(host.as_ref(), empty));
    assert_eq!(host.reservable_reads.load(SeqCst), reads);
}

#[test]
fn publication_during_receiver_handoff_reaches_both_harnesses_once() {
    use iface_event::{WakeMeasurements, WakeObserver};

    struct PublishNext {
        host: Arc<HostFixture>,
        event: Mutex<Option<Event>>,
    }
    impl WakeObserver for PublishNext {
        fn started(&self, _: CpuId) -> Option<u64> { Some(0) }
        fn finished(&self, _: CpuId, _: u64) {}
        fn admitted(&self, _: CpuId, _: &ObjectId, _: u64, _: u64) {
            if let Some(event) = self.event.lock().unwrap().take() {
                self.host.publish(event).unwrap();
            }
        }
    }

    let (rt, host) = setup();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let spec = spec(&rt, Arc::new(HarnessFn(move |input: Input| {
        recorder.lock().unwrap().push((input.caller.agent, input.events[0].id.clone()));
        finished()
    })));
    let a = rt.create(spec.clone()).unwrap();
    let b = rt.create(spec).unwrap();
    let receiver = rt.enable_wake_receiver(host.clone(), 1, || {}, None, |e| panic!("{e:?}"));
    receiver.enable_executor_dispatch();

    // The first owner is bound, but its receiver has not yet reclaimed the
    // lane. Publish to the other owner on that same receiver lane.
    let next = rt.message_event(&a, &b, None, Value::U64(2)).unwrap();
    let second = next.id.clone();
    let _observation = receiver.subscribe(Arc::new(PublishNext {
        host: host.clone(),
        event: Mutex::new(Some(next)),
    })).unwrap();
    let first = rt.send(&a, &a, None, Value::U64(1)).unwrap();
    host.join();
    while let Some(activity) = host.next(0) {
        rt.run_step(&activity.id).unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), [(a, first), (b, second)]);
    assert!(rt.wake_one().unwrap().is_none());
}

#[test]
fn enabling_the_receiver_picks_up_a_wake_released_before_registration() {
    let (rt, host) = setup();
    let owner = rt
        .create(spec(&rt, Arc::new(HarnessFn(|_| finished()))))
        .unwrap();
    rt.send(&owner, &owner, None, Value::U64(1)).unwrap();
    let root = rt.wake_one().unwrap().unwrap();
    let second = rt.send(&owner, &owner, None, Value::U64(2)).unwrap();
    assert!(rt.wake_one().unwrap().is_none());
    host.cancel(&root).unwrap();

    let _receiver = rt.enable_wake_receiver(host.clone(), 4, || {}, None, |e| panic!("{e:?}"));
    host.join();
    assert_eq!(
        host.activities
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.start.cause.as_ref() == Some(&second))
            .count(),
        1
    );
}

#[test]
fn admission_retains_order_while_activation_is_deferred() {
    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let owner = rt.create(spec.clone()).unwrap();
    let other = rt.create(spec).unwrap();
    let receiver = rt.enable_wake_receiver(host.clone(), 1, || {}, None, |e| panic!("{e:?}"));
    let first = rt.send(&owner, &owner, None, Value::U64(1)).unwrap();
    let second = rt.send(&owner, &owner, None, Value::U64(2)).unwrap();
    let independent = rt.send(&owner, &other, None, Value::U64(3)).unwrap();

    let admit = host.workers.lock().unwrap().pop_front().unwrap();
    host.refuse_carrier.store(true, SeqCst);
    admit();
    assert!(host.activities.lock().unwrap().is_empty());
    // The receiver returned with both independent receipts reserved. A
    // manual claimant cannot steal either while their image reads await a carrier.
    assert!(rt.wake_one().unwrap().is_none());
    receiver.retry_pending();
    host.join();
    let causes = || {
        host.activities
            .lock()
            .unwrap()
            .values()
            .map(|a| (a.start.cause.clone().unwrap(), a.id.clone()))
            .collect::<Vec<_>>()
    };
    let roots = causes();
    assert_eq!(roots.len(), 2);
    assert!(roots.iter().any(|(cause, _)| cause == &independent));
    let root = &roots.iter().find(|(cause, _)| cause == &first).unwrap().1;
    host.cancel(root).unwrap();
    receiver.retry_pending();
    host.join();
    let roots = causes();
    assert_eq!(roots.len(), 3);
    assert_eq!(
        roots.iter().filter(|(cause, _)| cause == &second).count(),
        1
    );
}

#[test]
fn external_cancellation_notifies_the_receiver_of_a_parked_wake() {
    let (rt, host) = setup();
    let owner = rt
        .create(spec(&rt, Arc::new(HarnessFn(|_| finished()))))
        .unwrap();
    rt.send(&owner, &owner, None, Value::U64(1)).unwrap();
    let root = rt.wake_one().unwrap().unwrap();
    let _receiver = rt.enable_wake_receiver(host.clone(), 4, || {}, None, |e| panic!("{e:?}"));
    let second = rt.send(&owner, &owner, None, Value::U64(2)).unwrap();
    host.join();
    host.cancel(&root).unwrap();
    host.join();
    assert_eq!(
        host.activities
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.start.cause.as_ref() == Some(&second))
            .count(),
        1
    );
}

#[test]
fn parked_submission_rearms_from_real_notifications_and_counts_transfers() {
    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let sender = rt.create(spec.clone()).unwrap();
    let queue = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let submit = queue.clone();
    let _driver = rt.enable_wake_receiver(
        host.clone(),
        1,
        || {},
        Some(Arc::new(move |lane, job| {
            assert_eq!(lane, 0);
            submit.lock().unwrap().push_back(job);
        })),
        |error| panic!("{error:?}"),
    );
    for size in [2, 3] {
        for n in 0..size {
            let owner = rt.create(spec.clone()).unwrap();
            rt.send(&sender, &owner, None, Value::U64(n)).unwrap();
        }
        assert!(host.workers.lock().unwrap().is_empty());
        let job = queue.lock().unwrap().pop_front().unwrap();
        assert_eq!(job(), size as usize);
        host.join();
        assert!(queue.lock().unwrap().is_empty());
    }
    assert_eq!(host.activities.lock().unwrap().len(), 5);
}

#[test]
fn each_notified_lane_including_the_publisher_can_receive_when_scheduled() {
    let (rt, host) = setup();
    let _receiver = rt.enable_wake_receiver(host.clone(), 4, || {}, None, |e| panic!("{e:?}"));
    let notice = host.wake_receiver.lock().unwrap().clone().unwrap();
    notice(0b1110);
    assert_eq!(host.workers.lock().unwrap().len(), 3);
    notice(0b1111);
    notice(0b1111);
    assert_eq!(host.workers.lock().unwrap().len(), 4);
    host.join();
    notice(0);
    assert!(host.workers.lock().unwrap().is_empty());
    notice(1);
    assert_eq!(host.workers.lock().unwrap().len(), 1);
    host.join();
}

#[test]
fn a_batch_wake_can_use_a_peer_when_one_receivers_preferred_cpu_is_full() {
    struct OneFullCpu {
        host: Arc<HostFixture>,
        full: CpuId,
        redirects: AtomicU64,
    }
    impl Carriers for OneFullCpu {
        fn dispatch(&self, cpu: CpuId, step: CarrierStep) -> Result<(), PlatformError> {
            if cpu == self.full {
                return Err(PlatformError::Busy);
            }
            self.host.dispatch(cpu, step)
        }
        fn dispatch_any(&self, preferred: CpuId, step: CarrierStep) -> Result<(), PlatformError> {
            if preferred == self.full {
                self.redirects.fetch_add(1, SeqCst);
            }
            self.host.dispatch(self.full ^ 1, step)
        }
    }

    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let first = rt.create(spec.clone()).unwrap();
    let full = (iface_event::wake_partition(&first) % 2) as CpuId;
    // The fixture hands out sequential object IDs. Put the second recipient
    // on the opposite worker so this publication actually has two lanes.
    host.fresh("fixture");
    let second = rt.create(spec).unwrap();
    assert_ne!((iface_event::wake_partition(&second) % 2) as CpuId, full);
    let carriers = Arc::new(OneFullCpu {
        host: host.clone(),
        full,
        redirects: AtomicU64::new(0),
    });
    let _receiver = rt.enable_wake_receiver(carriers.clone(), 2, || {}, None, |e| panic!("{e:?}"));
    let mut event = rt.message_event(&first, &first, None, Value::U64(0)).unwrap();
    event.related.push(second);
    let cause = event.id.clone();
    host.publish(event).unwrap();
    // Both reservations get an admission carrier before a maintenance retry.
    assert_eq!(carriers.redirects.load(SeqCst), 1);
    assert_eq!(host.workers.lock().unwrap().len(), 2);
    host.join();
    let activities = host.activities.lock().unwrap();
    assert_eq!(activities.values().filter(|a| a.start.cause.as_ref() == Some(&cause)).count(), 2);
}

#[test]
fn independent_receivers_share_a_batch_without_reordering_an_owner() {
    let (rt, host) = setup();
    let program = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let a = rt.create(program.clone()).unwrap();
    host.fresh("fixture");
    let b = rt.create(program).unwrap();
    let receiver = rt.enable_wake_receiver(host.clone(), 2, || {}, None, |e| panic!("{e:?}"));
    receiver.enable_executor_dispatch();
    let mut event = rt.message_event(&a, &a, None, Value::Unit).unwrap();
    event.related.push(b);
    let cause = event.id.clone();
    host.publish(event).unwrap();
    assert_eq!(host.workers.lock().unwrap().len(), 2);
    let later = rt.send(&a, &a, None, Value::Unit).unwrap();
    // Let the second lane steal first. Neither lane owns a receipt until
    // it acquires the corresponding gate.
    let last = host.workers.lock().unwrap().pop_back().unwrap();
    last();
    host.join();
    let root = {
        let activities = host.activities.lock().unwrap();
        assert_eq!(activities.len(), 2);
        assert!(activities.values().all(|x| x.start.cause.as_ref() == Some(&cause)));
        activities.values().find(|x| x.start.agent == a).unwrap().id.clone()
    };
    host.cancel(&root).unwrap();
    host.join();
    receiver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
    assert_eq!(
        host.activities.lock().unwrap().values()
            .filter(|x| x.start.cause.as_ref() == Some(&later)).count(),
        1
    );
}

#[test]
fn aliased_partitions_can_progress_before_the_first_activation_returns() {
    use iface_event::{WakeMeasurements, WakeObserver};

    struct JoinPeer(Arc<HostFixture>, AtomicU64);
    impl WakeObserver for JoinPeer {
        fn started(&self, _: CpuId) -> Option<u64> { Some(0) }
        fn finished(&self, _: CpuId, _: u64) {}
        fn admitted(&self, _: CpuId, _: &ObjectId, _: u64, _: u64) {
            if self.1.fetch_add(1, SeqCst) == 0 {
                // Simulate a continuation waiting for its sibling. Run only
                // work already submitted, without returning to the first drain.
                self.0.join();
                assert_eq!(self.1.load(SeqCst), 2);
            }
        }
    }

    for refuse in [false, true] {
        let (rt, host) = setup();
        let program = spec(&rt, Arc::new(HarnessFn(|_| finished())));
        let first = rt.create(program.clone()).unwrap();
        let lane = iface_event::wake_partition(&first);
        let peer = core::iter::repeat_with(|| rt.create(program.clone()).unwrap())
            .take(64)
            .find(|id| iface_event::wake_partition(id) == (lane ^ 8))
            .unwrap();
        let receiver = rt.enable_wake_receiver(host.clone(), 2, || {}, None, |e| panic!("{e:?}"));
        receiver.enable_executor_dispatch();
        let seen = Arc::new(JoinPeer(host.clone(), AtomicU64::new(0)));
        let _observation = receiver.subscribe(seen.clone()).unwrap();
        let mut event = rt.message_event(&first, &first, None, Value::Unit).unwrap();
        event.related.push(peer);
        host.refuse_carrier.store(refuse, SeqCst);
        host.publish(event).unwrap();
        if refuse {
            assert!(host.workers.lock().unwrap().is_empty());
            receiver.retry_pending();
        }
        assert_eq!(host.workers.lock().unwrap().len(), 1);
        host.join();
        assert_eq!(seen.1.load(SeqCst), 2);
        assert_eq!(host.activities.lock().unwrap().len(), 2);
        assert!(host.wakes.lock().unwrap().is_empty());
    }
}

#[test]
fn manual_drain_retires_only_consumed_notices_before_automatic_retry() {
    let (rt, host) = setup();
    let driver = rt.enable_wake_receiver(host.clone(), 2, || {}, None, |e| panic!("{e:?}"));
    let program = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let first = rt.create(program.clone()).unwrap();
    let lane = iface_event::wake_partition(&first);
    let peer = core::iter::repeat_with(|| rt.create(program.clone()).unwrap())
        .take(64)
        .find(|id| iface_event::wake_partition(id) == (lane ^ 8))
        .unwrap();

    host.manual.store(true, SeqCst);
    rt.send(&first, &first, None, Value::Unit).unwrap();
    assert!(rt.wake_one().unwrap().is_some());
    let reads = host.wake_sequence_reads.load(SeqCst);
    driver.retry_pending();
    assert_eq!(host.wake_sequence_reads.load(SeqCst), reads);
    host.manual.store(false, SeqCst);
    driver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
    assert_eq!(host.wake_sequence_reads.load(SeqCst), reads + 1);
    driver.retry_pending();
    assert_eq!(host.wake_sequence_reads.load(SeqCst), reads + 1);

    // A consumed notice and a live one alias the same carrier, but not
    // the same partition. Only the still queued delivery needs dispatch.
    host.manual.store(true, SeqCst);
    let second = core::iter::repeat_with(|| rt.create(program.clone()).unwrap())
        .take(64)
        .find(|id| iface_event::wake_partition(id) == lane)
        .unwrap();
    rt.send(&first, &second, None, Value::Unit).unwrap();
    assert!(rt.wake_one().unwrap().is_some());
    let event = rt.send(&first, &peer, None, Value::Unit).unwrap();
    host.manual.store(false, SeqCst);
    driver.retry_pending();
    assert_eq!(host.workers.lock().unwrap().len(), 1);
    host.join();
    assert_eq!(
        host.activities.lock().unwrap().values()
            .filter(|a| a.start.cause.as_ref() == Some(&event)).count(),
        1
    );
    driver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
}

#[test]
fn coalesced_receiver_rearms_after_a_burst_manual_admission_and_refused_carriers() {
    let (rt, host) = setup();
    // Exercise receiver batching across independent owners. Each root
    // stays ready until the test executor claims it.
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let first = rt.create(spec.clone()).unwrap();
    let lane = iface_event::wake_partition(&first);
    let owners: Vec<_> = core::iter::once(first)
        .chain(
            core::iter::repeat_with(|| rt.create(spec.clone()).unwrap())
                .filter(|owner| iface_event::wake_partition(owner) == lane),
        )
        .take(68)
        .collect();
    let owner = &owners[0];
    let driver = rt.enable_wake_receiver(host.clone(), 4, || {}, None, |e| panic!("{e:?}"));
    for n in 0..64 {
        rt.send(owner, &owners[n as usize], None, Value::U64(n))
            .unwrap();
    }
    assert_eq!(host.workers.lock().unwrap().len(), 1);
    host.join();
    assert_eq!(host.activities.lock().unwrap().len(), 64);
    host.manual.store(true, SeqCst);
    rt.send(owner, &owners[64], None, Value::U64(64)).unwrap();
    assert!(rt.wake_one().unwrap().is_some());
    rt.send(owner, &owners[65], None, Value::U64(65)).unwrap();
    driver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
    host.manual.store(false, SeqCst);
    host.refuse_carrier.store(true, SeqCst);
    driver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
    driver.retry_pending();
    host.join();
    assert_eq!(host.activities.lock().unwrap().len(), 66);
    // Each burst runs one admission carrier and one activation carrier.
    assert_eq!(host.runs.load(SeqCst), 4);

    host.refuse_carrier.store(true, SeqCst);
    rt.send(owner, &owners[66], None, Value::U64(66)).unwrap();
    assert!(host.workers.lock().unwrap().is_empty());
    rt.send(owner, &owners[67], None, Value::U64(67)).unwrap();
    assert_eq!(host.workers.lock().unwrap().len(), 1);
    host.join();
    assert_eq!(host.activities.lock().unwrap().len(), 68);
    driver.retry_pending();
    assert!(host.workers.lock().unwrap().is_empty());
}

#[test]
fn terminal_notice_releases_bound_and_not_yet_bound_frames() {
    let (rt, host) = setup();
    let owner = rt
        .create(spec(&rt, Arc::new(HarnessFn(|_| finished()))))
        .unwrap();
    for before_bind in [false, true] {
        let cause = rt.send(&owner, &owner, None, Value::U64(0)).unwrap();
        let id = rt.wake_one().unwrap().unwrap();
        let shard = rt.host.owner(&owner);
        if before_bind {
            shard.with(|s| {
                assert_eq!(s.starting.capacity(), STARTING_RESERVE);
                s.starting.reserve_exact(STARTING_RESERVE * 2);
                let frame = s.frames.remove(&id).unwrap();
                s.starting.push(frame);
            });
        }
        host.cancel(&id).unwrap();
        assert!(rt.wake_one().unwrap().is_none());
        let activity = host.get(&id).unwrap();
        assert!(activity.start.parent.is_none());
        assert_eq!(shard.with(|s| s.starting.capacity()), STARTING_RESERVE);
        assert!(
            host.released
                .lock()
                .unwrap()
                .contains(&(id.clone(), iface_activity::ReleaseWhen::Now)),
            "terminal root harness activity must be released immediately"
        );
        assert_eq!(
            host.get(&id).unwrap().state,
            State::Ended(EndState::Cancelled)
        );
        assert!(
            !shard.has_frames.load(SeqCst),
            "terminal root frame was retained"
        );
        shard.with(|s| s.bind(&owner, &cause, &id));
        assert!(!shard.has_frames.load(SeqCst));
    }
}

#[test]
fn external_cancellation_releases_only_its_activation() {
    let (rt, host) = setup();
    let owner = rt
        .create(spec(&rt, Arc::new(HarnessFn(|_| finished()))))
        .unwrap();
    for n in 0..2 {
        rt.send(&owner, &owner, None, Value::U64(n)).unwrap();
    }
    let first = rt.wake_one().unwrap().unwrap();
    assert!(rt.wake_one().unwrap().is_none());
    assert_eq!(rt.active_count(&owner), 1);
    host.cancel(&first).unwrap();
    let second = rt.wake_one().unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(rt.active_count(&owner), 1);
    assert_eq!(host.next(0).unwrap().id, second);
    rt.run_step(&second).unwrap();
    assert_eq!(rt.active_count(&owner), 0);
}

#[test]
fn wait_releases_execution_and_resumes_same_harness_with_call_and_request_results() {
    let (rt, h) = setup();
    let inputs = Arc::new(Mutex::new(Vec::<Input>::new()));
    let captured = inputs.clone();
    let request = id("request", 44);
    let wait = WaitCondition::InterfaceReply(request.clone());
    let on = wait.clone();
    let agent_spec = spec(
        &rt,
        Arc::new(HarnessFn(move |input: Input| {
            let first = !input.events.is_empty();
            captured.lock().unwrap().push(input);
            if first {
                Ok(Step {
                    calls: vec![Call {
                        name: CONSOLE_WRITE.into(),
                        arguments: vec![Value::Text("waiting".into())],
                    }],
                    continuation: Continuation::Wait(on.clone()),
                })
            } else {
                finished()
            }
        })),
    );
    let a = rt.create(agent_spec.clone()).unwrap();
    assert_eq!(rt.active_count(&a), 0);
    rt.send(&a, &a, None, Value::U64(42)).unwrap();
    let activity = rt.wake_one().unwrap().unwrap();
    assert_eq!(h.next(0).unwrap().id, activity);
    rt.run_step(&activity).unwrap();
    assert_eq!(h.get(&activity).unwrap().state, State::Waiting(wait));
    rt.send(&a, &a, None, Value::U64(43)).unwrap();
    assert!(rt.wake_one().unwrap().is_none());
    assert!(h.next(0).is_none());
    let reply = Reply::Interface {
        request,
        result: Ok(CallOutcome::Returned(vec![Value::U64(99)])),
    };
    rt.deliver_reply(&activity, reply.clone()).unwrap();
    rt.deliver_reply(&activity, reply.clone()).unwrap();
    assert_eq!(h.next(0).unwrap().id, activity);
    rt.run_step(&activity).unwrap();
    let inputs = inputs.lock().unwrap();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].caller, inputs[1].caller);
    assert_eq!(inputs[0].context, agent_spec.context);
    assert_eq!(inputs[0].environment, agent_spec.environment);
    assert_eq!(inputs[0].events[0].content, Value::U64(42));
    assert!(inputs[1].events.is_empty());
    assert!(
        matches!(&inputs[1].results[..], [Reply::Interface {result: Ok(CallOutcome::Returned(v)), ..}, pending] if v.is_empty() && pending == &reply)
    );
    assert_eq!(rt.active_count(&a), 0);
    assert!(rt.wake_one().unwrap().is_some());
}

#[test]
fn early_reply_between_step_and_wait_registration_is_retained() {
    let (rt, h) = setup();
    let weak = Arc::downgrade(&rt);
    let request = id("model-request", 71);
    let agent_spec = spec(
        &rt,
        Arc::new(HarnessFn(move |input: Input| {
            if input.events.is_empty() {
                assert!(
                    matches!(&input.results[..], [Reply::Model {request: got}] if got == &request)
                );
                return finished();
            }
            weak.upgrade()
                .unwrap()
                .deliver_reply(
                    &input.caller.activity,
                    Reply::Model {
                        request: request.clone(),
                    },
                )
                .unwrap();
            Ok(Step {
                calls: vec![],
                continuation: Continuation::Wait(WaitCondition::Model(request.clone())),
            })
        })),
    );
    let a = rt.create(agent_spec).unwrap();
    rt.send(&a, &a, None, Value::Unit).unwrap();
    let activity = rt.wake_one().unwrap().unwrap();
    for _ in 0..2 {
        assert_eq!(h.next(0).unwrap().id, activity);
        rt.run_step(&activity).unwrap();
    }
    assert_eq!(rt.active_count(&a), 0);
}

#[test]
fn kernel_lifecycle_strong_bindings_and_failed_activation_retries_preserve_wake_order() {
    let (rt, h) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    Objects::register(&*h, Box::new(Storage::new("workspace"))).unwrap();
    let private = Objects::create(&*h, "workspace", data()).unwrap().id;
    let caller = CallContext {
        agent: id("boot", 1),
        activity: id("activity", 0),
    };
    let create = Call {
        name: CREATE.into(),
        arguments: vec![
            Value::Object(spec.program.id),
            Value::U64(3),
            Value::Object(spec.context.clone()),
            Value::Object(spec.environment),
            Value::Object(private.clone()),
        ],
    };
    h.fail_subscribe.store(true, SeqCst);
    assert!(rt.invoke(&caller, create.clone()).is_err());
    assert!(Objects::list(&*h, AGENT_KIND).unwrap().is_empty());
    assert!(Objects::read(&*h, &private, None).is_ok());
    let CallOutcome::Returned(values) = rt.invoke(&caller, create).unwrap() else {
        panic!()
    };
    let [Value::Object(a)] = &values[..] else {
        panic!()
    };
    let record = Objects::read(&*h, a, None).unwrap();
    let decoded = AgentSpec::decode(&record.data).unwrap();
    assert_eq!(decoded.private, vec![private.clone()]);
    assert_eq!(decoded.context, spec.context);
    for value in [1, 2] {
        rt.invoke(
            &caller,
            Call {
                name: SEND.into(),
                arguments: vec![Value::Object(a.clone()), Value::U64(value)],
            },
        )
        .unwrap();
    }
    h.fail_activity.store(true, SeqCst);
    assert_eq!(
        rt.wake_one(),
        Err(RuntimeError::Activity(ActivityError::Exhausted))
    );
    assert_eq!(rt.active_count(a), 0);
    let activity = rt.wake_one().unwrap().unwrap();
    assert_eq!(
        h.get(&activity).unwrap().start.cause.as_ref(),
        Some(&h.published.lock().unwrap()[0].id)
    );
    let delete = Call {
        name: DELETE.into(),
        arguments: vec![Value::Object(a.clone())],
    };
    rt.invoke(&caller, delete).unwrap();
    assert_eq!(
        Objects::read(&*h, &private, None),
        Err(ObjectError::NotFound)
    );
    assert_eq!(rt.active_count(a), 0);
    assert!(rt.wake_one().unwrap().is_none());
    assert!(h.subs.lock().unwrap().is_empty());
    assert_eq!(
        h.get(&activity).unwrap().state,
        State::Ended(EndState::Cancelled)
    );
}

#[test]
fn deleting_an_idle_agent_delivers_resource_callbacks_once_in_order() {
    use iface_object::AgentResourceOwners;
    let (rt, host) = setup();
    let spec = spec(&rt, Arc::new(HarnessFn(|_| finished())));
    let owner = rt.create(spec).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    for index in 0..2 {
        let calls = calls.clone();
        let observed = Arc::downgrade(&rt);
        rt.on_retirement(Arc::new(move |id| {
            let rt = observed.upgrade().unwrap();
            assert!(!rt.is_live(id));
            // Another drain may finish while this batch is still delivering.
            rt.reap_deleted().unwrap();
            assert!(rt.host.cleanup_pending.load(SeqCst));
            calls.lock().unwrap().push((index, id.clone()));
        }));
    }
    assert!(rt.is_live(&owner));
    host.delete(&owner).unwrap();
    assert!(rt.host.cleanup_pending.load(SeqCst));
    assert!(calls.lock().unwrap().is_empty());
    rt.reap_deleted().unwrap();
    assert!(!rt.host.cleanup_pending.load(SeqCst));
    rt.reap_deleted().unwrap();
    assert_eq!(*calls.lock().unwrap(), [(0, owner.clone()), (1, owner)]);
}
