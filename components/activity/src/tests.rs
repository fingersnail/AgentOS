mod concurrent;
use super::*;
use alloc::{boxed::Box, string::String, vec};
use iface_activity::State;
use iface_activity::{ActivityAttachment, ReleaseWhen};
use iface_event::{Delivery, Event, Subscription, UnobservedPublications};
use iface_kernel::Value;
use iface_measure::{Batch, Record};
use iface_object::{ContentHash, ObjectVersion};
use iface_stream::{BoundaryFrame, Exit};
use std::{
    sync::{
        Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
    thread,
};

struct HostLock<T = ActivityState>(Mutex<T>);
impl<T> Locked<T> for HostLock<T> {
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock().ok()?))
    }
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

struct ReleaseDropProbe {
    dispatcher: Weak<Dispatcher<HostLock>>,
    drops: Arc<AtomicUsize>,
    dropped_outside_lock: Arc<AtomicBool>,
}

impl Drop for ReleaseDropProbe {
    fn drop(&mut self) {
        let outside = self
            .dispatcher
            .upgrade()
            .is_some_and(|dispatcher| dispatcher.state.0.try_lock().is_ok());
        self.dropped_outside_lock.store(outside, SeqCst);
        self.drops.fetch_add(1, SeqCst);
    }
}

#[derive(Default)]
struct Host {
    now: AtomicU64,
    clock_step: u64,
    entropy: AtomicU64,
    fail_publish: AtomicBool,
    semantic: AtomicBool,
    events: Mutex<Vec<Event>>,
    records: Mutex<Vec<Record>>,
    measurements_off: AtomicBool,
    candidates: Mutex<Vec<Candidate>>,
    watched_activity: Mutex<Option<ObjectId>>,
    observe_all_activities: AtomicBool,
}

struct HostPublicationCounter(bool);
impl UnobservedPublications for HostPublicationCounter {
    fn is_unobserved(&self) -> bool {
        !self.0
    }
    fn count_activity_notices_on(&self, _: u32, _: usize) -> bool {
        self.is_unobserved()
    }
    fn count_object_event(&self, _: &ObjectId, _: &mut dyn FnMut() -> u128) -> bool {
        unreachable!()
    }
    fn count_events(&self, _: usize, _: &ObjectId, _: &mut dyn Iterator<Item = u128>) -> bool {
        unreachable!()
    }
}

impl Clock for Host {
    fn now_ns(&self) -> u64 {
        self.now.fetch_add(self.clock_step, SeqCst)
    }
}
impl Entropy for Host {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        bytes.copy_from_slice(&u128::from(self.entropy.fetch_add(1, SeqCst)).to_le_bytes());
        Ok(())
    }
}

impl Events for Host {
    fn unobserved_publications_for(
        &self,
        kind: &'static str,
        source: &ObjectId,
        _: &[ObjectId],
    ) -> Option<Arc<dyn UnobservedPublications>> {
        (kind == "activity.state").then(|| {
            Arc::new(HostPublicationCounter(
                self.observe_all_activities.load(SeqCst)
                    || self.watched_activity.lock().unwrap().as_ref() == Some(source),
            )) as Arc<dyn UnobservedPublications>
        })
    }

    fn publish(&self, event: Event) -> Result<Vec<Candidate>, EventError> {
        if self.fail_publish.load(SeqCst) {
            return Err(EventError::Exhausted);
        }
        let candidates = if self.semantic.load(SeqCst) {
            vec![Candidate {
                subscription: id("subscription", 1),
                event: event.id.clone(),
                condition: "相关".into(),
                receipt: None,
            }]
        } else {
            vec![]
        };
        self.events.lock().unwrap().push(event);
        Ok(candidates)
    }
    fn subscribe(&self, _: Subscription) -> Result<(), EventError> {
        unreachable!()
    }
    fn unsubscribe(&self, _: &ObjectId) -> Result<(), EventError> {
        unreachable!()
    }
    fn resolve(&self, _: Candidate, _: bool) -> Result<(), EventError> {
        unreachable!()
    }
    fn drain_with_overflow(&self, _: &ObjectId, _: Delivery, _: usize) -> (Vec<Event>, bool) {
        unreachable!()
    }
    fn remove_owner(&self, _: &ObjectId) {
        unreachable!()
    }
}

impl Measurements for Host {
    fn enabled(&self) -> bool {
        !self.measurements_off.load(SeqCst)
    }
    fn record(&self, record: Record) {
        self.records.lock().unwrap().push(record);
    }
    fn enable(&self, enabled: bool) {
        self.measurements_off.store(!enabled, SeqCst);
    }
    fn drain(&self, _: CpuId, _: usize) -> Batch {
        unreachable!()
    }
}

struct Carrier {
    busy: AtomicBool,
}
impl Carriers for Carrier {
    fn dispatch(&self, _: CpuId, step: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        if self.busy.swap(true, SeqCst) {
            return Err(PlatformError::Busy);
        }
        step();
        self.busy.store(false, SeqCst);
        Ok(())
    }
}

fn setup() -> (Arc<Dispatcher<HostLock>>, Arc<Host>) {
    // Each turn of the ordinary multi-CPU fixture is long enough for a peer
    // to steal. Deadline and age-boundary tests drive their clocks explicitly.
    setup_clock(ready::STEAL_AGE_NS)
}

fn setup_clock(clock_step: u64) -> (Arc<Dispatcher<HostLock>>, Arc<Host>) {
    let host = Arc::new(Host {
        clock_step,
        ..Default::default()
    });
    let sink = host.clone();
    let services = ActivityServices {
        clock: host.clone(),
        entropy: host.clone(),
        current_cpu: || 7,
        events: host.clone(),
        measurements: host.clone(),
        semantic_candidates: Arc::new(move |batch| sink.candidates.lock().unwrap().extend(batch)),
    };
    (
        Arc::new(
            Dispatcher::partitioned(
                HostLock(Mutex::default()),
                HostLock(Mutex::default()),
                |s| HostLock(Mutex::new(s)),
                services,
            )
            .with_cpu_queues(
                8,
                |q| HostLock(Mutex::new(q)),
                |w| HostLock(Mutex::new(w)),
            ),
        ),
        host,
    )
}

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}
fn position(step: u64) -> ResumeState {
    ResumeState::System {
        step,
        saved: vec![1, 2],
    }
}

struct ObservedExecutor {
    run: Box<dyn Fn(&Activity) + Send + Sync>,
    ended: Mutex<Vec<(ObjectId, EndState)>>,
}

impl EntryExecutor for ObservedExecutor {
    fn launch(
        &self,
        _: &CallContext,
        program: &ObjectVersion,
        _: &Entry,
        _: &ObjectId,
        _: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        Ok(program.id.clone())
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        (self.run)(activity);
        Ok(())
    }
    fn terminated(&self, activity: &Activity, result: &EndState) {
        self.ended
            .lock()
            .unwrap()
            .push((activity.id.clone(), result.clone()));
    }
}

#[test]
fn replied_caller_runs_before_receiver_cleanup_and_terminals_keep_their_order() {
    for cancel in [false, true] {
        let (d, _) = setup();
        d.bind_program_category(&start(None).program, ExecutorClass::BUILTIN.category)
            .unwrap();
        let caller = d.create(start(None)).unwrap();
        let claimed = d.next_shared(0).unwrap();
        let on = WaitCondition::InterfaceReply(id("interface-reply", 39));
        d.wait(&claimed.id, position(1), on.clone()).unwrap();
        let receiver = d.create(start(None)).unwrap();
        let dispatch = Arc::downgrade(&d);
        let (origin, receiving) = (caller.clone(), receiver.clone());
        let executor = Arc::new(ObservedExecutor {
            run: Box::new(move |activity| {
                let dispatch = dispatch.upgrade().unwrap();
                if activity.id == receiving {
                    assert_eq!(dispatch.signal(&on), [origin.clone()]);
                    assert!(dispatch.signal(&on).is_empty());
                    assert!(dispatch.finish_after_reply(&receiving, origin.clone()));
                } else {
                    assert_eq!(activity.id, origin);
                    assert!(matches!(
                        dispatch.get(&receiving).unwrap().state,
                        State::Running { .. }
                    ));
                    dispatch.finish(&origin, EndState::Completed(None)).unwrap();
                }
            }),
            ended: Mutex::default(),
        });
        d.register_category(ExecutorClass::BUILTIN, executor.clone())
            .unwrap();
        d.execute(&d.next_shared(0).unwrap()).unwrap();
        assert!(executor.ended.lock().unwrap().is_empty());
        if cancel {
            d.cancel(&caller).unwrap();
        } else {
            let resumed = d.next_shared(0).unwrap();
            assert_eq!(resumed.id, caller);
            assert!(executor.ended.lock().unwrap().is_empty());
            d.execute(&resumed).unwrap();
        }
        d.reclaim_reply_receivers();
        let expected = if cancel {
            EndState::Cancelled
        } else {
            EndState::Completed(None)
        };
        assert_eq!(
            *executor.ended.lock().unwrap(),
            [(receiver, EndState::Completed(None)), (caller, expected)]
        );
    }
}

#[test]
fn interface_reply_returns_to_the_callers_lane_and_remains_stealable() {
    let (dispatcher, host) = setup_clock(0);
    let caller = dispatcher.create(start(None)).unwrap();
    host.now.store(ready::STEAL_AGE_NS, SeqCst);
    assert_eq!(dispatcher.next(2).unwrap().id, caller);
    let reply = WaitCondition::InterfaceReply(id("request", 17));
    dispatcher.wait(&caller, position(1), reply.clone()).unwrap();
    assert_eq!(dispatcher.signal(&reply), [caller.clone()]);
    // The fixture signals from CPU 7 while the caller last ran on CPU 2.
    assert!(dispatcher.next(7).is_none());
    assert_eq!(dispatcher.next(2).unwrap().resume, position(1));

    dispatcher.wait(&caller, position(2), reply.clone()).unwrap();
    dispatcher
        .hint(ScheduleHint {
            activity: caller.clone(),
            priority: 0,
            cpu: Some(4),
        })
        .unwrap();
    dispatcher.signal(&reply);
    assert!(dispatcher.next(2).is_none());
    assert_eq!(dispatcher.next(4).unwrap().id, caller);
    dispatcher
        .hint(ScheduleHint {
            activity: caller.clone(),
            priority: 0,
            cpu: None,
        })
        .unwrap();
    dispatcher.wait(&caller, position(3), reply.clone()).unwrap();
    dispatcher.signal(&reply);
    host.now.fetch_add(ready::STEAL_AGE_NS, SeqCst);
    assert_eq!(dispatcher.next(3).unwrap().id, caller);
}

#[test]
fn carrier_entry_reports_actual_cpu_and_time_since_ready_only_when_measured() {
    let (d, host) = setup_clock(0);
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(|_| {}),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    host.now.store(110_000, SeqCst);
    let task = d.create(start(None)).unwrap();
    host.now.store(200_000, SeqCst);
    let claimed = d.next(2).unwrap();
    host.now.store(350_000, SeqCst);
    d.execute(&claimed).unwrap();
    let on = WaitCondition::InterfaceReply(id("request", 1));
    d.wait(&task, position(1), on.clone()).unwrap();
    host.now.store(500_000, SeqCst);
    d.signal(&on);
    host.now.store(590_000, SeqCst);
    let resumed = d.next(3).unwrap();
    host.now.store(600_000, SeqCst);
    d.execute(&resumed).unwrap();
    host.enable(false);
    d.yield_ready(&task, position(2)).unwrap();
    d.execute(&d.next(7).unwrap()).unwrap();
    let records = host.records.lock().unwrap();
    let ready: Vec<_> = records
        .iter()
        .filter(|r| r.kind == "activity.carrier.ready")
        .map(|r| (r.activity.as_ref(), r.cpu, r.time_ns))
        .collect();
    assert_eq!(
        ready,
        [(Some(&task), 7, 110_000), (Some(&task), 7, 500_000)]
    );
    let entries: Vec<_> = records
        .iter()
        .filter(|r| r.kind == "activity.carrier.enter")
        .map(|r| (r.activity.as_ref(), r.cpu, r.time_ns, r.value))
        .collect();
    assert_eq!(
        entries,
        [
            (Some(&task), 7, 350_000, 240_000),
            (Some(&task), 7, 600_000, 100_000)
        ]
    );
    assert!(
        records
            .iter()
            .any(|r| r.kind == "activity.wait.interface" && r.time_ns == 500_000)
    );
}

#[test]
fn cancellation_notifies_ready_waiting_and_recursive_children_once() {
    let (d, _) = setup();
    let executor = Arc::new(ObservedExecutor {
        run: Box::new(|_| {}),
        ended: Mutex::default(),
    });
    d.register_category(ExecutorClass::BUILTIN, executor.clone())
        .unwrap();
    let parent = d.create(start(None)).unwrap();
    let waiting = d.create(start(Some(&parent))).unwrap();
    let ready = d.create(start(Some(&waiting))).unwrap();
    let single = d.create(start(None)).unwrap();
    assert_eq!(d.next(0).unwrap().id, parent);
    assert_eq!(d.next(1).unwrap().id, waiting);
    d.wait(
        &waiting,
        position(2),
        WaitCondition::InterfaceReply(id("request", 42)),
    )
    .unwrap();
    d.cancel(&single).unwrap();
    d.cancel(&parent).unwrap();
    d.cancel(&parent).unwrap();
    let mut actual = executor.ended.lock().unwrap().clone();
    actual.sort_by_key(|(id, _)| id.clone());
    let expected = [parent, waiting, ready, single].map(|id| (id, EndState::Cancelled));
    assert_eq!(actual, expected);
}

#[test]
fn terminal_inside_execute_is_delivered_after_executor_returns() {
    for result in [
        EndState::Completed(None),
        EndState::Failed("stopped".into()),
        EndState::Cancelled,
    ] {
        let (d, _) = setup();
        let dispatcher = Arc::downgrade(&d);
        let executor: Arc<ObservedExecutor> =
            Arc::new_cyclic(|me: &alloc::sync::Weak<ObservedExecutor>| {
                let me = me.clone();
                let result = result.clone();
                ObservedExecutor {
                    run: Box::new(move |activity| {
                        dispatcher
                            .upgrade()
                            .unwrap()
                            .finish(&activity.id, result.clone())
                            .unwrap();
                        assert!(me.upgrade().unwrap().ended.lock().unwrap().is_empty());
                    }),
                    ended: Mutex::default(),
                }
            });
        d.register_category(ExecutorClass::BUILTIN, executor.clone())
            .unwrap();
        let id = d.create(start(None)).unwrap();
        d.execute(&d.next(0).unwrap()).unwrap();
        d.finish(&id, result.clone()).unwrap();
        assert_eq!(*executor.ended.lock().unwrap(), [(id, result)]);
    }
}

#[test]
fn cancellation_during_a_claim_keeps_its_result_and_other_executor_errors_propagate() {
    struct Failing(alloc::sync::Weak<Dispatcher<HostLock>>);
    impl EntryExecutor for Failing {
        fn launch(
            &self,
            _: &CallContext,
            _: &ObjectVersion,
            _: &Entry,
            _: &ObjectId,
            _: Option<&ObjectId>,
        ) -> Result<ObjectId, ObjectError> {
            unreachable!()
        }
        fn execute(&self, activity: &Activity) -> Result<(), String> {
            if activity.start.parent.is_some() {
                self.0.upgrade().unwrap().cancel(&activity.id).unwrap();
            }
            Err("step rejected".into())
        }
    }
    let (d, _) = setup();
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(Failing(Arc::downgrade(&d))),
    )
    .unwrap();
    let parent = d.create(start(None)).unwrap();
    let child = d.create(start(Some(&parent))).unwrap();
    let watch = d.watch_reclamation(&parent).unwrap().unwrap();
    assert_eq!(d.execute(&d.next(0).unwrap()), Err("step rejected".into()));
    assert_eq!(
        d.get(&parent).unwrap().state,
        State::Ended(EndState::Failed("step rejected".into()))
    );
    assert_eq!(watch.result.terminal(), None);
    let end = watch
        .result
        .ended_at_ns()
        .expect("terminal before reclamation");
    assert_eq!(
        d.watch_reclamation(&parent)
            .unwrap()
            .unwrap()
            .result
            .ended_at_ns(),
        Some(end)
    );
    let claim = d.next(0).unwrap();
    assert_eq!(claim.id, child);
    d.execute(&claim).unwrap();
    assert_eq!(
        d.get(&child).unwrap().state,
        State::Ended(EndState::Cancelled)
    );
    d.execute(&claim).unwrap();
    d.release(&parent, iface_activity::ReleaseWhen::Now)
        .unwrap();
    assert_eq!(
        watch.result.terminal(),
        Some(EndState::Failed("step rejected".into()))
    );
}
fn start(parent: Option<&ObjectId>) -> Start {
    Start {
        agent: id("agent", 1),
        program: ObjectVersion {
            id: id("program", 2),
            version: 1,
        },
        environment: id("environment", 3),
        input: None,
        cause: Some(id("event", 50)),
        parent: parent.cloned(),
        resume: position(0),
    }
}

#[test]
fn direct_call_checks_each_activity_partition_and_ignores_terminal_rows() {
    let (dispatch, _) = setup();
    let owner = id("agent", 42);
    let mut live = Vec::new();
    for _ in 0..rows::SHARDS + 1 {
        let mut child = start(None);
        child.agent = owner.clone();
        live.push(dispatch.create(child).unwrap());
    }
    assert_eq!(dispatch.owner_idle(&id("other", 42)), Some(true));
    for activity in live {
        assert_eq!(dispatch.owner_idle(&owner), Some(false));
        dispatch.cancel(&activity).unwrap();
    }
    assert_eq!(dispatch.owner_idle(&owner), Some(true));
}

#[test]
fn solitary_activity_keeps_its_key_when_another_row_needs_an_index() {
    let mut rows = super::rows::Rows::default();
    let first = id("activity", 1);
    let other = id("activity", 17);
    let entry =
        |id: &ObjectId| super::scheduler::Entry::prepare(id.clone(), start(None), vec![], None);
    rows.insert(&first, entry(&first));
    let key = rows.key(&first).unwrap();
    assert_eq!(rows.values().count(), 1);
    assert!(rows.vacant_direct(first.random).is_none());
    assert!(rows.vacant_direct(other.random).is_some());
    assert!(rows.remove(&other).is_none());
    rows.insert(&other, entry(&other));
    assert_eq!(rows.len(), 2);
    assert!(rows.at(key).is_some());
    rows.remove(&first).unwrap();
    assert!(rows.at(key).is_none());
    assert!(rows.get(&other).is_some());
}

#[test]
fn drained_shards_release_their_peak_row_storage() {
    let mut rows = super::rows::Rows::default();
    for count in [1, 8, 32, 64] {
        let ids: Vec<_> = (0..count).map(|n| id("activity", n * 16)).collect();
        for id in &ids {
            rows.insert(
                id,
                super::scheduler::Entry::prepare(id.clone(), start(None), vec![], None),
            );
        }
        assert!(rows.reserved_slots() >= ids.len());
        for id in &ids {
            rows.remove(id).unwrap();
        }
        assert_eq!(rows.reserved_slots(), 0);
    }
}

#[test]
fn ranked_ticket_still_addresses_its_activity_after_shard_compaction() {
    let mut rows = super::rows::Rows::default();
    let ids: Vec<_> = (0..80).map(|n| id("activity", n * 16)).collect();
    for id in &ids {
        rows.insert(
            id,
            super::scheduler::Entry::prepare(id.clone(), start(None), vec![], None),
        );
    }
    let retained = rows.key(&ids[79]).unwrap();
    let removed = rows.key(&ids[0]).unwrap();
    for id in &ids[..64] {
        rows.remove(id).unwrap();
    }
    assert!(rows.at(removed).is_none());
    assert!(core::ptr::eq(
        rows.get(&ids[79]).unwrap(),
        rows.at(retained).unwrap()
    ));
    rows.at_mut(retained)
        .unwrap()
        .attachment
        .push(Arc::new(7u64));
    assert_eq!(
        rows.get(&ids[79]).unwrap().attachment[0].downcast_ref::<u64>(),
        Some(&7)
    );
}

#[test]
fn unchanged_system_continuation_can_reuse_a_previous_running_snapshot() {
    let (dispatcher, host) = setup();
    host.measurements_off.store(true, SeqCst);
    let mut setup = start(None);
    setup.resume = ResumeState::System {
        step: 3,
        saved: vec![],
    };
    let id = dispatcher.create(setup).unwrap();
    let running = dispatcher.next_shared(2).unwrap();
    dispatcher.yield_ready(&id, running.resume.clone()).unwrap();
    assert!(!dispatcher.is_ended(&id).unwrap());
    let again = dispatcher.next_shared(2).unwrap();
    assert!(Arc::ptr_eq(&running, &again));
    dispatcher.finish(&id, EndState::Completed(None)).unwrap();
    assert!(dispatcher.is_ended(&id).unwrap());
    assert_eq!(running.state, State::Running { cpu: 2 });
}

#[test]
fn running_carrier_keeps_its_snapshot_until_the_waiter_is_observed() {
    let (dispatcher, _) = setup();
    let mut spec = start(None);
    spec.resume = ResumeState::System {
        step: 1,
        saved: vec![7; 128 * 1024],
    };
    let id = dispatcher.create(spec).unwrap();
    let running = dispatcher.next_shared(0).unwrap();
    let references = Arc::strong_count(&running);
    let on = WaitCondition::InterfaceReply(id.clone());
    dispatcher.wait(&id, position(2), on.clone()).unwrap();
    assert!(references >= 2);
    assert_eq!(Arc::strong_count(&running), references);
    assert_eq!(running.state, State::Running { cpu: 0 });
    let waiting = dispatcher.get_shared(&id).unwrap();
    assert_eq!(waiting.state, State::Waiting(on));
    assert_eq!(waiting.resume, position(2));
    assert_eq!(waiting.start, running.start);
    assert!(!Arc::ptr_eq(&running, &waiting));
    assert!(Arc::ptr_eq(&waiting, &dispatcher.get_shared(&id).unwrap()));
}

#[test]
fn source_watch_emits_only_that_activity_transitions() {
    let (dispatcher, host) = setup();
    host.measurements_off.store(true, SeqCst);
    *host.watched_activity.lock().unwrap() = Some(id("activity", 0));

    let watched = dispatcher.create(start(None)).unwrap();
    let other = dispatcher.create(start(None)).unwrap();
    assert_eq!(watched, id("activity", 0));
    assert_ne!(watched, other);

    let events = host.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|event| event.source == watched));
}

#[test]
fn release_waits_for_running_descendants_then_reclaims_the_subtree() {
    let (dispatcher, _) = setup();
    let parent = dispatcher.create(start(None)).unwrap();
    let child = dispatcher.create(start(Some(&parent))).unwrap();
    let running = dispatcher.next(0).unwrap();
    assert_eq!(running.id, parent);
    dispatcher.release(&parent, ReleaseWhen::Now).unwrap();
    dispatcher.release(&parent, ReleaseWhen::Now).unwrap();
    dispatcher
        .finish(&parent, EndState::Completed(None))
        .unwrap();
    assert!(dispatcher.get(&parent).is_ok());
    dispatcher.cancel(&child).unwrap();
    assert!(matches!(
        dispatcher.get(&parent),
        Err(ActivityError::Unknown)
    ));
    assert!(matches!(
        dispatcher.get(&child),
        Err(ActivityError::Unknown)
    ));
}

#[test]
fn child_created_after_subtree_release_completes_reclamation_from_its_row() {
    let (d, _) = setup();
    let root = d.create(start(None)).unwrap();
    let child = d.create(start(Some(&root))).unwrap();
    d.release(&root, ReleaseWhen::Now).unwrap();
    let grandchild = d.create(start(Some(&child))).unwrap();
    for id in [&root, &child] {
        assert_eq!(&d.next(0).unwrap().id, id);
        d.finish(id, EndState::Completed(None)).unwrap();
        assert!(d.get(&root).is_ok());
    }
    assert_eq!(d.next(1).unwrap().id, grandchild);
    d.finish(&grandchild, EndState::Completed(None)).unwrap();
    for id in [&root, &child, &grandchild] {
        assert!(matches!(d.get(id), Err(ActivityError::Unknown)));
    }
}

#[test]
fn release_preserves_terminal_notifications_already_queued() {
    let (dispatcher, host) = setup();
    host.observe_all_activities.store(true, SeqCst);
    host.fail_publish.store(true, SeqCst);
    let activity = dispatcher.create(start(None)).unwrap();
    dispatcher.cancel(&activity).unwrap();
    dispatcher.release(&activity, ReleaseWhen::Now).unwrap();
    assert!(matches!(
        dispatcher.get(&activity),
        Err(ActivityError::Unknown)
    ));

    host.fail_publish.store(false, SeqCst);
    dispatcher.flush_notifications().unwrap();
    let events = host.events.lock().unwrap();
    assert_eq!(
        events.iter().map(state_name).collect::<Vec<_>>(),
        ["created", "ready", "cancelled"]
    );
}

#[test]
fn release_during_carrier_finish_defers_removal_without_blocking() {
    let (dispatcher, _) = setup();
    let weak = Arc::downgrade(&dispatcher);
    let visible_during_finish = Arc::new(AtomicBool::new(false));
    let observed = visible_during_finish.clone();
    dispatcher
        .register_category(
            ExecutorClass::BUILTIN,
            Arc::new(ObservedExecutor {
                run: Box::new(move |activity| {
                    let dispatcher = weak.upgrade().unwrap();
                    dispatcher
                        .finish(&activity.id, EndState::Completed(None))
                        .unwrap();
                    dispatcher.release(&activity.id, ReleaseWhen::Now).unwrap();
                    observed.store(dispatcher.get(&activity.id).is_ok(), SeqCst);
                }),
                ended: Mutex::default(),
            }),
        )
        .unwrap();
    let activity = dispatcher.create(start(None)).unwrap();
    let claim = dispatcher.next(0).unwrap();
    dispatcher.execute(&claim).unwrap();

    assert!(visible_during_finish.load(SeqCst));
    assert!(matches!(
        dispatcher.get(&activity),
        Err(ActivityError::Unknown)
    ));
}

#[test]
fn with_parent_release_waits_for_parent_terminal_then_reclaims_child() {
    let (dispatcher, _) = setup();
    let parent = dispatcher.create(start(None)).unwrap();
    let child = dispatcher.create(start(Some(&parent))).unwrap();
    dispatcher.release(&child, ReleaseWhen::WithParent).unwrap();
    assert!(dispatcher.get(&child).is_ok());

    dispatcher.cancel(&parent).unwrap();
    assert!(dispatcher.get(&parent).is_ok());
    assert!(matches!(
        dispatcher.get(&child),
        Err(ActivityError::Unknown)
    ));
    assert!(
        !dispatcher
            .state
            .with(|state| state.has_child(&parent, &child))
    );
}

#[test]
fn with_parent_child_is_reclaimed_when_parent_finishes_normally() {
    let (dispatcher, _) = setup();
    let parent = dispatcher.create(start(None)).unwrap();
    let child = dispatcher.create(start(Some(&parent))).unwrap();
    dispatcher.release(&child, ReleaseWhen::WithParent).unwrap();

    assert_eq!(dispatcher.next(0).unwrap().id, parent);
    assert_eq!(dispatcher.next(0).unwrap().id, child);
    dispatcher
        .finish(&child, EndState::Completed(None))
        .unwrap();
    assert!(dispatcher.get(&child).is_ok());

    dispatcher
        .finish(&parent, EndState::Completed(None))
        .unwrap();

    assert!(dispatcher.get(&parent).is_ok());
    assert!(matches!(
        dispatcher.get(&child),
        Err(ActivityError::Unknown)
    ));
}

#[test]
fn released_ancestor_is_reclaimed_after_last_descendant_finishes_normally() {
    let (dispatcher, _) = setup();
    let ancestor = dispatcher.create(start(None)).unwrap();
    let descendant = dispatcher.create(start(Some(&ancestor))).unwrap();
    assert_ne!(rows::index(&ancestor), rows::index(&descendant));
    dispatcher.release(&ancestor, ReleaseWhen::Now).unwrap();

    assert_eq!(dispatcher.next(0).unwrap().id, ancestor);
    dispatcher
        .finish(&ancestor, EndState::Completed(None))
        .unwrap();
    assert!(dispatcher.get(&ancestor).is_ok());

    assert_eq!(dispatcher.next(0).unwrap().id, descendant);
    dispatcher
        .finish(&descendant, EndState::Completed(None))
        .unwrap();

    assert!(matches!(
        dispatcher.get(&ancestor),
        Err(ActivityError::Unknown)
    ));
    assert!(matches!(
        dispatcher.get(&descendant),
        Err(ActivityError::Unknown)
    ));
}

#[test]
fn released_attachment_is_readable_then_dropped_once_outside_scheduler_lock() {
    let (dispatcher, _) = setup();
    let drops = Arc::new(AtomicUsize::new(0));
    let dropped_outside_lock = Arc::new(AtomicBool::new(false));
    let attachment: ActivityAttachment = Arc::new(ReleaseDropProbe {
        dispatcher: Arc::downgrade(&dispatcher),
        drops: drops.clone(),
        dropped_outside_lock: dropped_outside_lock.clone(),
    });
    let extra: ActivityAttachment = Arc::new(String::from("version pin"));
    let extra_weak = Arc::downgrade(&extra);
    let activity = dispatcher
        .create_with_attachments(start(None), vec![attachment.clone(), extra.clone()])
        .unwrap();
    let found = dispatcher.attachment(&activity).unwrap();
    assert!(Arc::ptr_eq(&attachment, &found));
    drop(found);
    let found = dispatcher.attachments(&activity);
    assert_eq!(found.len(), 2);
    assert!(Arc::ptr_eq(&extra, &found[1]));
    drop(found);
    drop(attachment);
    drop(extra);

    dispatcher.cancel(&activity).unwrap();
    dispatcher.release(&activity, ReleaseWhen::Now).unwrap();
    assert!(dispatcher.attachment(&activity).is_none());
    assert_eq!(drops.load(SeqCst), 1);
    assert!(dropped_outside_lock.load(SeqCst));
    assert!(extra_weak.upgrade().is_none());
}

#[test]
fn a_lagging_notification_sender_bounds_one_activity_and_pauses_it_ready() {
    let (dispatcher, host) = setup();
    host.measurements_off.store(true, SeqCst);
    host.fail_publish.store(true, SeqCst);
    host.observe_all_activities.store(true, SeqCst);
    let activity = dispatcher.create(start(None)).unwrap();
    let wait = WaitCondition::InterfaceReply(id("request", 90));

    for _ in 0..100 {
        if dispatcher.next(0).is_none() {
            break;
        }
        dispatcher
            .wait(&activity, position(0), wait.clone())
            .unwrap();
        dispatcher.signal(&wait);
    }

    let stats = dispatcher.notification_backpressure();
    assert!(stats.max_pending <= 64, "{stats:?}");
    assert!(stats.max_pending >= 32, "{stats:?}");
    assert_eq!(dispatcher.get(&activity).unwrap().state, State::Ready);
    assert!(dispatcher.next(0).is_none());
}

#[test]
fn ten_thousand_terminal_activities_are_released_without_record_growth() {
    let (dispatcher, host) = setup();
    host.measurements_off.store(true, SeqCst);
    for _ in 0..10_000 {
        let activity = dispatcher.create(start(None)).unwrap();
        dispatcher.cancel(&activity).unwrap();
        dispatcher.release(&activity, ReleaseWhen::Now).unwrap();
        assert!(matches!(
            dispatcher.get(&activity),
            Err(ActivityError::Unknown)
        ));
    }
    let (records, child_lists) = dispatcher
        .state
        .with(|state| (state.records.len(), state.child_link_count()));
    assert_eq!(records, 0);
    assert_eq!(child_lists, 0);
}

#[test]
fn activity_usage_counts_records_and_parent_links_including_terminal_records() {
    let (dispatcher, _) = setup();
    let parent = dispatcher.create(start(None)).unwrap();
    let child = dispatcher.create(start(Some(&parent))).unwrap();

    let usage = dispatcher.activity_usage().unwrap();
    assert_eq!(
        (usage.records, usage.children, usage.entries.len()),
        (2, 1, 2)
    );

    dispatcher.cancel(&child).unwrap();
    let usage = dispatcher.activity_usage().unwrap();
    assert_eq!(
        (usage.records, usage.children, usage.entries.len()),
        (2, 1, 2)
    );
}

#[test]
fn carrier_runs_ready_work_while_the_original_step_waits() {
    let (dispatcher, _) = setup();
    let on = WaitCondition::InterfaceReply(id("request", 7));
    let weak = Arc::downgrade(&dispatcher);
    let condition = on.clone();
    let executor = Arc::new(ObservedExecutor {
        run: Box::new(move |activity| {
            let d = weak.upgrade().unwrap();
            if activity.resume == position(0) {
                d.wait(&activity.id, position(22), condition.clone())
                    .unwrap();
            } else {
                d.finish(&activity.id, EndState::Completed(None)).unwrap();
            }
        }),
        ended: Mutex::default(),
    });
    dispatcher
        .register_category(ExecutorClass::BUILTIN, executor.clone())
        .unwrap();
    let first = dispatcher.create(start(None)).unwrap();
    let second = dispatcher
        .create(Start {
            resume: position(1),
            ..start(None)
        })
        .unwrap();
    let carrier = Carrier {
        busy: AtomicBool::new(false),
    };
    let runner = dispatcher.clone();
    dispatch_on(&carrier, dispatcher.clone(), 7, move |activity| {
        runner.execute(&activity).unwrap()
    })
    .unwrap();
    assert_eq!(
        dispatcher.get(&first).unwrap().state,
        State::Waiting(on.clone())
    );
    dispatcher.enable_carriers(Arc::new(carrier), 8, || {}, |error| panic!("{error}"));
    dispatcher.delegate_to_executor(&second);
    assert_eq!(
        *executor.ended.lock().unwrap(),
        [(second.clone(), EndState::Completed(None))]
    );
    assert_eq!(dispatcher.signal(&on), [first.clone()]);
    let resumed = dispatcher.next(7).unwrap();
    assert_eq!(resumed.id, first);
    assert_eq!(resumed.resume, position(22));
    let mut stale = resumed.clone();
    stale.resume = position(0);
    // The dispatcher's validated row supplies the continuation even when
    // another holder still has an older snapshot of this activity.
    dispatcher.execute(&stale).unwrap();
    assert_eq!(
        dispatcher.get(&id("agent", first.random)),
        Err(ActivityError::Unknown)
    );
    assert_eq!(
        *executor.ended.lock().unwrap(),
        [
            (second, EndState::Completed(None)),
            (first, EndState::Completed(None))
        ]
    );
}

fn state_name(e: &Event) -> &str {
    let value = &e.attributes.iter().find(|a| a.name == "to").unwrap().value;
    let Value::Text(name) = value else {
        panic!("expected state name")
    };
    name
}

#[test]
fn carrier_refusal_keeps_fifo_and_wait_releases_carrier_with_owned_registers() {
    let (dispatcher, host) = setup_clock(0);
    host.observe_all_activities.store(true, SeqCst);
    let activity = dispatcher.create(start(None)).unwrap();
    let other = dispatcher.create(start(None)).unwrap();
    let carrier = Carrier { busy: true.into() };
    assert_eq!(
        dispatch_on(&carrier, dispatcher.clone(), 7, |_| panic!("refused")),
        Err(PlatformError::Busy)
    );
    assert_eq!(
        dispatcher.ready_queue(),
        vec![activity.clone(), other.clone()]
    );
    carrier.busy.store(false, SeqCst);
    let on = WaitCondition::InterfaceReply(id("request", 1));
    let saved = ResumeState::Stream {
        fragment: ContentHash([0x42; 32]),
        instruction: 5,
        frame: BoundaryFrame {
            registers: (8..16).collect(),
            vectors: vec![[3; 16]; 8],
        },
    };
    let pause = dispatcher.clone();
    let checkpoint = saved.clone();
    let condition = on.clone();
    let first = activity.clone();
    dispatch_on(&carrier, dispatcher.clone(), 7, move |running| {
        assert_eq!(running.id, first);
        assert_eq!(running.state, State::Running { cpu: 7 });
        pause.wait(&running.id, checkpoint, condition).unwrap();
    })
    .unwrap();
    assert_eq!(
        dispatcher.get(&activity).unwrap().state,
        State::Waiting(on.clone())
    );
    assert_eq!(
        dispatcher.ready(&activity),
        Err(ActivityError::InvalidTransition)
    );
    let finish = dispatcher.clone();
    dispatch_on(&carrier, dispatcher.clone(), 7, move |running| {
        assert_eq!(running.id, other);
        finish
            .finish(&running.id, EndState::Failed("error".into()))
            .unwrap();
    })
    .unwrap();
    host.now.store(30, SeqCst);
    assert_eq!(dispatcher.signal(&on), vec![activity.clone()]);
    assert!(dispatcher.signal(&on).is_empty());
    let finish = dispatcher.clone();
    dispatch_on(&carrier, dispatcher.clone(), 7, move |running| {
        assert_eq!(running.resume, saved);
        finish
            .finish(&running.id, EndState::Completed(Some(id("result", 9))))
            .unwrap();
    })
    .unwrap();
    let events = host.events.lock().unwrap();
    let changes: Vec<_> = events.iter().filter(|e| e.source == activity).collect();
    assert_eq!(
        changes.iter().map(|e| state_name(e)).collect::<Vec<_>>(),
        [
            "created",
            "ready",
            "running",
            "waiting",
            "ready",
            "running",
            "completed"
        ]
    );
    assert_eq!(
        changes.last().unwrap().content,
        Value::Object(id("result", 9))
    );
    let records = host.records.lock().unwrap();
    let state_records: Vec<_> = records
        .iter()
        .filter(|r| r.kind != "activity.carrier.ready")
        .collect();
    assert_eq!(state_records.len(), events.len());
    for (event, record) in events.iter().zip(state_records) {
        assert_eq!(record.cause.as_ref(), Some(&event.id));
        assert_eq!(record.activity.as_ref(), Some(&event.source));
        assert_eq!(record.cpu, 7);
        assert_eq!(record.time_ns, event.time_ns);
    }
    let waited = records
        .iter()
        .find(|r| r.kind == "activity.wait.interface")
        .unwrap();
    assert_eq!(waited.value, 30);
}

#[test]
fn all_external_waits_resume_only_on_corresponding_signal() {
    let (d, _) = setup();
    let conditions = [
        WaitCondition::Event {
            subscription: id("subscription", 7),
        },
        WaitCondition::Model(id("request", 7)),
        WaitCondition::InterfaceReply(id("request", 7)),
        WaitCondition::Code {
            flow: id("flow", 7),
            edge: Exit {
                fragment: ContentHash([0; 32]),
                number: 0,
            },
        },
        WaitCondition::Binding {
            environment: id("environment", 7),
            name: "data".into(),
        },
        WaitCondition::StreamFault {
            activity: id("activity", 7),
        },
        WaitCondition::StreamFault {
            activity: id("activity", 8),
        },
    ];
    let mut activities = Vec::new();
    for (i, condition) in conditions.iter().enumerate() {
        let a = d.create(start(None)).unwrap();
        assert_eq!(d.next(0).unwrap().id, a);
        d.wait(&a, position(i as u64 + 1), condition.clone())
            .unwrap();
        activities.push(a);
    }
    assert!(d.next(0).is_none());
    assert!(
        d.signal(&WaitCondition::Binding {
            environment: id("environment", 7),
            name: "other".into()
        })
        .is_empty()
    );
    for (condition, a) in conditions.iter().zip(&activities).rev() {
        if let WaitCondition::Model(request) = condition {
            assert!(
                d.graph()
                    .dependencies
                    .contains(&(a.clone(), request.clone()))
            );
        }
        assert_eq!(d.signal(condition).as_slice(), core::slice::from_ref(a));
    }
    for (i, a) in activities.iter().enumerate().rev() {
        let resumed = d.next(1).unwrap();
        assert_eq!(&resumed.id, a);
        assert_eq!(resumed.resume, position(i as u64 + 1));
    }
}

#[test]
fn event_subscription_waits_filter_notifications_by_exact_subscription() {
    let (d, _) = setup();
    let subscription = id("subscription", 71);
    let activity = d.create(start(None)).unwrap();
    assert_eq!(d.next(0).unwrap().id, activity);
    d.wait(
        &activity,
        position(72),
        WaitCondition::Event {
            subscription: subscription.clone(),
        },
    )
    .unwrap();

    d.signal_subscriptions(&[id("subscription", 72)]);
    assert!(d.next(0).is_none());
    assert_eq!(
        d.get(&activity).unwrap().state,
        State::Waiting(WaitCondition::Event {
            subscription: subscription.clone(),
        })
    );

    d.signal_subscriptions(&[subscription]);
    assert_eq!(d.next(0).unwrap().id, activity);
}

#[test]
fn checkpoint_yield_preserves_position_and_fifo_across_cpus() {
    let (d, _) = setup();
    let a = d.create(start(None)).unwrap();
    let b = d.create(start(None)).unwrap();
    assert_eq!(d.next(0).unwrap().id, a);
    d.yield_ready(&a, position(19)).unwrap();
    assert_eq!(
        d.yield_ready(&a, position(20)),
        Err(ActivityError::InvalidTransition)
    );
    assert_eq!(d.next(0).unwrap().id, b);
    let resumed = d.next(1).unwrap();
    assert_eq!(resumed.id, a);
    assert_eq!(resumed.resume, position(19));
    assert!(d.next(1).is_none());
}

#[test]
fn an_exact_wait_deadline_handles_late_registration_and_cancellation() {
    let (d, host) = setup_clock(0);
    let id = d.create(start(None)).unwrap();
    d.next(7).unwrap();
    let on = WaitCondition::Model(id.clone());
    d.set_wait_deadline(&on, Some(10)).unwrap();
    d.set_wait_deadline(&on, Some(15)).unwrap();
    assert!(!d.timer_due(10));
    host.now.store(15, SeqCst);
    assert!(
        d.signal(&WaitCondition::Timer { deadline_ns: 15 })
            .is_empty()
    );
    d.wait(&id, position(1), on.clone()).unwrap();
    assert_eq!(d.next(7).unwrap().resume, position(1));
    d.set_wait_deadline(&on, None).unwrap();
    d.wait(&id, position(2), on.clone()).unwrap();
    assert!(!d.timer_due(20));
    assert_eq!(d.signal(&on), [id]);
}

#[test]
fn installing_queues_preserves_expired_keys_and_pending_deadlines() {
    let (d, host) = setup_clock(0);
    let expired = WaitCondition::Model(id("test", 3));
    let pending = WaitCondition::InterfaceReply(id("test", 11));
    d.set_wait_deadline(&expired, Some(5)).unwrap();
    d.set_wait_deadline(&pending, Some(8)).unwrap();
    host.now.store(5, SeqCst);
    assert!(
        d.signal(&WaitCondition::Timer { deadline_ns: 5 })
            .is_empty()
    );
    let d = Arc::try_unwrap(d).ok().unwrap().with_cpu_queues(
        8,
        |lane| HostLock(Mutex::new(lane)),
        |lane| HostLock(Mutex::new(lane)),
    );
    assert!(!d.timer_due(5));
    assert!(d.timer_due(8));
    let activity = d.create(start(None)).unwrap();
    d.next(7).unwrap();
    d.wait(&activity, position(1), expired).unwrap();
    assert_eq!(d.next(7).unwrap().id, activity);
    d.set_wait_deadline(&pending, None).unwrap();
    assert!(!d.timer_due(8));
}

#[test]
fn earliest_wait_replaces_the_cpu_alarm_on_register_cancel_and_expiry() {
    use iface_platform::{InterruptHandler, TimerMode};
    #[derive(Default)]
    struct Alarms(Mutex<Vec<(CpuId, u64)>>);
    impl Interrupts for Alarms {
        fn register(&self, _: u8, _: InterruptHandler) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn arm(&self, _: CpuId, _: u64, _: TimerMode) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn disarm(&self, _: CpuId) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn wake_at(&self, cpu: CpuId, at: u64) -> Result<(), PlatformError> {
            self.0.lock().unwrap().push((cpu, at));
            Ok(())
        }
    }
    let (dispatcher, host) = setup_clock(0);
    let alarms = Arc::new(Alarms::default());
    let d = Arc::try_unwrap(dispatcher)
        .ok()
        .unwrap()
        .with_deadline_cpus(alarms.clone(), 2..=2);
    let a = d.create(start(None)).unwrap();
    let b = d.create(start(None)).unwrap();
    assert_eq!(d.next(7).unwrap().id, a);
    d.wait(&a, position(1), WaitCondition::Timer { deadline_ns: 100 })
        .unwrap();
    assert_eq!(d.next(7).unwrap().id, b);
    d.wait(&b, position(1), WaitCondition::Timer { deadline_ns: 200 })
        .unwrap();
    let on = WaitCondition::Model(id("request", 1));
    d.set_wait_deadline(&on, Some(50)).unwrap();
    d.set_wait_deadline(&on, Some(150)).unwrap();
    d.cancel(&a).unwrap();
    d.set_wait_deadline(&on, None).unwrap();
    host.now.store(200, SeqCst);
    assert!(d.next(7).is_none());
    assert_eq!(
        d.signal(&WaitCondition::Timer { deadline_ns: 200 }),
        [b.clone()]
    );
    assert_eq!(d.next(7).unwrap().id, b);
    assert_eq!(
        *alarms.0.lock().unwrap(),
        [
            (2, 100),
            (2, 50),
            (2, 100),
            (2, 150),
            (2, 200),
            (2, u64::MAX)
        ]
    );

    let (dispatcher, _) = setup_clock(0);
    let alarms = Arc::new(Alarms::default());
    let d = Arc::try_unwrap(dispatcher)
        .ok()
        .unwrap()
        .with_deadline_cpus(alarms.clone(), 0..=2);
    for at in [100, 80, 60, 40] {
        d.set_wait_deadline(&on, Some(at)).unwrap();
    }
    d.set_wait_deadline(&on, None).unwrap();
    assert_eq!(
        *alarms.0.lock().unwrap(),
        [
            (0, 100),
            (0, u64::MAX),
            (1, 80),
            (1, u64::MAX),
            (2, 60),
            (2, u64::MAX),
            (0, 40),
            (0, u64::MAX),
        ]
    );
}

#[test]
fn timers_release_due_deadlines_and_already_satisfied_waits_do_not_sleep() {
    let (d, host) = setup_clock(0);
    let mut timers = Vec::new();
    for deadline_ns in [5, 8, 15] {
        let a = d.create(start(None)).unwrap();
        d.next(7).unwrap();
        d.wait(&a, position(1), WaitCondition::Timer { deadline_ns })
            .unwrap();
        timers.push(a);
    }
    assert!(
        d.signal(&WaitCondition::Timer { deadline_ns: 15 })
            .is_empty()
    );
    host.now.store(10, SeqCst);
    assert_eq!(
        d.signal(&WaitCondition::Timer { deadline_ns: 10 }),
        timers[..2]
    );
    let first = d.next(7).unwrap().id;
    d.finish(&first, EndState::Completed(None)).unwrap();
    d.finish(&first, EndState::Completed(None)).unwrap();
    assert_eq!(
        d.finish(&first, EndState::Failed(String::new())),
        Err(ActivityError::InvalidTransition)
    );
    let second = d.next(7).unwrap().id;
    d.wait(&second, position(2), WaitCondition::Activity(first.clone()))
        .unwrap();
    assert_eq!(d.next(7).unwrap().resume, position(2));
    d.wait(
        &second,
        position(3),
        WaitCondition::Timer { deadline_ns: 10 },
    )
    .unwrap();
    assert_eq!(d.next(7).unwrap().resume, position(3));
    assert_eq!(
        d.get(&timers[2]).unwrap().state,
        State::Waiting(WaitCondition::Timer { deadline_ns: 15 })
    );
}

#[test]
fn dependency_path_prioritizes_each_released_waiter_and_preserves_binding() {
    let (d, _) = setup();
    let root = d.create(start(None)).unwrap();
    let middle = d.create(start(None)).unwrap();
    let first_background = d.create(start(None)).unwrap();
    let second_background = d.create(start(None)).unwrap();
    let leaf = d.create(start(None)).unwrap();

    for (waiter, dependency) in [(&root, &middle), (&middle, &leaf)] {
        assert_eq!(d.next(0).unwrap().id, *waiter);
        d.wait(
            waiter,
            position(1),
            WaitCondition::Activity(dependency.clone()),
        )
        .unwrap();
    }
    d.hint(ScheduleHint {
        activity: leaf.clone(),
        priority: 0,
        cpu: Some(7),
    })
    .unwrap();
    assert!(
        !d.hint_wait_chain(
            &[root.clone(), middle.clone(), second_background.clone()],
            5
        )
        .unwrap()
    );
    assert!(!d.hint_wait_chain(&[id("activity", u128::MAX)], 5).unwrap());
    assert_eq!(d.next(0).unwrap().id, first_background);
    assert!(
        d.hint_wait_chain(&[root.clone(), middle.clone(), leaf.clone()], 1)
            .unwrap()
    );
    assert_eq!(d.next(0).unwrap().id, second_background);
    // Newly ready work still competes while the bound leaf runs on CPU 7.
    let third_background = d.create(start(None)).unwrap();
    for expected in [&leaf, &middle, &root, &third_background] {
        assert_eq!(d.next(7).unwrap().id, *expected);
        d.finish(expected, EndState::Completed(None)).unwrap();
    }
    assert!(!d.hint_wait_chain(&[root, middle, leaf], 1).unwrap());
}

#[test]
fn subscription_choices_need_contention_and_count_only_changed_dispatches() {
    let (d, _) = setup();
    let owner = |n| id("agent", n);
    let graph = d.agent_subscriptions().unwrap();
    graph.route(&owner(2), &owner(3), true);
    let create = |n| {
        let mut task = start(None);
        task.agent = owner(n);
        d.create(task).unwrap()
    };
    let first = create(1);
    let hub = create(2);
    assert_eq!(d.next(0).unwrap().id, first);
    d.finish(&first, EndState::Completed(None)).unwrap();
    assert_eq!(d.next(0).unwrap().id, hub);
    d.finish(&hub, EndState::Completed(None)).unwrap();
    assert_eq!(d.subscription_reorders(), 0);
    assert_eq!(d.subscription_rank_scans(), 0);
    let older: Vec<_> = (10..18).map(create).collect();
    let hub = create(2);
    assert_eq!(d.next(0).unwrap().id, hub);
    assert_eq!(d.subscription_reorders(), 1);
    assert!(d.subscription_rank_scans() > 0);
    graph.route(&owner(2), &owner(3), false);
    assert_eq!(d.next(0).unwrap().id, older[0]);
    assert_eq!(d.subscription_reorders(), 1);
}

#[test]
fn ready_population_does_not_take_lane_locks_or_rank_uncontested_work() {
    use iface_event::AgentSubscriptions;
    struct Counted(Mutex<ready::ReadyLane>, Arc<AtomicUsize>);
    impl Locked<ready::ReadyLane> for Counted {
        fn with<R>(&self, f: impl FnOnce(&mut ready::ReadyLane) -> R) -> R {
            self.1.fetch_add(1, SeqCst);
            f(&mut self.0.lock().unwrap())
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let graph = subscriptions::SubscriptionGraph::new();
    let publisher = id("agent", 2);
    graph.route(&publisher, &id("agent", 3), true);
    let pools = ready::Pools::new(2, |q| Counted(Mutex::new(q), calls.clone()), Some(graph));
    let mut queue = ready::Ready::default();
    queue.pools = Some(pools.clone());
    let sample = |expected| {
        let before = calls.load(SeqCst);
        assert_eq!(pools.len(), expected);
        assert_eq!(calls.load(SeqCst), before);
    };
    sample(0);
    let first = queue.push(0, ready::Queued::new(1, &id("agent", 1)), 0, true, Default::default());
    sample(1);
    let item = ready::Queued::new(2, &publisher);
    let second = queue.push(1, item, 0, false, Default::default());
    sample(2);
    queue.promote(second.0, second.1, item);
    sample(2);
    assert_eq!(pools.select(0, ready::STEAL_AGE_NS, true, None).unwrap().2, 1);
    assert_eq!(pools.rank_scans(), 0);
    assert_eq!(queue.take(first.0, first.1), Some(1));
    assert_eq!(queue.take(first.0, first.1), None);
    sample(1);
    queue.retain(|_| false);
    sample(0);
}

#[test]
fn ranked_wake_drains_older_peers_once_and_releases_only_the_live_waiter() {
    let (d, _) = setup();
    let hub = id("agent", 42);
    d.agent_subscriptions().unwrap().route(&hub, &id("agent", 43), true);
    let waiter = d.create(start(None)).unwrap();
    let cancelled = d.create(start(None)).unwrap();
    let mut publisher = start(None);
    publisher.agent = hub;
    // Block both waiters before there is any contention.
    let active = [d.next(0).unwrap().id, d.next(1).unwrap().id];
    assert_eq!(active, [waiter.clone(), cancelled.clone()]);
    let peers: Vec<_> = (0..10).map(|_| d.create(start(None)).unwrap()).collect();
    let dependency = d.create(publisher).unwrap();
    for w in &active {
        d.wait(w, position(1), WaitCondition::Activity(dependency.clone())).unwrap();
    }
    d.cancel(&cancelled).unwrap();
    d.cancel(&peers[4]).unwrap();
    assert_eq!(d.ready_count(), 10);
    assert_eq!(d.next(0).unwrap().id, dependency);
    assert_eq!(d.subscription_reorders(), 1);
    assert_eq!(d.ready_count(), 9);
    d.finish(&dependency, EndState::Completed(None)).unwrap();
    assert_eq!(d.ready_count(), 10);
    for expected in peers.iter().filter(|id| **id != peers[4]).chain([&waiter]) {
        assert_eq!(d.next(7).unwrap().id, *expected);
        d.finish(expected, EndState::Completed(None)).unwrap();
    }
    assert_eq!(d.ready_count(), 0);
    assert!(d.next(7).is_none());
    assert_eq!(d.subscription_reorders(), 1);
}

#[test]
fn coarse_owner_priority_keeps_ready_tickets_on_their_lanes() {
    let (d, _) = setup();
    let older = d.create(start(None)).unwrap();
    let mut other = start(None);
    other.agent = id("agent", 22);
    let chosen = d.create(other.clone()).unwrap();
    d.hint_owner(&other.agent, Some(3)).unwrap();
    assert!(d.simple.load(SeqCst));
    assert_eq!(d.next(0).unwrap().id, chosen);
    let second = d.create(other.clone()).unwrap();
    d.hint_owner(&other.agent, None).unwrap();
    assert_eq!(d.next(0).unwrap().id, older);
    assert_eq!(d.next(0).unwrap().id, second);
    assert_eq!(d.subscription_reorders(), 0);
}

#[test]
fn waiting_on_reclaimed_activity_is_ready_immediately() {
    let (dispatcher, _) = setup();
    let waiter = dispatcher.create(start(None)).unwrap();
    assert_eq!(dispatcher.next(0).unwrap().id, waiter);

    dispatcher
        .wait(
            &waiter,
            position(7),
            WaitCondition::Activity(id("activity", 999)),
        )
        .unwrap();

    assert_eq!(dispatcher.ready_queue(), vec![waiter.clone()]);
    assert_eq!(dispatcher.next(0).unwrap().resume, position(7));
}

#[test]
fn timer_carriers_skip_manual_work_and_keep_executor_admission_order() {
    let (d, host) = setup_clock(0);
    let weak = Arc::downgrade(&d);
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(move |activity| {
                let d = weak.upgrade().unwrap();
                if activity.resume == position(0) {
                    d.wait(
                        &activity.id,
                        position(1),
                        WaitCondition::Timer { deadline_ns: 5 },
                    )
                    .unwrap();
                } else {
                    d.finish(&activity.id, EndState::Completed(None)).unwrap();
                }
            }),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let managed = d.create(start(None)).unwrap();
    d.execute(&d.next(7).unwrap()).unwrap();
    let manual = d.create(start(None)).unwrap();
    let preceding = d
        .create(Start {
            resume: position(1),
            ..start(None)
        })
        .unwrap();
    d.delegate_to_executor(&preceding);
    host.now.store(5, SeqCst);
    assert_eq!(
        d.signal(&WaitCondition::Timer { deadline_ns: 5 }),
        [managed.clone()]
    );
    let next = d.claim(7, false, true).unwrap();
    assert_eq!(next.id, preceding);
    d.execute(&next).unwrap();
    assert_eq!(
        d.get(&preceding).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
    let timer = d.claim(7, false, true).unwrap();
    assert_eq!(timer.id, managed);
    d.execute(&timer).unwrap();
    assert_eq!(d.next(7).unwrap().id, manual);
    assert!(d.claim(7, false, true).is_none());
    assert_eq!(
        d.get(&managed).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
}

#[test]
fn wait_graph_reports_longest_chain_fanout_and_rejects_cycles_atomically() {
    let (d, _) = setup();
    let ids: Vec<_> = (0..4).map(|_| d.create(start(None)).unwrap()).collect();
    for a in &ids {
        assert_eq!(&d.next(0).unwrap().id, a);
    }
    for (waiter, target) in [(0, 1), (1, 3), (2, 3)] {
        d.wait(
            &ids[waiter],
            position(1),
            WaitCondition::Activity(ids[target].clone()),
        )
        .unwrap();
    }
    assert!(
        d.signal(&WaitCondition::Activity(ids[3].clone()))
            .is_empty()
    );
    let graph = d.graph();
    assert_eq!(
        graph.longest_chain,
        vec![ids[0].clone(), ids[1].clone(), ids[3].clone()]
    );
    assert_eq!(
        graph.waiting_on,
        vec![(ids[1].clone(), 1), (ids[3].clone(), 2)]
    );
    assert_eq!(graph.dependencies.len(), 3);
    let previous = d.get(&ids[3]).unwrap();
    for target in [&ids[0], &ids[3]] {
        assert_eq!(
            d.wait(
                &ids[3],
                position(19),
                WaitCondition::Activity(target.clone())
            ),
            Err(ActivityError::DependencyCycle)
        );
    }
    assert_eq!(d.get(&ids[3]).unwrap(), previous);
    assert_eq!(d.graph(), graph);
    d.finish(&ids[3], EndState::Completed(None)).unwrap();
    assert_eq!(d.ready_queue(), ids[1..3]);
    assert_eq!(
        d.graph().dependencies,
        vec![(ids[0].clone(), ids[1].clone())]
    );
}

#[test]
fn cancel_descendants_across_finished_parent_and_only_release_outside_waiters() {
    let (d, host) = setup();
    host.observe_all_activities.store(true, SeqCst);
    let root = d.create(start(None)).unwrap();
    let middle = d.create(start(Some(&root))).unwrap();
    let child = d.create(start(Some(&middle))).unwrap();
    let sibling = d.create(start(Some(&root))).unwrap();
    let outside = d.create(start(None)).unwrap();
    for a in [&root, &middle, &child, &sibling, &outside] {
        assert_eq!(&d.next(0).unwrap().id, a);
    }
    d.finish(&middle, EndState::Completed(None)).unwrap();
    d.wait(
        &child,
        position(2),
        WaitCondition::Activity(sibling.clone()),
    )
    .unwrap();
    d.wait(
        &outside,
        position(3),
        WaitCondition::Activity(child.clone()),
    )
    .unwrap();
    d.ready(&sibling).unwrap();
    let before = host.events.lock().unwrap().len();
    d.cancel(&root).unwrap();
    assert_eq!(d.ready_queue(), vec![outside.clone()]);
    assert!(d.graph().dependencies.is_empty());
    assert_eq!(
        d.get(&middle).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
    for a in [&root, &child, &sibling] {
        assert_eq!(d.get(a).unwrap().state, State::Ended(EndState::Cancelled));
    }
    assert_eq!(
        d.create(start(Some(&root))),
        Err(ActivityError::InvalidTransition)
    );
    d.cancel(&root).unwrap();
    let events = host.events.lock().unwrap();
    let changes = &events[before..];
    assert_eq!(changes.len(), 4);
    assert_eq!(
        changes
            .iter()
            .filter(|e| state_name(e) == "ready")
            .map(|e| &e.source)
            .collect::<Vec<_>>(),
        vec![&outside]
    );
}

#[test]
fn targeted_interrupt_removes_only_the_waiters_edges_and_allows_reregistration() {
    let (d, _) = setup();
    let ids: Vec<_> = (0..4).map(|_| d.create(start(None)).unwrap()).collect();
    for id in &ids {
        assert_eq!(d.next(0).unwrap().id, *id);
    }
    let first = WaitCondition::Activity(ids[2].clone());
    d.wait_any(&ids[0], position(7), &ids[2..]).unwrap();
    d.wait(&ids[1], position(3), first.clone()).unwrap();
    assert!(!d.interrupt_wait(&ids[0], &WaitCondition::Activity(ids[1].clone())));
    assert!(d.interrupt_wait(&ids[0], &first));
    assert!(!d.interrupt_wait(&ids[0], &first));
    assert_eq!(
        d.graph().dependencies,
        vec![(ids[1].clone(), ids[2].clone())]
    );
    assert_eq!(d.get(&ids[1]).unwrap().state, State::Waiting(first.clone()));
    assert_eq!(d.take_wait_winner(&ids[0]), None);
    assert_eq!(d.next(0).unwrap().resume, position(7));
    d.wait(&ids[0], position(8), first).unwrap();
    assert_eq!(
        d.wait(
            &ids[2],
            position(2),
            WaitCondition::Activity(ids[0].clone())
        ),
        Err(ActivityError::DependencyCycle)
    );
}

#[test]
fn wait_any_wakes_for_the_second_child_and_removes_every_registration() {
    let (d, _) = setup();
    let ids: Vec<_> = (0..3).map(|_| d.create(start(None)).unwrap()).collect();
    for id in &ids {
        assert_eq!(d.next(0).unwrap().id, *id);
    }
    d.wait_any(&ids[0], position(9), &ids[1..]).unwrap();
    assert_eq!(d.graph().dependencies.len(), 2);
    assert_eq!(
        d.wait(
            &ids[2],
            position(1),
            WaitCondition::Activity(ids[0].clone())
        ),
        Err(ActivityError::DependencyCycle)
    );
    d.cancel(&ids[2]).unwrap();
    d.finish(&ids[1], EndState::Completed(None)).unwrap();
    assert!(d.graph().dependencies.is_empty());
    assert_eq!(d.ready_queue(), ids[..1]);
    assert_eq!(d.next(1).unwrap().resume, position(9));
    assert_eq!(d.take_wait_winner(&ids[0]), Some(ids[2].clone()));
    assert_eq!(d.take_wait_winner(&ids[0]), None);
}

#[test]
fn wait_any_observes_members_already_ended_in_registration_order() {
    let (d, _) = setup();
    let ids: Vec<_> = (0..3).map(|_| d.create(start(None)).unwrap()).collect();
    for id in &ids {
        assert_eq!(d.next(0).unwrap().id, *id);
    }
    d.finish(&ids[2], EndState::Failed("early".into())).unwrap();
    d.cancel(&ids[1]).unwrap();
    d.wait_any(&ids[0], position(3), &ids[1..]).unwrap();
    assert_eq!(d.ready_queue(), ids[..1]);
    assert_eq!(d.take_wait_winner(&ids[0]), Some(ids[1].clone()));
}

#[test]
fn priorities_and_cpu_placement_preserve_fifo_ties_and_ready_retry_is_idempotent() {
    let (d, _) = setup();
    let ids: Vec<_> = (0..4).map(|_| d.create(start(None)).unwrap()).collect();
    d.ready(&ids[0]).unwrap();
    assert_eq!(d.ready_queue(), ids);
    for (n, priority, cpu) in [(1, 5, None), (2, 5, None), (3, 10, Some(2))] {
        d.hint(ScheduleHint {
            activity: ids[n].clone(),
            priority,
            cpu,
        })
        .unwrap();
    }
    for n in [1, 2, 0] {
        assert_eq!(d.next(0).unwrap().id, ids[n]);
    }
    assert!(d.next(0).is_none());
    assert_eq!(d.next(2).unwrap().id, ids[3]);
}

#[test]
fn policy_wakes_coalesce_ignore_its_own_dispatch_and_reject_stale_hints() {
    use iface_activity::ScheduleWatch;
    let (d, _) = setup();
    let count = Arc::new(AtomicU64::new(0));
    let notified = count.clone();
    let owner = id("agent", 99);
    let watch = ScheduleWatch {
        owner: owner.clone(),
        notify: Arc::new(move || {
            notified.fetch_add(1, SeqCst);
            true
        }),
    };
    d.watch_schedule(Some(watch.clone())).unwrap();
    let a = d.create(start(None)).unwrap();
    let b = d.create(start(None)).unwrap();
    assert_eq!(count.load(SeqCst), 1);
    let mut control = start(None);
    control.agent = owner.clone();
    let policy = d.create(control).unwrap();
    d.hint_owner(&owner, Some(9)).unwrap();
    assert_eq!(d.next(0).unwrap().id, policy);
    let s = d.schedule_snapshot(&owner).unwrap();
    assert_eq!(s.ready.len(), 2);
    d.finish(&policy, EndState::Completed(None)).unwrap();
    assert_eq!(count.load(SeqCst), 1);
    let _c = d.create(start(None)).unwrap();
    assert_eq!(count.load(SeqCst), 2);
    assert!(!d.submit_hints(&owner, s.revision, vec![]).unwrap());
    let revision = d.schedule_snapshot(&owner).unwrap().revision;
    let hint = ScheduleHint {
        activity: b.clone(),
        priority: 9,
        cpu: Some(3),
    };
    assert!(
        d.submit_hints(&owner, revision, vec![hint.clone()])
            .unwrap()
    );
    d.watch_schedule(None).unwrap();
    d.hint_owner(&owner, None).unwrap();
    d.watch_schedule(Some(watch)).unwrap();
    assert!(!d.submit_hints(&owner, revision, vec![hint]).unwrap());
    assert_eq!(d.next(0).unwrap().id, a);
}

#[test]
fn watching_schedule_without_hints_keeps_earlier_ordinary_activity_first() {
    let (d, _) = setup();
    let mut control = start(None);
    control.agent = id("agent", 88);
    d.watch_schedule(Some(iface_activity::ScheduleWatch {
        owner: control.agent.clone(),
        notify: Arc::new(|| true),
    }))
    .unwrap();
    let ordinary = d.create(start(None)).unwrap();
    let policy = d.create(control).unwrap();
    assert_eq!(d.next(0).unwrap().id, ordinary);
    assert_eq!(d.next(1).unwrap().id, policy);
}

#[test]
fn a_failed_retry_keeps_its_carrier_and_replays_the_prefix_once() {
    use std::sync::mpsc;
    type Work = Box<dyn FnOnce() + Send>;
    struct Queued(mpsc::Sender<Work>);
    impl Carriers for Queued {
        fn dispatch(&self, _: CpuId, work: Work) -> Result<(), PlatformError> {
            self.0.send(work).unwrap();
            Ok(())
        }
    }

    let (d, host) = setup();
    host.observe_all_activities.store(true, SeqCst);
    host.fail_publish.store(true, SeqCst);
    let (submit, jobs) = mpsc::channel();
    let errors = Arc::new(AtomicUsize::new(0));
    let seen = errors.clone();
    let recover = host.clone();
    let _driver = d.enable_carriers(Arc::new(Queued(submit)), 8, || {}, move |_| {
        assert_eq!(seen.fetch_add(1, SeqCst), 0);
        recover.fail_publish.store(false, SeqCst);
    });
    let id = d.create(start(None)).unwrap();
    assert!(d.notification_retry.load(SeqCst));
    jobs.try_recv().unwrap()();
    assert!(jobs.try_recv().is_err());
    assert_eq!(errors.load(SeqCst), 1);
    assert!(!d.notification_retry.load(SeqCst));
    assert_eq!(d.next_shared(7).unwrap().id, id);
    assert_eq!(
        host.events.lock().unwrap().iter().map(state_name).collect::<Vec<_>>(),
        ["created", "ready", "running"]
    );
}

#[test]
fn temporary_event_failure_retries_in_commit_order_and_forwards_candidates_once() {
    let (d, host) = setup();
    host.observe_all_activities.store(true, SeqCst);
    host.fail_publish.store(true, SeqCst);
    host.semantic.store(true, SeqCst);
    let a = d.create(start(None)).unwrap();
    assert_eq!(d.get(&a).unwrap().state, State::Ready);
    assert_eq!(
        d.flush_notifications(),
        Err(NotifyError::Event(EventError::Exhausted))
    );
    {
        let records = host.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "activity.carrier.ready");
        assert_eq!(records[0].activity.as_ref(), Some(&a));
    }
    host.fail_publish.store(false, SeqCst);
    d.flush_notifications().unwrap();
    d.flush_notifications().unwrap();
    let events = host.events.lock().unwrap();
    assert_eq!(
        events.iter().map(state_name).collect::<Vec<_>>(),
        ["created", "ready"]
    );
    assert_eq!(
        host.candidates
            .lock()
            .unwrap()
            .iter()
            .map(|c| &c.event)
            .collect::<Vec<_>>(),
        events.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
    let records = host.records.lock().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[1].kind, "activity.state.created");
    assert_eq!(records[2].kind, "activity.state.ready");
}

#[test]
fn dispatch_latency_restarts_on_each_enqueue() {
    let (d, host) = setup_clock(0);
    host.now.store(100_000, SeqCst);
    let task = d.create(start(None)).unwrap();
    assert_eq!(d.running_times(&task), None);
    host.now.store(270_000, SeqCst);
    d.next(2).unwrap();
    assert_eq!(d.running_times(&task), Some((100_000, 270_000)));
    host.now.store(350_000, SeqCst);
    d.yield_ready(&task, position(1)).unwrap();
    host.now.store(400_000, SeqCst);
    d.next(3).unwrap();
    assert_eq!(d.running_times(&task), Some((350_000, 400_000)));
    let samples: Vec<_> = host
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.kind == "activity.state.running" && r.activity.as_ref() == Some(&task))
        .map(|r| (r.cpu, r.value))
        .collect();
    assert_eq!(samples, [(2, 170_000), (3, 50_000)]);
}

#[test]
fn two_cpus_cannot_dispatch_the_same_ready_record() {
    let (d, _) = setup();
    let id = d.create(start(None)).unwrap();
    let handles: Vec<_> = (0..2)
        .map(|cpu| {
            let dispatcher = d.clone();
            thread::spawn(move || dispatcher.next(cpu))
        })
        .collect();
    let taken: Vec<_> = handles
        .into_iter()
        .filter_map(|h| h.join().unwrap())
        .collect();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].id, id);
}

#[test]
fn provider_selects_new_category_at_launch_and_creation_and_keeps_it_on_resume() {
    let (d, _) = setup();
    let calls = Arc::new(AtomicU64::new(0));
    let count = calls.clone();
    let executor = Arc::new(ObservedExecutor {
        run: Box::new(move |_| {
            count.fetch_add(1, SeqCst);
        }),
        ended: Mutex::default(),
    });
    let category = ExecutorCategory("fixture.provider");
    let class = ExecutorClass {
        category,
        precedence: 4,
        entry: |_, entry| matches!(entry, Entry::Builtin(name) if name == "fixture"),
        continuation: |start| matches!(start.resume, ResumeState::System { step: 81, .. }),
    };
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(|_| panic!("wrong executor")),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    d.register_category(class, executor.clone()).unwrap();
    let mut spec = start(None);
    spec.resume = position(81);
    let caller = CallContext {
        agent: spec.agent.clone(),
        activity: id("caller", 0),
    };
    assert_eq!(
        d.launch_program(
            &caller,
            &spec.program,
            &Entry::Builtin("fixture".into()),
            &spec.environment,
            None
        )
        .unwrap(),
        spec.program.id
    );
    let activity = d.create(spec).unwrap();
    assert_eq!(d.activity_category(&activity), Some(category));
    d.execute(&d.next(0).unwrap()).unwrap();
    d.yield_ready(
        &activity,
        ResumeState::Linux {
            pc: 1,
            registers: vec![],
        },
    )
    .unwrap();
    d.execute(&d.next(0).unwrap()).unwrap();
    d.cancel(&activity).unwrap();
    assert_eq!(calls.load(SeqCst), 2);
    assert_eq!(
        *executor.ended.lock().unwrap(),
        [(activity, EndState::Cancelled)]
    );
}

#[test]
fn an_idle_cpu_can_admit_a_wake_without_growing_a_full_lane() {
    let pools = ready::Pools::new(2, |q| HostLock(Mutex::new(q)), None);
    let admit = |cpu, number| {
        pools.try_enqueue(
            cpu,
            ready::Queued::new(number, &id("agent", 1)),
            number as u64 * 8,
            true,
            |enqueue| {
                enqueue();
                true
            },
        )
    };
    assert!(admit(0, 50));
    assert!(admit(1, 60));
    assert!(admit(0, 70));
    for extra in 2..ready::RETAINED_TICKETS {
        assert!(admit(0, 100 + extra as u128));
    }
    assert!(!pools.try_enqueue(
        0,
        ready::Queued::new(80, &id("agent", 1)),
        80 * 8,
        true,
        |_| panic!("a full lane accepted a handoff")
    ));
    assert_eq!(pools.len(), ready::RETAINED_TICKETS + 1);
    let (lane, ticket, first) = pools.candidate(false).unwrap();
    assert_eq!((lane, first), (0, 50));
    assert_eq!(pools.take(lane, ticket), Some(50));
    assert!(admit(0, 80));
    assert_eq!(pools.candidate(false).unwrap().2, 60);
}

#[test]
fn idle_carriers_steal_the_oldest_committed_ticket_across_producer_cpus() {
    let pools = ready::Pools::new(8, |q| HostLock(Mutex::new(q)), None);
    let mut ready = ready::Ready::default();
    ready.pools = Some(pools.clone());
    for (n, cpu) in [3, 0, 3, 5, 1, 5].into_iter().enumerate() {
        ready.push(
            cpu,
            ready::Queued::new(n as u128, &id("agent", 1)),
            n as u64 * 8,
            false,
            Default::default(),
        );
    }
    for n in 0..6 {
        let (lane, ticket, owner) = pools.candidate(false).unwrap();
        assert_eq!(owner, n);
        assert_eq!(pools.take(lane, ticket), Some(owner));
    }
    assert!(pools.candidate(false).is_none());
}

#[test]
fn unweighted_ready_lane_is_reused_until_an_admission_or_graph_edit() {
    use iface_event::AgentSubscriptions;

    let graph = subscriptions::SubscriptionGraph::new();
    let hub = id("agent", 100);
    let subscriber = id("agent", 101);
    graph.route(&hub, &subscriber, true);
    let pools = ready::Pools::new(1, |q| HostLock(Mutex::new(q)), Some(graph.clone()));
    let mut ready = ready::Ready::default();
    ready.pools = Some(pools.clone());
    for number in 1..=5 {
        ready.push(0, ready::Queued::new(number, &id("agent", number)), 0, true, Default::default());
    }
    let select = || {
        let ((_, core::cmp::Reverse(ticket)), lane, number, changed) =
            pools.select(0, 0, false, None).unwrap();
        (lane, ticket, number, changed)
    };
    let (lane, ticket, number, changed) = select();
    assert_eq!((number, changed), (1, false));
    let scans = pools.rank_scans();
    assert!(scans > 0);
    assert_eq!(ready.take(lane, ticket), Some(1));
    assert_eq!(select().2, 2);
    assert_eq!(pools.rank_scans(), scans);

    ready.push(0, ready::Queued::new(6, &hub), 0, false, Default::default());
    let (lane, ticket, number, changed) = select();
    assert_eq!((number, changed), (6, true));
    assert_eq!(ready.take(lane, ticket), Some(6));
    assert_eq!(select().2, 2);
    let scans = pools.rank_scans();
    assert_eq!(select().2, 2);
    assert_eq!(pools.rank_scans(), scans);

    graph.route(&id("agent", 5), &subscriber, true);
    let (_, _, number, changed) = select();
    assert_eq!((number, changed), (5, true));
    assert!(pools.rank_scans() > scans);
}

#[test]
fn subscription_ranking_only_compares_local_and_mature_remote_tickets() {
    use iface_event::AgentSubscriptions;
    let graph = subscriptions::SubscriptionGraph::new();
    let popular = id("agent", 2);
    graph.route(&popular, &id("agent", 20), true);
    let pools = ready::Pools::new(2, |q| HostLock(Mutex::new(q)), Some(graph));
    let mut ready = ready::Ready::default();
    ready.pools = Some(pools.clone());
    let began = 100_000;
    let select = |cpu, now| {
        let (_, _, id, changed) = pools.select(cpu, now, true, None)?;
        Some((id, changed))
    };
    ready.push(
        0,
        ready::Queued::new(1, &id("agent", 1)),
        began,
        true,
        Default::default(),
    );
    ready.push(
        0,
        ready::Queued::new(3, &id("agent", 3)),
        began,
        true,
        Default::default(),
    );
    let (lane, ticket) = ready.push(
        1,
        ready::Queued::new(2, &popular),
        began + 10,
        true,
        Default::default(),
    );
    let boundary = began + 10 + ready::STEAL_AGE_NS;
    assert_eq!(select(0, boundary - 1), Some((1, false)));
    assert_eq!(select(1, began + 10), Some((2, false)));
    assert_eq!(select(0, boundary), Some((2, true)));
    assert_eq!(ready.take(lane, ticket), Some(2));
    assert_eq!(select(1, began + 12), None);
    let mut notified = Vec::new();
    let eligible_at = began + ready::STEAL_AGE_NS;
    for now in [began + 12, began + 13] {
        assert_eq!(
            pools.notify_young_homes(1, now, |cpu| notified.push(cpu)),
            Some(eligible_at)
        );
    }
    assert_eq!(pools.notify_young_homes(1, eligible_at, |_| unreachable!()), None);
    assert!(select(1, eligible_at).is_some());
    assert_eq!(notified, [0]);

    // Two tickets on one remote lane can straddle the boundary. The older
    // ticket must not make a younger, more popular ticket eligible.
    ready.push(
        1,
        ready::Queued::new(4, &id("agent", 4)),
        boundary,
        true,
        Default::default(),
    );
    ready.push(
        1,
        ready::Queued::new(5, &popular),
        boundary + 1,
        true,
        Default::default(),
    );
    assert_eq!(select(0, boundary + ready::STEAL_AGE_NS), Some((1, false)));
    assert_eq!(
        select(0, boundary + ready::STEAL_AGE_NS + 1),
        Some((5, true))
    );
}

#[test]
fn late_grants_keep_the_original_fifo_ticket_for_both_consumers() {
    for ranked in [false, true] {
        let (d, _) = setup();
        let manual = d.create(start(None)).unwrap();
        assert_eq!(d.activity_category(&manual), None);
        d.bind_program_category(&start(None).program, ExecutorClass::BUILTIN.category).unwrap();
        let roots: Vec<_> = (0..5).map(|_| d.create(start(None)).unwrap()).collect();
        assert_eq!(d.next(0).unwrap().id, manual);
        if ranked {
            for root in &roots {
                d.hint(ScheduleHint {
                    activity: root.clone(),
                    priority: 1,
                    cpu: None,
                })
                .unwrap();
            }
        }
        // Delegation can precede executor installation, and arrive in reverse order.
        d.delegate_to_executor(&roots[4]);
        assert!(d.claim(1, false, true).is_none());
        d.register_category(
            ExecutorClass::BUILTIN,
            Arc::new(ObservedExecutor {
                run: Box::new(|_| panic!("unexpected executor entry")),
                ended: Mutex::default(),
            }),
        )
        .unwrap();
        assert_eq!(d.activity_category(&manual), None);
        d.delegate_to_executor(&roots[2]);
        d.delegate_to_executor(&roots[1]);
        assert_eq!(d.ready_queue(), roots);
        assert_eq!(d.claim(2, false, true).unwrap().id, roots[1]);
        assert_eq!(d.next_shared(3).unwrap().id, roots[0]);
        assert_eq!(d.next_shared(4).unwrap().id, roots[2]);
        assert_eq!(d.claim(5, false, true).unwrap().id, roots[4]);
        assert!(d.claim(6, false, true).is_none());
        assert_eq!(d.next_shared(7).unwrap().id, roots[3]);
        assert!(d.next_shared(0).is_none());
    }
}

#[test]
fn stale_executor_claim_does_not_sample_the_clock_or_consume_manual_work() {
    let (d, host) = setup();
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(|_| panic!("unexpected executor entry")),
            ended: Mutex::default(),
        }),
    ).unwrap();
    let root = d.create(start(None)).unwrap();
    let manual = d.create(start(None)).unwrap();
    let empty = || {
        let now = host.now.load(SeqCst);
        assert!(d.claim(7, false, true).is_none());
        assert_eq!(host.now.load(SeqCst), now);
    };
    empty();
    d.delegate_to_executor(&root);
    assert_eq!(d.next_shared(7).unwrap().id, root);
    empty();
    d.delegate_to_executor(&manual);
    assert_eq!(d.claim(7, false, true).unwrap().id, manual);
    empty();
}

#[test]
fn a_receiving_carrier_can_claim_its_first_step_without_overtaking_a_peer() {
    let (d, _) = setup();
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(|_| panic!("unexpected executor entry")),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let platform = Arc::new(Carrier {
        busy: AtomicBool::new(true),
    });
    let _driver = d.enable_carriers(platform, 8, || {}, |err| panic!("{err}"));

    let attachment: iface_activity::ActivityAttachment = Arc::new(42u32);
    let (first, step) = d
        .create_on_carrier_with_attachment(start(None), 7, attachment.clone())
        .unwrap();
    assert!(Arc::ptr_eq(&d.attachment(&first).unwrap(), &attachment));
    assert_eq!(step.unwrap().id, first);
    assert_eq!(d.ready_count(), 0);

    let older = d.create(start(None)).unwrap();
    d.delegate_to_executor(&older);
    let (newer, step) = d.create_on_carrier(start(None), 7).unwrap();
    assert!(step.is_none());
    assert_eq!(d.delegate_on_carrier(&newer, 7).unwrap().id, older);
    // A peer can take the staged frame before the receiver's next turn.
    assert_eq!(d.claim(2, false, true).unwrap().id, newer);

    d.set_manual_claims(true);
    let (manual, step) = d.create_on_carrier(start(None), 7).unwrap();
    assert!(step.is_none());
    assert!(d.delegate_on_carrier(&manual, 7).is_none());
    let younger = d.create(start(None)).unwrap();
    assert_eq!(d.claim_and_delegate(&younger, 7).unwrap().id, manual);
    assert_eq!(d.claim_and_delegate(&younger, 7).unwrap().id, younger);
    assert!(d.next(7).is_none());
}

#[test]
fn displaced_fifo_entries_use_an_idle_movable_lane_and_keep_pinned_work_separate() {
    type Work = Box<dyn FnOnce() + Send>;
    #[derive(Default)]
    struct Queued(Mutex<Vec<(CpuId, Work)>>);
    impl Carriers for Queued {
        fn dispatch(&self, cpu: CpuId, work: Work) -> Result<(), PlatformError> {
            self.0.lock().unwrap().push((cpu, work));
            Ok(())
        }
    }
    let platform = Arc::new(Queued::default());
    let visits = Arc::new(AtomicU64::new(0));
    let count = visits.clone();
    let dispatch = CarrierDispatch::new(
        platform.clone(),
        2,
        || {},
        move || {
            count.fetch_add(1, SeqCst);
            false
        },
    );
    dispatch.wake(None);
    dispatch.wake_displaced(None, 1);
    dispatch.wake_displaced(Some(1), 0);
    let pending = core::mem::take(&mut *platform.0.lock().unwrap());
    assert_eq!(
        pending.iter().map(|(cpu, _)| *cpu).collect::<Vec<_>>(),
        [0, 1, 1]
    );
    for (_, work) in pending {
        work();
    }
    assert_eq!(visits.load(SeqCst), 3);
}

#[test]
fn a_movable_wake_uses_the_free_lane_while_the_previous_carrier_is_occupied() {
    type Work = Box<dyn FnOnce() + Send>;
    #[derive(Default)]
    struct Queued(Mutex<Vec<(CpuId, Work)>>);
    impl Carriers for Queued {
        fn dispatch(&self, cpu: CpuId, work: Work) -> Result<(), PlatformError> {
            self.0.lock().unwrap().push((cpu, work));
            Ok(())
        }
    }
    let platform = Arc::new(Queued::default());
    let dispatch = CarrierDispatch::new(platform.clone(), 2, || {}, || false);
    dispatch.wake(None);
    dispatch.wake(None);
    let (cpu, drain) = platform.0.lock().unwrap().pop().unwrap();
    assert_eq!(cpu, 1);
    drain();
    // Lane zero still owns its submitted work when the cursor wraps to it.
    dispatch.wake(None);
    let pending = platform.0.lock().unwrap();
    assert_eq!(
        pending.iter().map(|(cpu, _)| *cpu).collect::<Vec<_>>(),
        [0, 1]
    );
}

#[test]
fn a_blocked_running_carrier_releases_its_lane_for_new_work() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    type Work = Box<dyn FnOnce() + Send>;
    #[derive(Default)]
    struct Queued(Mutex<Vec<(CpuId, Work)>>);
    impl Carriers for Queued {
        fn dispatch(&self, cpu: CpuId, work: Work) -> Result<(), PlatformError> {
            self.0.lock().unwrap().push((cpu, work));
            Ok(())
        }
    }

    let platform = Arc::new(Queued::default());
    let entered = Arc::new(Barrier::new(3));
    let release = Arc::new(Barrier::new(3));
    let calls = Arc::new(AtomicUsize::new(0));
    let step_entered = entered.clone();
    let step_release = release.clone();
    let step_calls = calls.clone();
    let dispatch = CarrierDispatch::new(
        platform.clone(),
        2,
        || {},
        move || {
            if step_calls.fetch_add(1, SeqCst) < 2 {
                step_entered.wait();
                step_release.wait();
            }
            false
        },
    );

    dispatch.wake(None);
    dispatch.wake(None);
    let submitted = core::mem::take(&mut *platform.0.lock().unwrap());
    assert_eq!(submitted.len(), 2);
    let workers: Vec<_> = submitted
        .into_iter()
        .map(|(_, work)| thread::spawn(work))
        .collect();

    // Both worker steps are now blocked. Their started submissions must no
    // longer occupy the coalescing lanes needed to submit another activity.
    entered.wait();
    dispatch.wake(None);
    assert_eq!(platform.0.lock().unwrap().len(), 1);

    release.wait();
    for worker in workers {
        worker.join().unwrap();
    }
    let (_, successor) = platform.0.lock().unwrap().pop().unwrap();
    successor();
    assert_eq!(calls.load(SeqCst), 3);
}

#[test]
fn a_burst_admitted_before_carrier_entry_can_progress_past_blocking_steps() {
    use std::sync::mpsc;
    use std::time::Duration;

    type Work = Box<dyn FnOnce() + Send>;
    struct Queued(mpsc::Sender<Work>);
    impl Carriers for Queued {
        fn dispatch(&self, _: CpuId, work: Work) -> Result<(), PlatformError> {
            self.0.send(work).unwrap();
            Ok(())
        }
    }

    let (d, _) = setup();
    let (entered, started) = mpsc::channel();
    let weak = Arc::downgrade(&d);
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(move |activity| {
                let (release, wait) = mpsc::channel();
                entered.send((activity.id.clone(), release)).unwrap();
                wait.recv().unwrap();
                weak.upgrade()
                    .unwrap()
                    .finish(&activity.id, EndState::Completed(None))
                    .unwrap();
            }),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let (submit, jobs) = mpsc::channel();
    let _dispatch = d.enable_carriers(Arc::new(Queued(submit)), 1, || {}, |err| panic!("{err}"));
    let mut ids = Vec::new();
    for _ in 0..16 {
        let id = d.create(start(None)).unwrap();
        d.delegate_to_executor(&id);
        ids.push(id);
    }
    let mut running = Vec::new();
    for expected in &ids {
        let job = jobs.recv_timeout(Duration::from_secs(2)).expect("ready sibling needs a carrier");
        let worker = thread::spawn(job);
        let (actual, release) = started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(&actual, expected);
        running.push((release, worker));
    }
    for (release, _) in &running {
        release.send(()).unwrap();
    }
    for (_, worker) in running {
        worker.join().unwrap();
    }
    assert_eq!(d.ready_count(), 0);
}

#[test]
fn notification_during_an_empty_claim_retries_after_carrier_refusal() {
    let platform = Arc::new(Carrier {
        busy: AtomicBool::new(true),
    });
    let driver = Arc::new(std::sync::OnceLock::<alloc::sync::Weak<CarrierDispatch>>::new());
    let slot = driver.clone();
    let claims = Arc::new(AtomicU64::new(0));
    let calls = claims.clone();
    let dispatch = CarrierDispatch::new(
        platform.clone(),
        1,
        || {},
        move || {
            if calls.fetch_add(1, SeqCst) == 0 {
                slot.get().unwrap().upgrade().unwrap().wake(None);
            }
            false
        },
    );
    driver.set(Arc::downgrade(&dispatch)).unwrap();
    dispatch.wake(None);
    assert_eq!(claims.load(SeqCst), 0);
    platform.busy.store(false, SeqCst);
    dispatch.retry_refused();
    assert_eq!(claims.load(SeqCst), 1);
    dispatch.retry_refused();
    assert_eq!(claims.load(SeqCst), 2);
    dispatch.retry_refused();
    assert_eq!(claims.load(SeqCst), 2);
}

#[test]
fn delegated_steps_resume_from_signals_without_a_poll_or_nested_execution() {
    let (d, _) = setup();
    let weak = Arc::downgrade(&d);
    let on = WaitCondition::Model(id("model", 3));
    let request = on.clone();
    let visits = Arc::new(AtomicU64::new(0));
    let seen = visits.clone();
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(move |activity| {
                let d = weak.upgrade().unwrap();
                match seen.fetch_add(1, SeqCst) {
                    0 => d.wait(&activity.id, position(1), request.clone()).unwrap(),
                    1 => {
                        d.yield_ready(&activity.id, position(2)).unwrap();
                        assert!(d.next(7).is_none());
                    }
                    2 => d.finish(&activity.id, EndState::Completed(None)).unwrap(),
                    _ => panic!("duplicate executor entry"),
                }
            }),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let platform = Arc::new(Carrier {
        busy: AtomicBool::new(true),
    });
    let dispatcher = d.enable_carriers(platform.clone(), 8, || {}, |e| panic!("{e}"));
    assert!(!d.set_manual_claims(true));
    let manual = d.create(start(None)).unwrap();
    d.delegate_to_executor(&manual);
    assert!(d.set_manual_claims(false));
    assert_eq!(d.next(7).unwrap().id, manual);
    d.finish(&manual, EndState::Completed(None)).unwrap();
    let activity = d.create(start(None)).unwrap();
    d.delegate_to_executor(&activity);
    assert_eq!(d.ready_count(), 1);
    platform.busy.store(false, SeqCst);
    dispatcher.retry_refused();
    assert_eq!(d.get(&activity).unwrap().state, State::Waiting(on.clone()));
    assert_eq!(d.signal(&on), [activity.clone()]);
    assert_eq!(visits.load(SeqCst), 3);
    assert_eq!(
        d.get(&activity).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
    assert_eq!(d.ready_count(), 0);
}

#[test]
fn manual_claims_cover_explicit_steps_and_are_sampled_when_a_wait_becomes_ready() {
    let (d, host) = setup_clock(0);
    let weak = Arc::downgrade(&d);
    let timer = WaitCondition::Timer { deadline_ns: 10 };
    let signal = WaitCondition::Model(id("model", 5));
    let (first, second) = (timer.clone(), signal.clone());
    let visits = Arc::new(AtomicU64::new(0));
    let seen = visits.clone();
    d.register_category(
        ExecutorClass::BUILTIN,
        Arc::new(ObservedExecutor {
            run: Box::new(move |activity| {
                let d = weak.upgrade().unwrap();
                match seen.fetch_add(1, SeqCst) {
                    0 => d.yield_ready(&activity.id, position(1)).unwrap(),
                    1 => d.wait(&activity.id, position(2), first.clone()).unwrap(),
                    2 => d.wait(&activity.id, position(3), second.clone()).unwrap(),
                    3 => d.finish(&activity.id, EndState::Completed(None)).unwrap(),
                    _ => panic!("duplicate step"),
                }
            }),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let platform = Arc::new(Carrier {
        busy: AtomicBool::new(true),
    });
    let dispatch = d.enable_carriers(platform.clone(), 8, || {}, |err| panic!("{err}"));
    let activity = d.create(start(None)).unwrap();
    d.delegate_to_executor(&activity);
    d.set_manual_claims(true);
    d.execute(&d.next(7).unwrap()).unwrap();
    platform.busy.store(false, SeqCst);
    dispatch.retry_refused();
    assert_eq!(visits.load(SeqCst), 1);
    d.execute(&d.next(7).unwrap()).unwrap();
    host.now.store(10, SeqCst);
    assert_eq!(d.signal(&timer), [activity.clone()]);
    d.set_manual_claims(false);
    assert!(d.claim(7, false, true).is_none());
    d.execute(&d.next(7).unwrap()).unwrap();
    assert_eq!(d.signal(&signal), [activity.clone()]);
    assert_eq!(visits.load(SeqCst), 4);
    assert!(matches!(d.get(&activity).unwrap().state, State::Ended(_)));
}

#[test]
fn prepared_wake_is_invisible_until_pinned_and_claims_in_fifo_order() {
    let (d, host) = setup();
    host.enable(false);
    d.register_category(
        ExecutorClass::HARNESS,
        Arc::new(ObservedExecutor {
            run: Box::new(|_| panic!("publisher executed Harness")),
            ended: Mutex::default(),
        }),
    )
    .unwrap();
    let mut root = start(None);
    root.resume = ResumeState::System {
        step: 0,
        saved: Vec::new(),
    };
    d.bind_program_category(&root.program, ExecutorClass::HARNESS.category).unwrap();
    let pin = Arc::new(17usize);
    let weak = Arc::downgrade(&pin);
    let program = iface_object::WeakVersion::new(root.program.clone(), move |_, accept| {
        weak.upgrade().is_some_and(|p| accept(p))
    });
    let stale = iface_object::WeakVersion::new(root.program.clone(), |_, _| false);
    let older = d.create(root.clone()).unwrap();
    let mut slot = d.prepare_wake(root.clone(), Arc::new(13u8)).unwrap();
    assert!(d.get(&slot.id).is_err());
    let id = slot.id.clone();
    let cause = super::tests::id("event", 901);
    d.set_manual_claims(true);
    assert!(!d.try_admit_wake(&mut slot, &cause, &program, &mut || panic!("manual claim")));
    d.set_manual_claims(false);
    d.row(&id).with(|_| {
        assert!(!d.try_admit_wake(&mut slot, &cause, &program, &mut || panic!("row contended")))
    });
    host.enable(true);
    assert!(!d.try_admit_wake(&mut slot, &cause, &stale, &mut || panic!("stale program")));
    assert_eq!(d.ready_queue(), [older.clone()]);
    let mut installed = false;
    assert!(d.try_admit_wake(&mut slot, &cause, &program, &mut || installed = true));
    assert!(installed);
    let samples = host.records.lock().unwrap();
    let activity_samples: Vec<_> = samples
        .iter()
        .filter(|r| r.activity.as_ref() == Some(&id))
        .collect();
    assert_eq!(
        activity_samples.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [
            "activity.state.created",
            "activity.carrier.ready",
            "activity.state.ready"
        ]
    );
    assert_ne!(activity_samples[0].cause, activity_samples[2].cause);
    assert_eq!(activity_samples[1].cause.as_ref(), Some(&cause));
    drop(samples);
    assert!(host.events.lock().unwrap().is_empty());
    host.enable(false);
    assert!(!d.try_admit_wake(&mut slot, &cause, &program, &mut || panic!("second use")));
    assert_eq!(d.ready_queue(), [older.clone(), id.clone()]);
    assert_eq!(d.next(7).unwrap().id, older);
    let running = d.next(7).unwrap();
    assert_eq!(running.id, id);
    assert_eq!(running.start.cause, Some(cause.clone()));
    assert_eq!(Arc::strong_count(&pin), 2);
    d.finish(&id, EndState::Completed(None)).unwrap();
    d.release(&id, iface_activity::ReleaseWhen::Now).unwrap();
    assert_eq!(Arc::strong_count(&pin), 1);
    d.set_manual_claims(true);
    let mut manual = d.prepare_wake(root, Arc::new(13u8)).unwrap();
    assert!(d.try_admit_wake_for(
        iface_activity::WakeConsumer::Manual,
        &mut manual,
        &cause,
        &program,
        &mut || {}
    ));
    d.set_manual_claims(false);
    assert!(d.claim(7, true, true).is_none());
    d.delegate_to_executor(&manual.id);
    assert_eq!(d.next(7).unwrap().id, manual.id);
}

#[test]
fn unpublished_reservations_have_no_record_event_or_witness() {
    let (d, host) = setup();
    let pending = d.reserve_creation(start(None)).unwrap();
    let id = pending.id().clone();
    assert_eq!(d.get(&id), Err(ActivityError::Unknown));
    assert_eq!(d.cancel(&id), Err(ActivityError::Unknown));
    assert!(d.activity_generation(&id).is_none());
    assert!(matches!(d.watch_reclamation(&id), Err(ActivityError::Unknown)));
    assert!(d.claim(0, false, true).is_none());
    drop(pending);
    assert!(host.events.lock().unwrap().is_empty());
    assert_eq!(d.activity_usage().unwrap().records, 0);
    let next = d.reserve_creation(start(None)).unwrap();
    assert_ne!(next.id(), &id);
    let other = setup().0;
    assert_eq!(
        other.publish_reserved(next, Vec::new(), None),
        Err(iface_activity::ReservationError::Activity(ActivityError::InvalidTransition))
    );
    assert_eq!(other.activity_usage().unwrap().records, 0);
}

#[test]
fn a_reserved_child_cannot_publish_after_its_parent_ends() {
    for end in [EndState::Cancelled, EndState::Completed(None)] {
        let (d, _) = setup();
        let parent = d.create(start(None)).unwrap();
        assert_eq!(d.next(0).unwrap().id, parent);
        let child = d.reserve_creation(start(Some(&parent))).unwrap();
        let id = child.id().clone();
        if end == EndState::Cancelled {
            d.cancel(&parent).unwrap();
        } else {
            d.finish(&parent, end).unwrap();
        }
        let before = d.activity_usage().unwrap();
        let resource = Arc::new(());
        let result = d.publish_reserved(child, vec![resource.clone()], None);
        assert!(matches!(result, Err(iface_activity::ReservationError::Activity(
            ActivityError::Unknown | ActivityError::InvalidTransition))));
        assert_eq!(Arc::strong_count(&resource), 1);
        assert_eq!(d.activity_usage().unwrap(), before);
        assert_eq!(d.get(&id), Err(ActivityError::Unknown));
    }
}

#[test]
fn concurrent_reservations_are_claimed_only_on_their_initial_cpu() {
    let (d, _) = setup();
    let barrier = std::sync::Barrier::new(8);
    let ids = thread::scope(|scope| {
        let workers = (0..8).map(|cpu| {
            let d = &d;
            let barrier = &barrier;
            scope.spawn(move || {
                let token = d.reserve_creation(start(None)).unwrap();
                let id = token.id().clone();
                barrier.wait();
                assert_eq!(d.publish_reserved(token, vec![Arc::new(cpu)], Some(cpu)), Ok(id.clone()));
                id
            })
        }).collect::<Vec<_>>();
        workers.into_iter().map(|w| w.join().unwrap()).collect::<Vec<_>>()
    });
    assert_eq!(d.activity_usage().unwrap().records, ids.len());
    for (cpu, id) in ids.iter().enumerate().rev() {
        assert_eq!(d.next(cpu as u32).unwrap().id, *id);
        assert_eq!(*d.attachment(id).unwrap().downcast::<u32>().unwrap(), cpu as u32);
    }
}
