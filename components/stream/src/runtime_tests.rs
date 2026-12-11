use crate::*;
use agent_env::{EnvironmentComponent, EnvironmentServices};
use agent_os_activity::{ActivityServices, ActivityState, Dispatcher};
use agent_os_event::{EventBus, EventState};
use alloc::{boxed::Box, format, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, EndState, ResumeState, State, WaitCondition};
use iface_environment::{
    Environments, ForkMode, FragmentAccess, Implementor, Interface, Parameter, PinRequest, Region, RegionPins,
    Signature, Target as BindingTarget, TargetKind, ValueType,
};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_kernel::{Call, CallContext, KernelInterface, Value};
use iface_object::{
    ChangeSink, ObjectChange, ObjectData, ObjectError, ObjectId, Objects, ReferenceKind,
};
use iface_stream::{
    Edit, ExecuteError, Exit, NativeExecutor, NativePublisher, ProgramStreams, View,
};
use objects::{Manager, MemoryType, ProgramRegistry};
use objstore::MemoryStore;

#[path = "../test_support/host.rs"]
pub(super) mod host;
use host::{Host, HostLock};

#[path = "../test_support/suite.rs"]
mod workloads;

#[test]
fn native_workloads_check_files_results_and_missing_command_resume() {
    let f = Fixture::new();
    let rig = workloads::Rig {
        stream: &f.stream,
        env: f.env.as_ref(),
        objects: f.objects.as_ref(),
        activities: f.activities.as_ref(),
        owner: &f.owner,
        cpu: 0,
    };
    assert!(
        rig.evaluate(workloads::Task::Debug, workloads::ORIGINAL)
            .unwrap_err()
            .contains("output /out")
    );
    // A real provider response computes the right bytes but leaves the activity waiting.
    let missing = rig
        .evaluate(
            workloads::Task::Decimal,
            include_str!("../test_support/model-open-exit.stream"),
        )
        .unwrap_err();
    for detail in ["Code missing", "exit done", "disconnect", "[1]", "ret"] {
        assert!(missing.contains(detail), "missing {detail} in {missing}");
    }
    // The immediate is valid, but the following conditional requires a comparison.
    let branch = rig.evaluate(workloads::Task::Statistics,
        include_str!("../test_support/model-immediate.stream")).unwrap_err();
    for detail in ["line 13", "je newline", "cmp or test"] {
        assert!(branch.contains(detail), "missing {detail} in {branch}");
    }
    let fallthrough = include_str!("../test_support/model-fallthrough.stream");
    let error = rig
        .evaluate(workloads::Task::Decimal, fallthrough)
        .unwrap_err();
    for detail in ["line 24", "movb [out+2], r10", "falls through", "write ret"] {
        assert!(error.contains(detail), "missing {detail} in {error}");
    }
    assert_eq!(
        rig.evaluate(workloads::Task::Decimal, &format!("{fallthrough}ret\n"))
            .unwrap(),
        5
    );
    for task in workloads::TASKS {
        assert!(
            rig.evaluate(task, task.example())
                .unwrap_or_else(|e| panic!("{}: {e}", task.name()))
                >= 2
        );
    }
}

#[test]
fn hardware_fault_byte_offset_locates_the_faulting_isa_statement() {
    struct Report(usize);
    impl NativeExecutor for Report {
        type Frame = NativeFrame;
        type Stop = NativeStop;
        fn enter(
            &self,
            _: u32,
            _: &mut NativeFrame,
            _: &mut [&mut [u8]],
            _: &[View],
        ) -> Result<NativeStop, ExecuteError> {
            Err(ExecuteError::Fault(iface_stream::HardwareFault {
                kind: iface_stream::FaultKind::Page,
                offset: self.0,
                error_code: 0,
                address: None,
            }))
        }
    }
    let f = Fixture::new();
    let proof = verify(".entry e\ne:\nmov r8,4\nadd r8,r8\nret", &[]).unwrap();
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let map = image.source.as_deref().unwrap();
    let binding = BindingFrame::new(&proof, vec![]).unwrap();
    let mut cursor = Cursor::new(proof.hash());
    assert!(
        binding
            .enter_for(
                &Report(map.starts[1] + 1),
                Some(map),
                None,
                &f.environment,
                f.env.as_ref(),
                None,
                &mut cursor,
                false,
                &mut None,
                |_| {},
            )
            .is_err()
    );
    assert_eq!(proof.instructions()[cursor.pc as usize].line, 4);
}

fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: n,
    }
}

fn check_summary(f: &Fixture, activity: &ObjectId, event: &iface_event::Event, required: &[&str]) {
    let summary = &event
        .attributes
        .iter()
        .find(|a| a.name == "summary")
        .expect("event summary")
        .value;
    assert_eq!(
        f.tool("stream.describe", vec![Value::Object(activity.clone())])
            .unwrap(),
        [summary.clone()]
    );
    let Value::Text(text) = summary else {
        panic!("text summary")
    };
    for term in required {
        assert!(text.contains(term), "missing {term:?} in {text}");
    }
}

struct Publisher;
struct HostProgram(Arc<NativeImage>);
impl NativePublisher for Publisher {
    type Image = Arc<NativeImage>;
    type Proof = VerifiedFragment;
    type Program = HostProgram;
    fn publish(
        &self,
        image: Self::Image,
        proof: &Self::Proof,
    ) -> Result<HostProgram, ExecuteError> {
        assert_eq!(image.hash(), proof.hash());
        Ok(HostProgram(image))
    }
}
impl NativeExecutor for HostProgram {
    type Frame = NativeFrame;
    type Stop = NativeStop;
    fn enter(
        &self,
        pc: u32,
        frame: &mut NativeFrame,
        buffers: &mut [&mut [u8]],
        views: &[View],
    ) -> Result<NativeStop, ExecuteError> {
        let mut arena = Vec::new();
        let offsets: Vec<_> = buffers
            .iter()
            .map(|b| {
                let pos = arena.len();
                arena.extend_from_slice(b);
                pos
            })
            .collect();
        let views = views
            .iter()
            .map(|view| match *view {
                View::Open => MemoryView::Open,
                View::Bounds => MemoryView::OutOfBounds,
                View::Region {
                    buffer,
                    offset,
                    length,
                } => MemoryView::Bound {
                    slot: 0,
                    region: Region {
                        object: id("host", 0),
                        offset: (offsets[buffer] + offset) as u64,
                        length: length as u64,
                    },
                },
            })
            .collect::<Vec<_>>();
        let (stop, new_frame, out) = native_tests::enter(&self.0, pc, *frame, &views, &arena, true);
        for (buf, offset) in buffers.iter_mut().zip(offsets) {
            buf.copy_from_slice(&out[offset..offset + buf.len()]);
        }
        *frame = new_frame;
        Ok(stop)
    }
}
#[derive(Default)]
struct Changes(
    std::sync::OnceLock<alloc::sync::Weak<dyn ChangeSink>>,
    std::sync::Mutex<Vec<ObjectChange>>,
);
impl ChangeSink for Changes {
    fn changed(&self, change: ObjectChange) {
        self.1.lock().unwrap().push(change.clone());
        if let Some(sink) = self.0.get().and_then(alloc::sync::Weak::upgrade) {
            sink.changed(change);
        }
    }
}

struct EventEntropy {
    source: Arc<Host>,
    pause: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
}

impl iface_platform::Entropy for EventEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), iface_platform::PlatformError> {
        let pause = self.pause.lock().unwrap().take();
        if let Some(gate) = pause {
            gate.wait();
            gate.wait();
        }
        self.source.fill(bytes)
    }
}

#[derive(Default)]
struct TestOwners {
    usage: std::sync::OnceLock<iface_object::ResourceCounter>,
    retired: std::sync::Mutex<alloc::collections::BTreeSet<ObjectId>>,
    callback: std::sync::OnceLock<Arc<dyn Fn(&ObjectId) + Send + Sync>>,
}

impl iface_object::AgentResourceOwners for TestOwners {
    fn register_resource_counter(&self, counter: iface_object::ResourceCounter) {
        assert!(self.usage.set(counter).is_ok());
    }

    fn is_live(&self, id: &ObjectId) -> bool {
        !self.retired.lock().unwrap().contains(id)
    }
    fn on_retirement(&self, callback: Arc<dyn Fn(&ObjectId) + Send + Sync>) {
        assert!(self.callback.set(callback).is_ok());
    }
}

impl TestOwners {
    fn retire(&self, id: &ObjectId) {
        self.retired.lock().unwrap().insert(id.clone());
        self.callback.get().unwrap()(id);
    }
}

struct Fixture {
    batch: iface_stream::SubmissionBatch,
    owners: Arc<TestOwners>,
    changes: Arc<Changes>,
    event_entropy: Arc<EventEntropy>,
    stream: Arc<StreamRuntime<HostLock<StreamState>>>,
    env: Arc<EnvironmentComponent<HostLock<agent_env::EnvironmentState>>>,
    objects: Arc<dyn Objects>,
    activities: Arc<dyn Activities>,
    events: Arc<dyn Events>,
    owner: ObjectId,
    environment: ObjectId,
}
impl Fixture {
    fn tool(&self, name: &str, args: Vec<Value>) -> Result<Vec<Value>, iface_kernel::CallError> {
        let ctx = CallContext {
            agent: self.owner.clone(),
            activity: id("activity", 9),
        };
        let outcome = self.stream.invoke(
            &ctx,
            Call {
                name: name.into(),
                arguments: args,
            },
        )?;
        let iface_kernel::CallOutcome::Returned(values) = outcome else {
            panic!("synchronous tool")
        };
        Ok(values)
    }
    fn new() -> Self {
        Self::open(
            Arc::new(MemoryStore::new(HostLock::new)),
            Arc::new(Host::default()),
        )
    }

    fn open(store: Arc<dyn iface_object::ObjectStore>, host: Arc<Host>) -> Self {
        Self::open_with_execution(store, host, true)
    }

    fn interpreted() -> Self {
        Self::open_with_execution(
            Arc::new(MemoryStore::new(HostLock::new)),
            Arc::new(Host::default()),
            false,
        )
    }

    fn open_with_execution(
        store: Arc<dyn iface_object::ObjectStore>,
        host: Arc<Host>,
        native: bool,
    ) -> Self {
        Self::open_with_pins(store, host, native, |pins| pins)
    }

    fn open_with_pins(
        store: Arc<dyn iface_object::ObjectStore>,
        host: Arc<Host>,
        native: bool,
        wrap: impl FnOnce(Arc<dyn RegionPins>) -> Arc<dyn RegionPins>,
    ) -> Self {
        let event_entropy = Arc::new(EventEntropy {
            source: host.clone(),
            pause: Default::default(),
        });
        let events: Arc<dyn Events> = Arc::new(EventBus::new(HostLock::new(EventState::new(128))));
        let activities: Arc<dyn Activities> = Arc::new(Dispatcher::new(
            HostLock::new(ActivityState::default()),
            ActivityServices {
                clock: host.clone(),
                entropy: host.clone(),
                current_cpu: || 0,
                events: events.clone(),
                measurements: host.clone(),
                semantic_candidates: Arc::new(|c| assert!(c.is_empty())),
            },
        ));
        let changes = Arc::new(Changes::default());
        let objects: Arc<dyn Objects> =
            Arc::new(Manager::new(host.clone(), changes.clone(), HostLock::new));
        objects
            .register(Box::new(MemoryType::new("bytes", HostLock::new)))
            .unwrap();
        let env = Arc::new(
            EnvironmentComponent::register(
                EnvironmentServices {
                    objects: objects.clone(),
                    store: store.clone(),
                    events: events.clone(),
                    activities: activities.clone(),
                    kernel: host.clone(),
                    clock: host.clone(),
                    entropy: event_entropy.clone(),
                },
                HostLock::new,
            )
            .unwrap(),
        );
        let programs = Arc::new(
            ProgramRegistry::install(
                objects.clone(),
                Arc::new(|_, _, _, _, _| Err(ObjectError::Unsupported)),
                HostLock::new,
            )
            .unwrap(),
        );
        assert!(
            changes
                .0
                .set(Arc::downgrade(&(env.clone() as Arc<dyn ChangeSink>)))
                .is_ok()
        );
        let owners = Arc::new(TestOwners::default());
        let stream = Arc::new(
            StreamRuntime::install(
                StreamServices {
                    programs,
                    objects: objects.clone(),
                    store,
                    environments: env.clone(),
                    pins: wrap(env.clone()),
                    kernel: host.clone(),
                    activities: activities.clone(),
                    events: events.clone(),
                    clock: host.clone(),
                    entropy: host.clone(),
                    measurements: host,
                    retire_publication: Arc::new(crate::retry_publication_on_host),
                },
                |image, proof| Ok(Arc::new(Publisher.publish(image, proof)?)),
                HostLock::new,
            )
            .unwrap()
            .with_resource_owners(owners.clone())
            .with_native_execution(native)
            .with_stored_programs(),
        );
        let backend = Arc::new(StreamCallBackend(Arc::downgrade(&stream)));
        activities
            .register_category(iface_activity::ExecutorClass::STREAM, backend.clone())
            .unwrap();
        env.install_stream_calls(backend).unwrap();
        let environment = env.create().unwrap();
        let owner = id("agent", 100);
        events
            .subscribe(Subscription {
                id: id("subscription", 1),
                owner: owner.clone(),
                filter: Filter {
                    kind: None,
                    scope: ObjectScope::Any,
                    attributes: vec![],
                    semantic: None,
                },
                delivery: Delivery::Inbox,
                coalesce: false,
            })
            .unwrap();
        Self {
            batch: stream.open_submission_batch().unwrap(),
            owners,
            event_entropy,
            changes,
            stream,
            env,
            objects,
            activities,
            events,
            environment,
            owner,
        }
    }
    fn next(&self, id: &ObjectId) {
        assert_eq!(self.activities.next(0).unwrap().id, *id);
    }
    fn source(&self, text: &str) -> iface_stream::Fragment {
        self.stream.submit_scoped(&self.batch, text, &self.environment).unwrap()
    }
    fn bind_double(&self) -> (ObjectId, iface_environment::Slot) {
        let entry = self.source(".entry e\ne:\nadd r8,r8\nret").hash;
        let flow = self.stream.create(entry, &self.environment).unwrap();
        let slot = self
            .env
            .declare(&self.environment, "double", TargetKind::Interface, None)
            .unwrap();
        self.env
            .bind(
                &self.environment,
                slot,
                BindingTarget::Interface(Interface {
                    signature: Signature {
                        parameters: vec![Parameter {
                            name: "x".into(),
                            kind: ValueType::I64,
                        }],
                        returns: vec![ValueType::I64],
                    },
                    implementor: Implementor::Stream {
                        flow: flow.clone(),
                        entry,
                        environment: self.environment.clone(),
                    },
                }),
            )
            .unwrap();
        (flow, slot)
    }

    fn invoke_double(&self, parent: &ObjectId, slot: iface_environment::Slot, x: i64) -> ObjectId {
        let ctx = CallContext {
            agent: self.owner.clone(),
            activity: parent.clone(),
        };
        match self
            .env
            .invoke(&ctx, &self.environment, slot, vec![Value::I64(x)])
            .unwrap()
        {
            iface_kernel::CallOutcome::Pending(request) => request,
            _ => panic!("external stream call must return a request"),
        }
    }

    fn edge(hash: iface_object::ContentHash) -> Exit {
        Exit {
            fragment: hash,
            number: 0,
        }
    }
}

#[test]
fn dispatch_rechecks_a_registered_program_deleted_after_activity_creation() {
    let f = Fixture::new();
    let hash = f.source(".entry e\ne:\nret").hash;
    let flow = f.stream.create(hash, &f.environment).unwrap();
    let id = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    let revision = f.activities.get(&id).unwrap().start.program;
    f.objects.delete(&revision.id).unwrap();
    f.next(&id);
    assert!(f.stream.step(&id).is_err());
}

#[test]
fn describe_an_unknown_activity_id() {
    let f = Fixture::new();
    assert_eq!(
        f.tool("stream.describe", vec![Value::Object(id("activity", u128::MAX))]),
        Err(iface_kernel::CallError::Failed("UnknownObject".into())),
    );
}

#[test]
fn ten_thousand_ended_streams_release_the_run_and_preserve_the_last_frame() {
    let f = Fixture::interpreted();
    f.events.unsubscribe(&id("subscription", 1)).unwrap();
    let fragment = f.source(".entry e\ne:\nmov r8,42\nret").hash;
    let flow = f.stream.create(fragment, &f.environment).unwrap();
    let mut first = None;
    for _ in 0..10_000 {
        let activity = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        let scheduled = f.activities.next(0).unwrap();
        assert_eq!(scheduled.id, activity);
        f.activities.execute(&scheduled).unwrap();
        assert_eq!(f.stream.active_run_count(), 0);
        assert_eq!(
            f.activities.get(&activity).unwrap().state,
            State::Ended(EndState::Completed(None))
        );
        assert_eq!(
            f.stream.read_frame(&activity).unwrap().registers,
            [42, 0, 0, 0, 0, 0, 0, 0]
        );
        if first.is_none() {
            first = Some(activity);
        } else {
            let attachment = Arc::downgrade(&f.activities.attachment(&activity).unwrap());
            f.activities
                .release(&activity, iface_activity::ReleaseWhen::Now)
                .unwrap();
            assert!(attachment.upgrade().is_none());
            assert_eq!(
                f.stream.read_frame(&activity),
                Err(iface_stream::StreamError::UnknownObject)
            );
        }
    }
    let first = first.unwrap();
    let frame = f.stream.read_frame(&first).unwrap();
    assert_eq!(frame.vectors, [[0; 16]; 8]);
    assert!(
        f.stream
            .describe(&first)
            .unwrap()
            .ends_with("r8=42, r9=0, r10=0, r11=0, r12=0, r13=0, r14=0, r15=0. Activity has ended.")
    );
    assert_eq!(
        f.stream.write_frame(&first, frame),
        Err(iface_stream::StreamError::Running)
    );
}

#[test]
fn public_starts_release_terminal_records_and_their_frame_attachments() {
    use iface_activity::{ActivityError, EntryExecutor, ReleaseWhen};
    let f = Fixture::interpreted();
    let fragment = f.source(".entry e\ne:\nmov r8,42\nret").hash;
    let flow = f.stream.create(fragment, &f.environment).unwrap();
    let parent = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    let scheduled_parent = f.activities.next(0).unwrap();
    assert_eq!(scheduled_parent.id, parent);
    let root_attachment = Arc::downgrade(&f.activities.attachment(&parent).unwrap());
    f.activities.release(&parent, ReleaseWhen::Now).unwrap();
    let caller = CallContext {
        agent: f.owner.clone(),
        activity: parent,
    };
    let mut children = Vec::new();
    for launch in [false, true] {
        let child = if launch {
            StreamCallBackend(Arc::downgrade(&f.stream))
                .launch(
                    &caller,
                    &f.stream.revision(&flow).unwrap(),
                    &iface_program::Entry::Stream {
                        flow: flow.clone(),
                        fragment,
                    },
                    &f.environment,
                    None,
                )
                .unwrap()
        } else {
            let result = f
                .stream
                .invoke(
                    &caller,
                    Call {
                        name: "stream.start".into(),
                        arguments: vec![
                            Value::Object(flow.clone()),
                            Value::Object(f.environment.clone()),
                        ],
                    },
                )
                .unwrap();
            let iface_kernel::CallOutcome::Returned(values) = result else {
                panic!("expected child ID")
            };
            let [Value::Object(id)] = &values[..] else {
                panic!("expected child ID")
            };
            id.clone()
        };
        let before = f.tool("stream.describe", vec![Value::Object(child.clone())]).unwrap();
        assert!(matches!(before.as_slice(), [Value::Text(description)]
            if description.contains("has not run yet (0 frames)") && description.ends_with("instruction 0.")));
        let attachment = Arc::downgrade(&f.activities.attachment(&child).unwrap());
        let scheduled = f.activities.next(1).unwrap();
        assert_eq!(scheduled.id, child);
        f.activities.execute(&scheduled).unwrap();
        drop(scheduled);
        assert_eq!(
            f.activities.get(&child).unwrap().state,
            State::Ended(EndState::Completed(None))
        );
        assert_eq!(f.stream.read_frame(&child).unwrap().registers[0], 42);
        children.push((child, attachment));
    }
    f.activities.execute(&scheduled_parent).unwrap();
    assert_eq!(
        f.activities.get(&caller.activity),
        Err(ActivityError::Unknown)
    );
    assert!(root_attachment.upgrade().is_none());
    for (child, attachment) in children {
        assert_eq!(f.activities.get(&child), Err(ActivityError::Unknown));
        assert!(attachment.upgrade().is_none());
    }
    assert_eq!(f.stream.active_run_count(), 0);
}

#[test]
fn raw_stream_starts_publish_a_final_frame_only_with_the_creators_slot() {
    let f = Fixture::interpreted();
    let entry = f
        .source(".entry e\n.exit next\ne:\nmov r8,17\nexit next")
        .hash;
    let flow = f.stream.create(entry, &f.environment).unwrap();
    for with_slot in [false, true] {
        let start = iface_activity::Start {
            agent: f.owner.clone(),
            program: f.stream.revision(&flow).unwrap(),
            environment: f.environment.clone(),
            input: None,
            cause: None,
            parent: None,
            resume: crate::Cursor::new(entry).resume(),
        };
        let activity = if with_slot {
            f.activities
                .create_with_attachment(start, f.stream.activity_attachment())
        } else {
            f.activities.create(start)
        }
        .unwrap();
        f.next(&activity);
        assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Waiting);
        let frame = f.stream.read_frame(&activity).unwrap();
        assert_eq!(frame.registers[0], 17);
        f.activities.cancel(&activity).unwrap();
        let expected = if with_slot {
            Ok(frame)
        } else {
            Err(iface_stream::StreamError::UnknownObject)
        };
        assert_eq!(f.stream.read_frame(&activity), expected);
        f.activities
            .release(&activity, iface_activity::ReleaseWhen::Now)
            .unwrap();
        assert_eq!(
            f.stream.read_frame(&activity),
            Err(iface_stream::StreamError::UnknownObject)
        );
    }
}

#[test]
fn edge_and_interface_calls_share_one_activity_depth_limit() {
    for (edge_call, interface_call) in [(true, false), (false, true), (true, true)] {
        let f = Fixture::interpreted();
        let edge = ".entry e\n.exit child\n.exit after\ne:\ncall.edge child,after";
        let call = ".entry e\n.interface recur () -> ()\ne:\ncall recur () -> ()\nret";
        let entry = f.source(if edge_call { edge } else { call }).hash;
        let flow = f.stream.create(entry, &f.environment).unwrap();
        if edge_call {
            let target = if interface_call {
                f.source(call).hash
            } else {
                entry
            };
            f.stream
                .edit(
                    &flow,
                    Edit::Append {
                        edge: Fixture::edge(entry),
                        fragment: target,
                    },
                )
                .unwrap();
        }
        if interface_call {
            let slot = f.env.find(&f.environment, "recur").unwrap();
            f.env
                .bind(
                    &f.environment,
                    slot,
                    BindingTarget::Interface(Interface {
                        signature: Signature {
                            parameters: vec![],
                            returns: vec![],
                        },
                        implementor: Implementor::Stream {
                            flow: flow.clone(),
                            entry,
                            environment: f.environment.clone(),
                        },
                    }),
                )
                .unwrap();
        }
        let activity = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&activity);
        let mut calls = 0;
        for _ in 0..(crate::MAX_CALL_DEPTH + 1) * 4 {
            let progress = f.stream.step(&activity).unwrap();
            if progress == Progress::Waiting {
                break;
            }
            calls += 1;
        }
        assert!(calls >= crate::MAX_CALL_DEPTH);
        assert_eq!(
            f.activities.get(&activity).unwrap().state,
            State::Waiting(WaitCondition::StreamFault {
                activity: activity.clone()
            })
        );
        assert!(
            f.events
                .drain(&f.owner, Delivery::Inbox, 2048)
                .iter()
                .any(|e| e.kind == "stream.fault"
                    && e.content == Value::Text("call stack overflow".into()))
        );
        let independent = f
            .stream
            .create(f.source(".entry e\ne:\nret").hash, &f.environment)
            .unwrap();
        let other = f
            .stream
            .start(&independent, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&other);
        assert_eq!(f.stream.drive(&other).unwrap(), Progress::Ended);
    }
}

#[test]
fn terminal_callers_release_pending_and_unclaimed_agent_replies() {
    let f = Fixture::interpreted();
    let entry = f.source(".entry e\ne:\nret").hash;
    let flow = f.stream.create(entry, &f.environment).unwrap();
    let worker = id("agent", 713);
    let slot = f
        .env
        .declare(&f.environment, "ask", TargetKind::Interface, None)
        .unwrap();
    f.env
        .bind(
            &f.environment,
            slot,
            BindingTarget::Interface(Interface {
                signature: Signature {
                    parameters: vec![],
                    returns: vec![ValueType::U64],
                },
                implementor: Implementor::Agent(worker.clone()),
            }),
        )
        .unwrap();
    let inbox = id("environment-events", 0);
    f.env.watch_deletions().unwrap();
    let baseline = f.events.subscriptions(&inbox).len();
    for terminal in [
        EndState::Cancelled,
        EndState::Completed(None),
        EndState::Failed("test".into()),
    ] {
        let parent = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&parent);
        let caller = CallContext {
            agent: f.owner.clone(),
            activity: parent.clone(),
        };
        let invoke = || f.env.invoke(&caller, &f.environment, slot, vec![]);
        let request = || match invoke().unwrap() {
            iface_kernel::CallOutcome::Pending(id) => id,
            _ => panic!("expected asynchronous request"),
        };
        let claimed = request();
        f.env
            .reply(&parent, &claimed, &worker, &[Value::U64(1)])
            .unwrap();
        assert_eq!(
            f.env.take_reply_result(&parent, &claimed),
            Some(Ok(vec![Value::U64(1)]))
        );
        assert_eq!(f.events.subscriptions(&inbox).len(), baseline);
        let unanswered = request();
        let unclaimed = request();
        assert_eq!(f.events.subscriptions(&inbox).len(), baseline);
        f.env
            .reply(&parent, &unclaimed, &worker, &[Value::U64(2)])
            .unwrap();
        assert!(!f.env.reply_ready(&parent, &unanswered));
        assert!(f.env.reply_ready(&parent, &unclaimed));
        assert_eq!(f.env.retained_request_count(), 2);
        // Fill and then overflow even this fixture's 128-entry inbox. There is
        // no environment entry between the caller ending and the second burst.
        let flood = |first| {
            for n in first..first + 160 {
                f.events.publish(iface_event::Event {
                    id: id("event", n), kind: "object.deleted".into(), source: id("bytes", n),
                    related: vec![], time_ns: 0, cause: None, attributes: vec![], content: Value::Unit,
                }).unwrap();
            }
        };
        flood(1000);
        if terminal == EndState::Cancelled {
            f.activities.cancel(&parent).unwrap();
        } else {
            f.activities.finish(&parent, terminal).unwrap();
        }
        flood(2000);
        // Unrelated lookup leaves reclamation to the explicit maintenance sweep.
        assert_eq!(f.env.find(&f.environment, "ask").unwrap(), slot);
        assert_eq!(f.env.retained_request_count(), 2);
        f.env.reap_ended_callers();
        assert_eq!(f.events.subscriptions(&inbox).len(), baseline);
        assert_eq!(f.env.retained_request_count(), 0);
        assert!(!f.env.reply_ready(&parent, &unclaimed));
        assert!(
            f.env
                .reply(&parent, &unanswered, &worker, &[Value::U64(3)])
                .is_err()
        );
        assert!(invoke().is_err());
        assert_eq!(f.env.retained_request_count(), 0);
        assert_eq!(f.events.subscriptions(&inbox).len(), baseline);
    }
}

#[test]
fn cancelled_code_wait_keeps_the_published_frame_after_observers_receive_the_event() {
    let f = Fixture::interpreted();
    let fragment = f
        .source(".entry e\n.exit next\ne:\nmov r10,73\nexit next")
        .hash;
    let flow = f.stream.create(fragment, &f.environment).unwrap();
    let activity = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Waiting);
    let frame = f.stream.read_frame(&activity).unwrap();
    f.activities.cancel(&activity).unwrap();
    assert!(
        f.events
            .drain(&f.owner, Delivery::Inbox, 128)
            .iter()
            .any(|event| event.kind == "activity.state"
                && event.source == activity
                && event
                    .attributes
                    .iter()
                    .any(|a| a.value == Value::Text("cancelled".into())))
    );
    assert_eq!(f.stream.active_run_count(), 0);
    assert_eq!(f.stream.read_frame(&activity).unwrap(), frame);
    assert!(
        f.stream
            .describe(&activity)
            .unwrap()
            .ends_with("Activity has ended.")
    );
}

#[test]
fn public_environment_call_delivers_each_child_terminal_state_once() {
    use iface_activity::{EndState, State, WaitCondition};
    for outcome in ["returned", "failed", "cancelled"] {
        let f = Fixture::new();
        let (flow, slot) = f.bind_double();
        let parent = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&parent);
        let request = f.invoke_double(&parent, slot, -21);
        f.activities
            .wait(
                &parent,
                f.activities.get(&parent).unwrap().resume,
                WaitCondition::InterfaceReply(request.clone()),
            )
            .unwrap();
        let child = f.activities.next(1).unwrap();
        assert_eq!(child.start.parent.as_ref(), Some(&parent));
        match outcome {
            "returned" => assert_eq!(f.stream.drive(&child.id).unwrap(), Progress::Ended),
            "cancelled" => f.activities.cancel(&child.id).unwrap(),
            _ => {
                f.objects.delete(&flow).unwrap();
                f.activities.execute(&child).unwrap();
                assert!(matches!(
                    f.activities.get(&child.id).unwrap().state,
                    State::Ended(EndState::Failed(_))
                ));
            }
        }
        assert_eq!(f.activities.get(&parent).unwrap().state, State::Ready);
        if outcome == "returned" {
            let events = f.events.drain(&f.owner, Delivery::Inbox, 128);
            let end = events
                .iter()
                .position(|event| event.kind == "stream.end" && event.related.contains(&child.id))
                .unwrap();
            let wake = events
                .iter()
                .rposition(|event| {
                    event.kind == "activity.state"
                        && event.source == parent
                        && event
                            .attributes
                            .iter()
                            .any(|a| a.value == Value::Text("ready".into()))
                })
                .unwrap();
            assert!(
                end < wake,
                "the caller may take its reply as soon as it wakes"
            );
        }
        let reply = f.env.take_reply_result(&parent, &request).unwrap();
        match outcome {
            "returned" => assert_eq!(reply, Ok(vec![Value::I64(-42)])),
            "cancelled" => assert!(
                matches!(reply,Err(iface_kernel::CallError::Failed(s)) if s.contains("cancelled"))
            ),
            _ => assert!(matches!(reply,Err(iface_kernel::CallError::Failed(s)) if !s.is_empty())),
        }
        assert!(f.env.take_reply_result(&parent, &request).is_none());
    }
}

#[test]
fn ten_thousand_claimed_and_unclaimed_stream_replies_release_children_and_frames() {
    use iface_activity::{ActivityError, ReleaseWhen};

    for claim in [true, false] {
        let f = Fixture::interpreted();
        f.events.unsubscribe(&id("subscription", 1)).unwrap();
        let (flow, slot) = f.bind_double();
        let retained = f.env.retained_request_count();
        for x in 0..10_000 {
            let parent = f
                .stream
                .start(&flow, &f.environment, &f.owner, None)
                .unwrap();
            f.next(&parent);
            let request = f.invoke_double(&parent, slot, x);
            let child = f.activities.next(1).unwrap();
            assert_eq!(child.start.parent.as_ref(), Some(&parent));
            let attachment = Arc::downgrade(&f.activities.attachment(&child.id).unwrap());
            f.activities.execute(&child).unwrap();
            assert_eq!(
                f.activities.get(&child.id).unwrap().state,
                State::Ended(EndState::Completed(None))
            );
            assert_eq!(
                f.stream.read_frame(&child.id).unwrap().registers[0],
                (2 * x) as u64
            );
            assert!(f.env.reply_ready(&parent, &request));

            if claim {
                assert_eq!(
                    f.env.take_reply_result(&parent, &request),
                    Some(Ok(vec![Value::I64(2 * x)]))
                );
                assert_eq!(f.activities.get(&child.id), Err(ActivityError::Unknown));
                f.activities
                    .finish(&parent, EndState::Completed(None))
                    .unwrap();
            } else {
                f.activities.cancel(&parent).unwrap();
            }
            // Check the abandoned reply before starting another call.
            assert!(!f.env.reply_ready(&parent, &request));
            assert!(f.env.take_reply_result(&parent, &request).is_none());
            assert_eq!(f.activities.get(&child.id), Err(ActivityError::Unknown));
            assert!(f.stream.read_frame(&child.id).is_err());
            assert!(attachment.upgrade().is_none());
            assert_eq!(f.stream.active_run_count(), 0);
            f.activities.release(&parent, ReleaseWhen::Now).unwrap();
        }
        assert_eq!(f.env.retained_request_count(), retained);
    }
}

#[test]
fn a_claimed_reply_stays_consumed_while_an_active_descendant_delays_release() {
    let f = Fixture::interpreted();
    let (flow, slot) = f.bind_double();
    let parent = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&parent);
    let request = f.invoke_double(&parent, slot, 21);
    let child = f.activities.next(1).unwrap();
    let descendant = f
        .stream
        .start(&flow, &f.environment, &f.owner, Some(child.id.clone()))
        .unwrap();
    f.next(&descendant);
    f.activities.execute(&child).unwrap();

    assert_eq!(
        f.env.take_reply_result(&parent, &request),
        Some(Ok(vec![Value::I64(42)]))
    );
    assert_eq!(
        f.activities.get(&child.id).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
    assert!(!f.env.reply_ready(&parent, &request));
    assert!(f.env.take_reply_result(&parent, &request).is_none());
    f.activities.cancel(&descendant).unwrap();
    assert_eq!(
        f.activities.get(&child.id),
        Err(iface_activity::ActivityError::Unknown)
    );
}

#[test]
fn evicted_code_reloads_through_open_edges_and_diagnostics() {
    let f = Fixture::new();
    let first = f.source(".entry e\n.exit next\ne:\nmov r8,40\nexit next").hash;
    let next = f.source(".entry e\ne:\nadd r8,2\nret").hash;
    f.stream.reclaim_code_cache();
    let flow = f.stream.create(first, &f.environment).unwrap();
    let activity = f.stream.start(&flow, &f.environment, &f.owner, None).unwrap();
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Waiting);
    f.stream.reclaim_code_cache();
    assert!(f.stream.describe(&activity).unwrap().contains("next"));
    f.stream.edit(&flow, Edit::Append { edge: Fixture::edge(first), fragment: next }).unwrap();
    f.stream.reclaim_code_cache();
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
    assert_eq!(f.stream.read_frame(&activity).unwrap().registers[0], 42);
}

#[test]
fn flow_versions_are_independent_and_deletion_removes_the_live_flow() {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new));
    let first = Fixture::open(store.clone(), Arc::new(Host::default()));
    let entry = first
        .source(".entry e\n.exit a\ne:\nmov r8,12\nexit a")
        .hash;
    let second = first
        .source(".entry f\n.exit b\nf:\nmov r9,30\nadd r8,r9\nexit b")
        .hash;
    let flow = first.stream.create(entry, &first.environment).unwrap();
    first
        .stream
        .edit(
            &flow,
            Edit::Append {
                edge: Fixture::edge(entry),
                fragment: second,
            },
        )
        .unwrap();
    let end = Edit::Disconnect {
        edge: Fixture::edge(second),
        end: true,
    };
    first.stream.edit(&flow, end.clone()).unwrap();
    let run = |f: &Fixture| {
        let activity = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&activity);
        assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
        assert_eq!(f.stream.read_frame(&activity).unwrap().registers[0], 42);
    };
    let published = first.objects.read(&flow, None).unwrap();
    let version = published.revision;
    let raw = iface_object::ObjectStore::read(&*store, &flow, Some(version.version)).unwrap();
    let blocks = store.reclaimable_blocks(&version).unwrap();
    assert_eq!(&raw.data.bytes[..5], b"FLT1\0");
    let base = iface_object::ContentHash(raw.data.bytes[5..37].try_into().unwrap());
    assert_eq!(blocks.len(), 2);
    assert!(blocks.contains(&base) && blocks.contains(&second));
    assert!(raw.data.bytes[37..].starts_with(b"FLD1"));
    let head = EdgeTable::decode(&published.data.bytes).unwrap();
    assert_eq!(head.target(Fixture::edge(second)).unwrap(), iface_stream::Target::End);
    let prior = first
        .objects
        .read(&flow, Some(version.version - 1))
        .unwrap();
    let prior = EdgeTable::decode(&prior.data.bytes).unwrap();
    assert_eq!(
        prior.target(Fixture::edge(second)).unwrap(),
        iface_stream::Target::Open
    );
    assert!(
        first
            .changes
            .1
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.kind == iface_object::ChangeKind::Updated && c.revision == version)
    );
    run(&first);
    let pinned = first.objects.retain_version(&version).unwrap();
    for i in 0..crate::flow::CHECKPOINT_INTERVAL * 2 {
        first.stream.edit(&flow, Edit::Disconnect {
            edge: Fixture::edge(second),
            end: i % 2 == 0,
        }).unwrap();
    }
    let newest = first.objects.read(&flow, None).unwrap();
    assert_eq!(EdgeTable::decode(&newest.data.bytes).unwrap().target(Fixture::edge(second)).unwrap(), iface_stream::Target::Open);
    let latest_blocks = store.reclaimable_blocks(&newest.revision).unwrap();
    // Rewrites of the same two exits remain inline in their own version.
    assert_eq!(latest_blocks, blocks);
    first.objects.delete(&flow).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(pinned.read().unwrap().data, published.data);
    assert_eq!(
        first.stream.edit(&flow, end),
        Err(iface_stream::StreamError::UnknownObject)
    );
}

#[test]
fn retained_flow_index_survives_leaf_splits_and_live_edits() {
    let store = Arc::new(MemoryStore::new(HostLock::new));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let hashes: Vec<_> = (0..24)
        .map(|i| f.source(&format!(".entry e\n.exit next\ne:\nmov r8,{i}\nexit next")).hash)
        .collect();
    let flow = f.stream.create(hashes[0], &f.environment).unwrap();
    for pair in hashes.windows(2) {
        f.stream.edit(&flow, Edit::Append {
            edge: Fixture::edge(pair[0]), fragment: pair[1],
        }).unwrap();
    }
    let before = f.objects.read(&flow, None).unwrap();
    let saved = f.objects.retain_version(&before.revision).unwrap();
    for &hash in hashes.iter().step_by(3) {
        f.stream.edit(&flow, Edit::Disconnect { edge: Fixture::edge(hash), end: true }).unwrap();
    }
    let after = f.objects.read(&flow, None).unwrap();
    let table = EdgeTable::decode(&after.data.bytes).unwrap();
    let prior = EdgeTable::decode(&before.data.bytes).unwrap();
    for (i, &hash) in hashes.iter().enumerate() {
        let old = hashes.get(i + 1).copied().map_or(iface_stream::Target::Open, iface_stream::Target::Fragment);
        assert_eq!(prior.target(Fixture::edge(hash)).unwrap(), old);
        let expected = if i % 3 == 0 { iface_stream::Target::End } else { old };
        assert_eq!(table.target(Fixture::edge(hash)).unwrap(), expected);
    }
    f.objects.delete(&flow).unwrap();
    use iface_object::ObjectStore;
    store.collect_reclaimable_blocks();
    assert_eq!(saved.read().unwrap().data, before.data);
}

#[test]
fn fill_and_dispatch_while_the_first_carrier_is_publishing_missing() {
    let f = Fixture::new();
    let entry = f
        .source(".entry e\n.exit end\ne:\nmov r11,1\nadd r8,r11\nmov r9,[data+0]\nexit end")
        .hash;
    let flow = f.stream.create(entry, &f.environment).unwrap();
    let edge = Fixture::edge(entry);
    f.tool(
        "stream.observe.region",
        vec![
            Value::Object(flow.clone()),
            Value::Object(id("point", 1)),
            Value::Bytes(entry.0.to_vec()),
            Value::U64(0),
            Value::Text("data".into()),
            Value::U64(0),
            Value::U64(8),
        ],
    )
    .unwrap();
    f.stream
        .edit(&flow, Edit::Disconnect { edge, end: true })
        .unwrap();
    let activity = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    let object = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: 42u64.to_le_bytes().to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = f.env.find(&f.environment, "data").unwrap();
    let gate = Arc::new(std::sync::Barrier::new(2));
    *f.event_entropy.pause.lock().unwrap() = Some(gate.clone());
    f.next(&activity);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| f.stream.drive(&activity));
        gate.wait(); // environment has registered the wait and is preparing its event ID
        let resumed = (|| {
            f.env
                .bind(
                    &f.environment,
                    slot,
                    BindingTarget::Region(Region {
                        object,
                        offset: 0,
                        length: 8,
                    }),
                )
                .unwrap();
            assert_eq!(f.activities.next(1).unwrap().id, activity);
            f.stream.drive(&activity)
        })();
        gate.wait();
        assert_eq!(first.join().unwrap().unwrap(), Progress::Waiting);
        assert_eq!(resumed.unwrap(), Progress::Ended);
    });
    assert_eq!(
        &f.stream.read_frame(&activity).unwrap().registers[..2],
        &[1, 42]
    );
    assert!(
        f.events
            .drain(&f.owner, Delivery::Inbox, 128)
            .iter()
            .any(|event| event.kind == "stream.observation"
                && event
                    .attributes
                    .iter()
                    .any(|a| a.value == Value::Bytes(42u64.to_le_bytes().to_vec())))
    );
}

#[test]
fn suspended_load_uses_the_first_fill_until_its_next_fragment() {
    let f = Fixture::interpreted();
    let entry = f.source(".entry e\n.exit next\ne:\nmov r8,[data+0]\nexit next").hash;
    let next = f.source(".entry e\ne:\nmov r9,[data+0]\nret").hash;
    let flow = f.stream.create(entry, &f.environment).unwrap();
    f.stream.edit(&flow, Edit::Append { edge: Fixture::edge(entry), fragment: next }).unwrap();
    let start = || f.stream.start(&flow, &f.environment, &f.owner, None).unwrap();
    let activity = start();
    let cancelled = start();
    for id in [&activity, &cancelled] {
        f.next(id);
        assert_eq!(f.stream.drive(id).unwrap(), Progress::Waiting);
    }
    f.activities.cancel(&cancelled).unwrap();
    let slot = f.env.find(&f.environment, "data").unwrap();
    for word in [41u64, 73] {
        let bytes = f.objects.create("bytes", ObjectData {
            bytes: word.to_le_bytes().to_vec(), references: vec![],
        }).unwrap();
        f.env.bind(&f.environment, slot, BindingTarget::Region(Region {
            object: bytes.id, offset: 0, length: 8,
        })).unwrap();
    }
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
    assert_eq!(&f.stream.read_frame(&activity).unwrap().registers[..2], &[41, 73]);
    assert_eq!(f.stream.active_run_count(), 0);
}

#[test]
fn submit_reports_token_end_of_line_and_statement_columns() {
    let f = Fixture::new();
    for (line, column, reason) in [
        ("    mov r8, 错字", 13, "错字"),
        ("    mov [结果+坏], r8", 13, "Offset"),
        ("    mov r8,", 12, "line ends"),
        ("    ret extra", 9, "Extra"),
    ] {
        let src = alloc::format!(".entry e\ne:\n{line}");
        let err = f
            .tool(
                "stream.submit",
                vec![Value::Object(f.environment.clone()), Value::Text(src)],
            )
            .unwrap_err();
        let iface_kernel::CallError::Failed(message) = err else {
            panic!("diagnostic")
        };
        assert!(
            message.contains(&alloc::format!("line 3, column {column}")) && message.contains(reason),
            "{message}"
        );
    }
    let error = verify(".entry e\ne:\n    mov r8,1", &[]).unwrap_err();
    assert_eq!((error.line, error.column), (3, 5));
}

#[test]
fn model_reference_examples_submit_and_run() {
    let f = Fixture::new();
    let [Value::Text(reference)] = &f.tool("stream.isa", vec![]).unwrap()[..] else {
        panic!("ISA text")
    };
    assert!(reference.len() <= 8192);
    let callee_env = f.env.create().unwrap();
    let mut lines = reference.lines();
    let mut fragments = Vec::new();
    while let Some(line) = lines.next() {
        if line != "```stream" {
            continue;
        }
        let text = lines
            .by_ref()
            .take_while(|l| *l != "```")
            .collect::<Vec<_>>()
            .join("\n");
        let env = if text.starts_with(".entry double\n") {
            &callee_env
        } else {
            &f.environment
        };
        let [Value::Bytes(bytes)] = &f
            .tool(
                "stream.submit",
                vec![Value::Object(env.clone()), Value::Text(text)],
            )
            .unwrap()[..]
        else {
            panic!("hash")
        };
        fragments.push(iface_object::ContentHash(
            bytes.as_slice().try_into().unwrap(),
        ));
    }
    let [add, count, region, decimal, caller, double] = fragments[..] else {
        panic!("unexpected model reference fragments")
    };
    let double_flow = f.stream.create(double, &callee_env).unwrap();
    let slot = f.env.find(&f.environment, "twice").unwrap();
    f.env
        .bind(
            &f.environment,
            slot,
            BindingTarget::Interface(Interface {
                implementor: Implementor::Stream {
                    flow: double_flow,
                    entry: double,
                    environment: callee_env,
                },
                signature: Signature::new(
                    vec![Parameter::new("n", ValueType::U64)],
                    vec![ValueType::U64],
                ),
            }),
        )
        .unwrap();
    for (name, bytes) in [
        ("result", vec![0; 16]),
        ("input", b"37".to_vec()),
        ("output", vec![0; 2]),
    ] {
        let length = bytes.len() as u64;
        let object = f
            .objects
            .create(
                "bytes",
                ObjectData {
                    bytes,
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        let slot = f.env.find(&f.environment, name).unwrap();
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Region(Region {
                    object,
                    offset: 0,
                    length,
                }),
            )
            .unwrap();
    }
    for (entry, register, expected) in [
        (add, 0, 42),
        (region, 2, 17),
        (count, 0, 3),
        (decimal, 0, 37),
        (caller, 2, 42),
    ] {
        let flow = f.stream.create(entry, &f.environment).unwrap();
        let activity = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        loop {
            f.next(&activity);
            match f.stream.drive(&activity).unwrap() {
                Progress::Yielded => {
                    let fabricated = iface_stream::Boundary {
                        activity: activity.clone(),
                        flow: flow.clone(),
                        edge: Fixture::edge(entry),
                        frame: NativeFrame::default().boundary(),
                    };
                    assert_eq!(
                        f.stream.advance_boundary(fabricated),
                        Err(iface_stream::StreamError::Running)
                    );
                    continue;
                }
                Progress::Waiting if entry != decimal => break,
                Progress::Ended if entry == decimal => break,
                other => panic!("unexpected example termination {other:?}"),
            }
        }
        let frame = f.stream.read_frame(&activity).unwrap();
        assert_eq!(frame.registers[register], expected);
        if entry == caller {
            assert_eq!(frame.registers[0], 21);
        }
    }
    let mut word = [0; 8];
    let slot = f.env.find(&f.environment, "result").unwrap();
    let output = f.env.find(&f.environment, "output").unwrap();
    let mut digits = [0; 2];
    f.env
        .read_region(&f.environment, output, 0, &mut digits)
        .unwrap();
    assert_eq!(&digits, b"37");
    f.env
        .read_region(&f.environment, slot, 8, &mut word)
        .unwrap();
    assert_eq!(u64::from_le_bytes(word), 17);
}

#[test]
fn subscribed_agent_extends_open_edge_and_repairs_the_faulting_instruction() {
    let f = Fixture::new();
    let entry = f.source(
        ".entry e\n.exit next\ne:\nmov r8,10\ncmp r8,r8\nje chosen\nexit next\nchosen:\nexit next",
    );
    let flow = f.stream.create(entry.hash, &f.environment).unwrap();
    let id = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Waiting);
    let edge = Fixture::edge(entry.hash);
    assert_eq!(
        f.activities.get(&id).unwrap().state,
        State::Waiting(WaitCondition::Code {
            flow: flow.clone(),
            edge
        })
    );
    let events = f.events.drain(&f.owner, Delivery::Inbox, 128);
    let miss: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "stream.code_missing")
        .collect();
    assert_eq!(miss.len(), 1);
    assert_eq!(miss[0].source, flow);
    check_summary(
        &f,
        &id,
        miss[0],
        &[
            "Line 9, exit next",
            "exit 0 (next)",
            "r8=10",
            "stream.submit(",
            "stream.edit(",
            "append",
        ],
    );
    assert_eq!(f.stream.boundary(&id).unwrap().frame.registers[0], 10);
    let next = f.source(".entry e\n.exit done\ne:\nmov r11,2\nadd r8,r11\ndiv r8,r9\nexit done");
    f.stream
        .edit(
            &flow,
            Edit::Append {
                edge,
                fragment: next.hash,
            },
        )
        .unwrap();
    f.stream
        .edit(
            &flow,
            Edit::Disconnect {
                edge: Fixture::edge(next.hash),
                end: true,
            },
        )
        .unwrap();
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Waiting);
    let activity = f.activities.get(&id).unwrap();
    assert_eq!(
        activity.state,
        State::Waiting(WaitCondition::StreamFault {
            activity: id.clone()
        })
    );
    assert!(
        matches!(activity.resume,ResumeState::Stream{fragment,instruction:2,..} if fragment==next.hash)
    );
    let faults: Vec<_> = f
        .events
        .drain(&f.owner, Delivery::Inbox, 128)
        .into_iter()
        .filter(|e| e.kind == "stream.fault")
        .collect();
    assert_eq!(faults.len(), 1);
    check_summary(
        &f,
        &id,
        &faults[0],
        &[
            "integer division by zero",
            "Instruction 2",
            "div r8,r9",
            "r8=12",
            "divisor r9",
            "stream.frame.write(",
            "stream.repair(",
        ],
    );
    let mut frame = f.stream.read_frame(&id).unwrap();
    assert_eq!(frame.registers[0], 12);
    frame.registers[1] = 3;
    f.stream.write_frame(&id, frame).unwrap();
    f.stream.repair(&id, None).unwrap();
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Ended);
    assert_eq!(f.stream.read_frame(&id).unwrap().registers[0], 4);
    assert_eq!(
        f.activities.get(&id).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
}

#[test]
fn creation_installs_a_single_missing_binding_handler_and_destruction_retires_it() {
    let f = Fixture::new();
    f.env.watch_deletions().unwrap();
    f.env.watch_deletions().unwrap();
    assert_eq!(
        f.events.subscriptions(&id("environment-events", 0)).len(),
        1
    );
    let creator = id("agent", 300);
    let env = f.env.create_for(&creator).unwrap();
    let subs = f.events.subscriptions(&creator);
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].delivery, Delivery::Wake);
    assert_eq!(subs[0].filter.scope, ObjectScope::Source(env.clone()));
    f.env.destroy(&env).unwrap();
    assert!(f.events.subscriptions(&creator).is_empty());
}

#[test]
fn replacement_at_a_fault_has_editable_exits_and_preserves_the_flow_entry() {
    let f = Fixture::new();
    let broken = f
        .source(".entry e\n.exit done\ne:\nmov r8,12\ndiv r8,r9\nexit done")
        .hash;
    let fixed = f
        .source(".entry e\n.exit done\ne:\nmov r9,3\ndiv r8,r9\nexit done")
        .hash;
    let flow = f.stream.create(broken, &f.environment).unwrap();
    let start = || {
        f.stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap()
    };
    let run = start();
    f.next(&run);
    assert_eq!(f.stream.drive(&run).unwrap(), Progress::Waiting);
    f.stream.repair(&run, Some(fixed)).unwrap();
    f.next(&run);
    assert_eq!(f.stream.drive(&run).unwrap(), Progress::Waiting);
    let edge = Fixture::edge(fixed);
    assert_eq!(f.stream.boundary(&run).unwrap().edge, edge);
    f.stream
        .edit(&flow, Edit::Disconnect { edge, end: true })
        .unwrap();
    f.next(&run);
    assert_eq!(f.stream.drive(&run).unwrap(), Progress::Ended);
    assert_eq!(f.stream.read_frame(&run).unwrap().registers[0], 4);
    let independent = start();
    f.next(&independent);
    assert_eq!(f.stream.drive(&independent).unwrap(), Progress::Waiting);
    assert!(matches!(f.activities.get(&independent).unwrap().resume,
        ResumeState::Stream{fragment,..} if fragment==broken));
}

#[test]
fn missing_interface_switches_environment_and_agent_reply_resumes_once() {
    let f = Fixture::new();
    let caller=f.source(".entry e\n.exit done\n.interface sum (u64) -> (u64)\n.interface ask (u64) -> (u64,i64)\ne:\nmov r11,7\nadd r8,r11\ncall sum (r8) -> (r9)\ncall ask (r9) -> (r10,r11)\nexit done");
    let flow = f.stream.create(caller.hash, &f.environment).unwrap();
    f.stream
        .edit(
            &flow,
            Edit::Disconnect {
                edge: Fixture::edge(caller.hash),
                end: true,
            },
        )
        .unwrap();
    let id = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Waiting);
    let suspended = f.activities.get(&id).unwrap();
    assert!(matches!(
        suspended.resume,
        ResumeState::Stream { instruction: 2, .. }
    ));
    let misses: Vec<_> = f
        .events
        .drain(&f.owner, Delivery::Inbox, 128)
        .into_iter()
        .filter(|e| e.kind == "environment.missing")
        .collect();
    assert_eq!(misses.len(), 1);
    check_summary(
        &f,
        &id,
        &misses[0],
        &[
            "Instruction 2",
            "call sum",
            "U64(7)",
            "returns",
            "u64",
            "r8=7",
            "stream.create(",
            "env.bind(",
        ],
    );
    let env = f.env.create().unwrap();
    let callee = f
        .stream
        .submit_scoped(&f.batch, ".entry e\ne:\nmov r11,5\nadd r8,r11\nret", &env)
        .unwrap();
    let inner = f.stream.create(callee.hash, &env).unwrap();
    let signature = Signature {
        parameters: vec![Parameter {
            name: "n".into(),
            kind: ValueType::U64,
        }],
        returns: vec![ValueType::U64],
    };
    let worker = super::runtime_tests::id("agent", 200);
    for (name, implementor) in [
        (
            "sum",
            Implementor::Stream {
                flow: inner,
                entry: callee.hash,
                environment: env,
            },
        ),
        ("ask", Implementor::Agent(worker.clone())),
    ] {
        let slot = f.env.find(&f.environment, name).unwrap();
        let mut signature = signature.clone();
        if name == "ask" {
            signature.returns.push(ValueType::I64);
        }
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Interface(Interface {
                    signature: signature.clone(),
                    implementor,
                }),
            )
            .unwrap();
    }
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Waiting);
    let State::Waiting(WaitCondition::InterfaceReply(request)) =
        f.activities.get(&id).unwrap().state
    else {
        panic!("missing request");
    };
    let events = f.events.drain(&f.owner, Delivery::Inbox, 128);
    let messages: Vec<_> = events
        .iter()
        .filter(|e| e.kind == iface_event::MESSAGE_KIND)
        .collect();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].related.contains(&worker));
    assert!(
        messages[0]
            .attributes
            .iter()
            .any(|a| a.name == "argument.0" && a.value == Value::U64(12))
    );
    assert!(
        f.stream
            .reply(&id, &request, &f.owner, &[Value::U64(15)])
            .is_err()
    );
    assert!(f.stream.reply(&id, &request, &worker, &[]).is_err());
    f.stream
        .invoke(
            &CallContext {
                agent: worker,
                activity: super::runtime_tests::id("activity", 0),
            },
            Call {
                name: "stream.reply.values".into(),
                arguments: vec![
                    Value::Object(id.clone()),
                    Value::Object(request),
                    Value::Text(r#"[{"U64":15},{"I64":-1}]"#.into()),
                ],
            },
        )
        .unwrap();
    f.next(&id);
    assert_eq!(f.stream.drive(&id).unwrap(), Progress::Ended);
    assert_eq!(
        f.stream.read_frame(&id).unwrap().registers,
        [7, 12, 15, u64::MAX, 0, 0, 0, 0]
    );
}

#[test]
fn memory_fault_summaries_identify_the_instruction_and_register_offset() {
    let f = Fixture::interpreted();
    let object = f
        .objects
        .create(
            "environment-region",
            ObjectData {
                bytes: vec![0; 16],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = f
        .env
        .declare(
            &f.environment,
            "buf",
            iface_environment::TargetKind::Region,
            None,
        )
        .unwrap();
    f.env
        .bind(
            &f.environment,
            slot,
            BindingTarget::Region(Region {
                object,
                offset: 0,
                length: 16,
            }),
        )
        .unwrap();
    for (offset, op, reason) in [
        (15, "mov r10,[buf+r8]", "out of bounds"),
        (1, "xadd [buf+r8],r9", "misaligned"),
    ] {
        let src = f.source(&alloc::format!(
            ".entry e\n.exit done\ne:\nmov r8,{offset}\n{op}\nexit done"
        ));
        let flow = f.stream.create(src.hash, &f.environment).unwrap();
        let a = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        f.next(&a);
        assert_eq!(f.stream.drive(&a).unwrap(), Progress::Waiting);
        let event = f
            .events
            .drain(&f.owner, Delivery::Inbox, 128)
            .into_iter()
            .find(|e| e.kind == "stream.fault")
            .unwrap();
        check_summary(
            &f,
            &a,
            &event,
            &[
                reason,
                "Instruction 1",
                op,
                "width 8",
                &alloc::format!("r8={offset}"),
                "stream.repair",
            ],
        );
    }
}

#[test]
fn suspended_caller_keeps_its_view_until_its_own_boundary() {
    parked_binding_case(ParkedTarget::Rebound);
}

#[test]
fn parked_fragment_roots_old_target_versions_without_freezing_live_reads() {
    parked_binding_case(ParkedTarget::Revised);
}

#[test]
fn parked_caller_stops_at_first_load_from_deleted_target() {
    parked_binding_case(ParkedTarget::Deleted);
}

enum ParkedTarget { Rebound, Revised, Deleted }

fn parked_binding_case(change: ParkedTarget) {
    let revise = matches!(change, ParkedTarget::Revised);
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    f.objects.register(Box::new(objects::StoredType::new("binding-data", store.clone()))).unwrap();
    f.env.watch_deletions().unwrap();
    let outer_env = &f.environment;
    let inner_env = f.env.create().unwrap();
    let callee = f.stream.submit_scoped(&f.batch, ".entry e\ne:\nmov r8,[gate+0]\nret", &inner_env).unwrap();
    let callee_flow = f.stream.create(callee.hash, &inner_env).unwrap();
    let entry = f.source(".entry e\n.interface wait () -> ()\n.exit next\ne:\nmov r9,[data+0]\ncall wait () -> ()\nmov r10,[data+0]\nexit next").hash;
    let next = f.source(".entry e\ne:\nmov r11,[data+0]\nret").hash;
    let flow = f.stream.create(entry, outer_env).unwrap();
    f.stream.edit(&flow, Edit::Append { edge: Fixture::edge(entry), fragment: next }).unwrap();
    let data = f.env.find(outer_env, "data").unwrap();
    let region = |n: u64| {
        let object = f.objects.create("binding-data", ObjectData {
            bytes: n.to_le_bytes().to_vec(), references: vec![],
        }).unwrap().id;
        BindingTarget::Region(Region { object, offset: 0, length: 8 })
    };
    let original = region(11);
    let BindingTarget::Region(r) = &original else { unreachable!() };
    let object = r.object.clone();
    let payload = |word: u64| ObjectData { bytes: word.to_le_bytes().to_vec(), references: vec![] };
    let (block, initial_pin) = store.put_reclaimable_block_pinned(b"private target of a parked fragment").unwrap();
    let version = store.write_with_reclaimable_blocks(&object, payload(11), &[block]).unwrap();
    drop(initial_pin);
    f.env.bind(outer_env, data, original).unwrap();
    let wait = f.env.find(outer_env, "wait").unwrap();
    f.env.bind(outer_env, wait, BindingTarget::Interface(Interface {
        signature: Signature::new(vec![], vec![]),
        implementor: Implementor::Stream { flow: callee_flow, entry: callee.hash, environment: inner_env.clone() },
    })).unwrap();
    f.env.boundary(outer_env).unwrap();
    let activity = f.stream.start(&flow, outer_env, &f.owner, None).unwrap();
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Waiting);
    let old = f.stream.suspended_binding(&activity);
    assert!(old.strong_count() >= 2); // Active caller and prepared-frame cache.
    f.env.bind(outer_env, data, region(22)).unwrap();
    assert_eq!(old.strong_count(), 1);
    if revise {
        store.write(&object, payload(12)).unwrap();
        store.write(&object, payload(13)).unwrap();
        store.collect_reclaimable_blocks();
        assert_eq!(store.read(&object, Some(version)).unwrap().data, payload(11));
        assert!(store.get_block(block).is_ok());
    }
    if matches!(change, ParkedTarget::Deleted) {
        f.objects.delete(&object).unwrap();
    }
    let mut live = [0; 8];
    f.env.read_region(outer_env, data, 0, &mut live).unwrap();
    assert_eq!(u64::from_le_bytes(live), 22);
    f.env.boundary(outer_env).unwrap();
    f.env.bind(&inner_env, f.env.find(&inner_env, "gate").unwrap(), region(1)).unwrap();
    f.next(&activity);
    if matches!(change, ParkedTarget::Deleted) {
        assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Waiting);
        let event = f.events.drain(&f.owner, Delivery::Inbox, 128).into_iter()
            .find(|event| event.kind == "stream.fault").unwrap();
        check_summary(&f, &activity, &event, &[&format!("target deleted: {object} at pc 2"), "r9=11"]);
        assert_eq!(f.stream.read_frame(&activity).unwrap().registers[2], 0);
        return;
    }
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
    assert_eq!(&f.stream.read_frame(&activity).unwrap().registers[1..4], &[11, if revise { 13 } else { 11 }, 22]);
    assert!(old.upgrade().is_none());
    if revise {
        store.collect_reclaimable_blocks();
        assert_eq!(store.read(&object, Some(version)), Err(ObjectError::NotFound));
        assert_eq!(store.get_block(block), Err(ObjectError::NotFound));
    }
}

#[test]
fn nested_region_miss_names_the_callee_flow_environment_and_frame() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let inner = f
        .stream
        .submit_scoped(&f.batch, ".entry c\nc:\nmov [out+r8],r8\nret", &env)
        .unwrap();
    let child = f.stream.create(inner.hash, &env).unwrap();
    let entry=f.source(".entry e\n.interface save (u64) -> ()\n.exit done\ne:\nmov r8,8\ncall save (r8) -> ()\nexit done");
    let slot = f.env.find(&f.environment, "save").unwrap();
    f.env
        .bind(
            &f.environment,
            slot,
            BindingTarget::Interface(Interface {
                signature: Signature::new(vec![Parameter::new("n", ValueType::U64)], vec![]),
                implementor: Implementor::Stream {
                    flow: child.clone(),
                    entry: inner.hash,
                    environment: env.clone(),
                },
            }),
        )
        .unwrap();
    let outer = f.stream.create(entry.hash, &f.environment).unwrap();
    let a = f
        .stream
        .start(&outer, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&a);
    assert_eq!(f.stream.drive(&a).unwrap(), Progress::Waiting);
    let event = f
        .events
        .drain(&f.owner, Delivery::Inbox, 128)
        .into_iter()
        .find(|e| e.kind == "environment.missing")
        .unwrap();
    assert_eq!(event.source, env);
    check_summary(
        &f,
        &a,
        &event,
        &[
            &alloc::format!("stream {child}"),
            "Instruction 0",
            "open region \"out\"",
            "write 8 bytes at offset 8",
            "[8, 16)",
            "r8=8",
            "env.bind(",
        ],
    );
}

#[test]
fn pinned_stores_mark_object_pages_across_a_boundary_and_exchange_of_the_address_register() {
    use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
    use iface_environment::{AtomicAdmission, AtomicRegionStep, EnvironmentError, WrittenPages};
    use iface_object::PAGE_SIZE;

    struct Pages(Vec<AtomicU64>);
    impl AtomicRegionStep for Pages {
        fn byte_len(&self, _: usize) -> usize { 8 * self.0.len() }
        fn with_words(&self, run: &mut dyn FnMut(&[&[AtomicU64]])) -> Result<(), EnvironmentError> {
            run(&[&self.0]);
            Ok(())
        }
        fn publish(&self, written: &[WrittenPages]) -> Result<(), EnvironmentError> {
            assert_eq!(written, &[WrittenPages::from([1, 2, 3])]);
            assert_eq!(self.0[3 * PAGE_SIZE / 8].load(SeqCst), 8192);
            Ok(())
        }
    }
    struct Pins(Arc<Pages>);
    impl RegionPins for Pins {
        fn begin_atomic_step(&self, _: &ObjectId, pins: &[PinRequest], _: Option<&ObjectId>)
            -> Result<AtomicAdmission, EnvironmentError> {
            assert_eq!(pins.len(), 1);
            Ok(AtomicAdmission::Granted(self.0.clone()))
        }
        fn with_fragment_pages(&self, _: &ObjectId, _: &[PinRequest], _: &mut FragmentAccess<'_>)
            -> Result<(), EnvironmentError> { unreachable!() }
    }
    let pins = Pins(Arc::new(Pages((0..4 * PAGE_SIZE / 8).map(|_| AtomicU64::new(0)).collect())));
    let mut binding = crate::tests::region("data", 1, (3 * PAGE_SIZE) as u64);
    if let BindingTarget::Region(region) = &mut binding.target {
        region.offset = PAGE_SIZE as u64;
    }
    let proof = Arc::new(
        verify(
            ".entry e\ne:\nmov [data+4092],r8\nmov r8,8192\nxchg [data+r8],r8\nret",
            core::slice::from_ref(&binding),
        )
        .unwrap(),
    );
    let frame = BindingFrame::new(&proof, vec![binding]).unwrap();
    let mut cursor = Cursor::new(proof.hash());
    let interpreter = crate::interpret::Interpreter::new(proof);
    let stop = frame
        .enter_for(
            &interpreter,
            None,
            Some(&interpreter),
            &id("environment", 1),
            &pins,
            None,
            &mut cursor,
            false,
            &mut None,
            |_| {},
        )
        .unwrap();
    assert!(matches!(stop, NativeStop::Return(_)));
    assert_eq!(cursor.frame.words[0], 0);
}

#[test]
fn a_call_continuation_pins_only_when_it_can_reach_memory() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use iface_environment::{Binding, EnvironmentError};
    struct Pins(AtomicUsize);
    impl RegionPins for Pins {
        fn with_fragment_pages(
            &self,
            _: &ObjectId,
            requests: &[PinRequest],
            run: &mut FragmentAccess<'_>,
        ) -> Result<(), EnvironmentError> {
            assert_eq!(requests.len(), 1);
            self.0.fetch_add(1, Ordering::Relaxed);
            run(&mut [&mut 42u64.to_le_bytes()], &mut [Default::default()], &|| {
                vec![iface_object::ObjectVersion { id: requests[0].object.clone(), version: 1 }]
            });
            Ok(())
        }
    }
    let bindings = vec![
        crate::tests::region("data", 1, 8),
        Binding {
            slot: 2,
            name: "f".into(),
            path: None,
            target: BindingTarget::Open(TargetKind::Interface),
        },
    ];
    let proof = Arc::new(verify(
        ".entry e\n.interface f () -> ()\ne:\ncall f () -> ()\nmov r8,[data+0]\ncall f () -> ()\nret", &bindings).unwrap());
    let frame = BindingFrame::new(&proof, bindings).unwrap();
    let mut cursor = Cursor::new(proof.hash());
    let program = crate::interpret::Interpreter::new(proof.clone());
    let pins = Pins(AtomicUsize::new(0));
    let env = id("environment", 1);
    for (stop, count) in [
        (NativeStop::Interface(0), 0),
        (NativeStop::Interface(2), 1),
        (NativeStop::Return(3), 1),
    ] {
        assert_eq!(
            frame
                .enter_for(&program, None, None, &env, &pins, None, &mut cursor, false, &mut None, |_| {})
                .unwrap(),
            stop
        );
        assert_eq!(pins.0.load(Ordering::Relaxed), count);
        cursor.stopped(&proof, &frame, stop).unwrap();
        if matches!(stop, NativeStop::Interface(_)) {
            cursor.reply(&proof, &[]).unwrap();
        }
    }
    assert_eq!(cursor.frame.words[0], 42);
}

pub(super) fn assert_submit_reuses_code_after_binding(source: &str) {
    let f = Fixture::new();
    let slot = f.env.declare(&f.environment, "data", TargetKind::Region, None).unwrap();
    use crate::SubmissionEvent;
    let submit = |text: &str| {
        let mut events = Vec::new();
        let fragment = f.stream.observe_submissions(&f.batch, &f.environment, &mut |e| events.push(e))
            .unwrap().submit(text).unwrap();
        (fragment, events)
    };
    let (open, first) = submit(source);
    assert!(matches!(first.as_slice(), [SubmissionEvent::Translation { elapsed_ns, batch_size: 1 }] if *elapsed_ns > 0));
    let bytes = f.objects.create("bytes", ObjectData {
        bytes: vec![0; 16],
        references: vec![],
    }).unwrap();
    f.env.bind(&f.environment, slot, BindingTarget::Region(Region {
        object: bytes.id,
        offset: 0,
        length: 16,
    })).unwrap();
    let (bound, cached) = submit(source);
    assert_eq!(bound.hash, open.hash);
    assert!(matches!(cached.as_slice(), [SubmissionEvent::CacheHit(hash)] if *hash == bound.hash));
    let changed = format!("{source}\n# changed");
    let (different, translated) = submit(&changed);
    assert_ne!(different.hash, open.hash);
    assert!(matches!(translated.as_slice(), [SubmissionEvent::Translation { elapsed_ns, batch_size: 1 }] if *elapsed_ns > 0));
}

#[test]
fn overlapping_views_share_one_pin_and_fill_keeps_the_other_bindings() {
    let text = ".entry e\ne:\nmov r8,[a+8]\nmov [b+r9],r8\nmov r10,[open+0]\nret";
    let a = crate::tests::region("a", 1, 24);
    let mut b = crate::tests::region("b", 2, 16);
    if let BindingTarget::Region(r) = &mut b.target {
        r.offset = 8;
    }
    let mut open = crate::tests::region("open", 3, 8);
    open.target = BindingTarget::Open(TargetKind::Region);
    let proof = verify(text, &[a.clone(), b.clone(), open.clone()]).unwrap();
    let frame = BindingFrame::new(&proof, vec![a, b, open]).unwrap();
    assert_eq!(frame.objects().len(), 1);
    assert!(frame.objects()[0].write);
    assert_eq!(
        frame.views(),
        [
            View::Region {
                buffer: 0,
                offset: 8,
                length: 8
            },
            View::Region {
                buffer: 0,
                offset: 8,
                length: 16
            },
            View::Open
        ]
    );
    let mut bound = crate::tests::region("open", 3, 4);
    if let BindingTarget::Region(r) = &mut bound.target {
        r.object.random = 2;
    }
    let filled = frame.fill(&proof, bound).unwrap();
    assert_eq!(filled.views()[2], View::Bounds);
    assert_eq!(filled.views()[..2], frame.views()[..2]);
}

#[test]
fn same_value_stores_through_aliases_publish_only_the_executed_object() {
    let f = Fixture::new();
    let bytes = || {
        f.objects
            .create(
                "bytes",
                ObjectData {
                    bytes: 5u64.to_le_bytes().to_vec(),
                    references: vec![],
                },
            )
            .unwrap()
    };
    let skipped = bytes();
    let written = bytes();
    for (name, revision) in [
        ("skipped", &skipped),
        ("first", &written),
        ("alias", &written),
    ] {
        let slot = f
            .env
            .declare(&f.environment, name, TargetKind::Region, None)
            .unwrap();
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Region(Region {
                    object: revision.id.clone(),
                    offset: 0,
                    length: 8,
                }),
            )
            .unwrap();
    }
    let entry = f.source(".entry e\n.exit next\ne:\njmp write\nmov [skipped+0],r8\nwrite:\nmov r8,[first+0]\nmov [alias+0],r8\nmov [first+0],r8\nexit next");
    let flow = f.stream.create(entry.hash, &f.environment).unwrap();
    let activity = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&activity);
    assert_eq!(
        f.stream.step(&activity).unwrap(),
        Progress::Boundary(Fixture::edge(entry.hash))
    );
    assert_eq!(f.objects.read(&skipped.id, None).unwrap().revision, skipped);
    let updated = f.objects.read(&written.id, None).unwrap();
    assert_eq!(updated.revision.version, written.version + 1);
    assert_eq!(updated.data.bytes, 5u64.to_le_bytes());
}

#[test]
fn trial_edits_appended_during_merge_survive_for_the_next_commit() {
    let f = Fixture::new();
    let entry = f.source(".entry e\n.exit next\ne:\nexit next").hash;
    let first = f.source(".entry a\na:\nret").hash;
    let second = f.source(".entry b\nb:\nmov r8,1\nret").hash;
    let flow = f.stream.create(entry, &f.environment).unwrap();
    let main = f.stream.start(&flow, &f.environment, &f.owner, None).unwrap();
    f.next(&main);
    let edge = Fixture::edge(entry);
    assert_eq!(f.stream.step(&main).unwrap(), Progress::Boundary(edge));
    let trial = f.stream.fork_trial(&main).unwrap();
    f.stream.edit(&trial.flow, Edit::Append { edge, fragment: first }).unwrap();

    f.stream.merge_with_intervening_edit(&trial, &flow, || {
        f.stream.edit(&trial.flow, Edit::Replace { edge, fragment: second }).unwrap();
    }).unwrap();
    let published = || {
        let record = f.objects.read(&flow, None).unwrap();
        let mut table = EdgeTable::decode(&record.data.bytes).unwrap();
        table.apply_boundary();
        table.target(edge).unwrap()
    };
    assert_eq!(published(), iface_stream::Target::Fragment(first));
    f.stream.commit_edits(&trial, &flow).unwrap();
    assert_eq!(published(), iface_stream::Target::Fragment(second));
}

#[test]
fn trial_native_writes_remain_private_and_discard_reopens_refs_in_shared_environments() {
    let f = Fixture::new();
    let backing = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: 5u64.to_le_bytes().to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = f
        .env
        .declare(&f.environment, "result", TargetKind::Region, None)
        .unwrap();
    f.env
        .bind(
            &f.environment,
            slot,
            BindingTarget::Region(Region {
                object: backing.clone(),
                offset: 0,
                length: 8,
            }),
        )
        .unwrap();
    let entry = f.source(".entry e\n.exit next\ne:\nmov r8,[result+0]\nexit next");
    let old = f.source(".entry old\n.exit done\nold:\nexit done");
    let new = f.source(".entry new\n.exit done\nnew:\nmov r9,9\nmov [result+0],r9\nexit done");
    let flow = f.stream.create(entry.hash, &f.environment).unwrap();
    let edge = Fixture::edge(entry.hash);
    f.stream
        .edit(
            &flow,
            Edit::Append {
                edge,
                fragment: old.hash,
            },
        )
        .unwrap();
    let main = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    f.next(&main);
    assert_eq!(f.stream.step(&main).unwrap(), Progress::Boundary(edge));
    let trial = f.stream.fork_trial(&main).unwrap();
    let other = f.env.fork(&trial.environment, ForkMode::Shared).unwrap();
    let restored = f
        .env
        .restore_version(&f.env.save(&trial.environment).unwrap())
        .unwrap();
    let BindingTarget::Region(private) = f.env.resolve(&trial.environment, slot).unwrap().target
    else {
        panic!("region");
    };
    assert!(
        f.objects
            .read(&trial.environment, None)
            .unwrap()
            .data
            .references
            .iter()
            .any(|r| r.target == private.object && r.kind == ReferenceKind::Strong)
    );
    assert!(
        f.objects
            .read(&restored, None)
            .unwrap()
            .data
            .references
            .iter()
            .all(|r| r.kind == ReferenceKind::Ordinary)
    );
    f.stream
        .edit(
            &trial.flow,
            Edit::Replace {
                edge,
                fragment: new.hash,
            },
        )
        .unwrap();
    f.stream
        .edit(
            &trial.flow,
            Edit::Disconnect {
                edge: Fixture::edge(new.hash),
                end: true,
            },
        )
        .unwrap();
    f.next(&trial.activity);
    assert_eq!(f.stream.drive(&trial.activity).unwrap(), Progress::Ended);
    let read = |env: &ObjectId| {
        let mut b = [0; 8];
        f.env.read_region(env, slot, 0, &mut b).unwrap();
        u64::from_le_bytes(b)
    };
    assert_eq!(
        (read(&f.environment), read(&other), read(&restored)),
        (5, 9, 9)
    );
    assert_eq!(
        f.stream.target(&flow, edge).unwrap(),
        iface_stream::Target::Fragment(old.hash)
    );
    f.stream.reclaim_code_cache();
    f.stream.commit_edits(&trial, &flow).unwrap();
    f.stream.commit_edits(&trial, &flow).unwrap();
    assert_eq!(read(&f.environment), 5);
    f.stream.discard_trial(trial).unwrap();
    assert_eq!(
        f.objects.read(&private.object, None),
        Err(ObjectError::NotFound)
    );
    for env in [other, restored] {
        assert_eq!(
            f.env.resolve(&env, slot).unwrap().target,
            BindingTarget::Open(TargetKind::Region)
        );
    }
    assert_eq!(f.stream.drive(&main).unwrap(), Progress::Ended);
    assert_eq!(read(&f.environment), 9);
}

#[test]
fn ordered_object_leases_follow_caller_indices_and_explicitly_retained_data_survives_discard() {
    let f = Fixture::new();
    let mut requests = Vec::new();
    for (name, n) in [("one", 1), ("two", 2)] {
        let object = f
            .objects
            .create(
                "bytes",
                ObjectData {
                    bytes: vec![n],
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        let slot = f
            .env
            .declare(&f.environment, name, TargetKind::Region, None)
            .unwrap();
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Region(Region {
                    object: object.clone(),
                    offset: 0,
                    length: 1,
                }),
            )
            .unwrap();
        requests.insert(
            0,
            PinRequest {
                object,
                write: true,
            },
        );
    }
    f.env
        .with_fragment_pages(&f.environment, &requests, &mut |bufs, written, _| {
            assert_eq!((bufs[0][0], bufs[1][0]), (2, 1));
            bufs[0][0] = 22;
            bufs[1][0] = 11;
            written[0].insert(0);
            written[1].insert(0);
        })
        .unwrap();
    assert!(
        f.env
            .with_fragment_pages(
                &f.environment,
                &[requests[0].clone(), requests[0].clone()],
                &mut |_, _, _| panic!("invalid request entered")
            )
            .is_err()
    );
    let trial = f
        .env
        .fork(&f.environment, ForkMode::TrialCopyOnWrite)
        .unwrap();
    let slot = f.env.find(&trial, "one").unwrap();
    f.env.write_region(&trial, slot, 0, &[33]).unwrap();
    let BindingTarget::Region(r) = f.env.resolve(&trial, slot).unwrap().target else {
        panic!("region");
    };
    f.env.retain_region(&trial, &r.object).unwrap();
    f.env.save(&trial).unwrap();
    f.env.destroy(&trial).unwrap();
    assert_eq!(f.objects.read(&r.object, None).unwrap().data.bytes, [33]);
    assert_eq!(
        f.objects
            .read(&requests[1].object, None)
            .unwrap()
            .data
            .bytes,
        [11]
    );
}

#[test]
fn preemption_publishes_only_the_complete_step_and_retries_a_competing_write() {
    use iface_object::ObjectStore;

    for (words, competing) in [(2usize, false), (6, false), (3, true)] {
        let store = Arc::new(MemoryStore::new(HostLock::new));
        let f = Fixture::open(store.clone(), Arc::new(Host::default()));
        let original: Vec<_> = (0..words as u64).map(|i| 10 + i).collect();
        let encode = |words: &[u64]| {
            words
                .iter()
                .flat_map(|n| n.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let bytes = encode(&original);
        let region = f
            .objects
            .create(
                "environment-region",
                ObjectData {
                    bytes: bytes.clone(),
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        let slot = f
            .env
            .declare(&f.environment, "values", TargetKind::Region, None)
            .unwrap();
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Region(Region {
                    object: region.clone(),
                    offset: 0,
                    length: bytes.len() as u64,
                }),
            )
            .unwrap();
        for value in [8u64, 9, 10] {
            f.env
                .write_region(&f.environment, slot, 0, &value.to_le_bytes())
                .unwrap();
        }
        assert_eq!(store.latest_version(&region).unwrap(), 4);
        f.env.save(&f.environment).unwrap();
        let fragment = f.source(&format!(
            ".entry step\nstep:\nmov r10,0\nloop:\nmov r8,[values+r10]\nmov r9,1\nadd r8,r9\nmov [values+r10],r8\nmov r9,8\nadd r10,r9\nmov r9,{}\ncmp r10,r9\njb loop\nret",
            bytes.len()
        ));
        let flow = f.stream.create(fragment.hash, &f.environment).unwrap();
        let activity = f
            .stream
            .start(&flow, &f.environment, &f.owner, None)
            .unwrap();
        let mut published = original.clone();
        let mut version = 4u64;
        let mut checkpoints = 0usize;
        loop {
            f.next(&activity);
            match f.stream.drive(&activity).unwrap() {
                Progress::Yielded => {
                    checkpoints += 1;
                    // A separate reader acquires the binding while the writer is off CPU.
                    let mut seen = vec![0u8; bytes.len()];
                    f.env
                        .read_region(&f.environment, slot, 0, &mut seen)
                        .unwrap();
                    assert_eq!(seen, encode(&published));
                    assert_eq!(store.latest_version(&region).unwrap(), version);
                    if competing && checkpoints == 1 {
                        published[0] = 77;
                        f.env
                            .write_region(&f.environment, slot, 0, &77u64.to_le_bytes())
                            .unwrap();
                        version += 1;
                    }
                }
                Progress::Ended => {
                    assert_eq!(checkpoints, words - 1 + usize::from(competing));
                    published.iter_mut().for_each(|word| *word += 1);
                    version += 1;
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(store.latest_version(&region).unwrap(), version);
        assert_eq!(
            store.read(&region, None).unwrap().data.bytes,
            encode(&published)
        );
    }
}

#[test]
fn timer_checkpoints_keep_all_written_pages_of_a_grouped_transaction() {
    use iface_object::{ObjectStore, PAGE_SIZE};

    let store = Arc::new(MemoryStore::new(HostLock::new));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let length = 2 * PAGE_SIZE + 8;
    let mut objects = ["left", "right"].map(|_| {
        f.objects
            .create(
                "environment-region",
                ObjectData {
                    bytes: vec![0; length],
                    references: vec![],
                },
            )
            .unwrap()
            .id
    });
    // Request the objects in the opposite order from the provider's pin order.
    objects.sort_unstable_by(|a, b| b.cmp(a));
    for (name, object) in ["left", "right"].into_iter().zip(&objects) {
        let slot = f
            .env
            .declare(&f.environment, name, TargetKind::Region, None)
            .unwrap();
        f.env
            .bind(
                &f.environment,
                slot,
                BindingTarget::Region(Region {
                    object: object.clone(),
                    offset: 0,
                    length: length as u64,
                }),
            )
            .unwrap();
    }
    let fragment = f.source(&format!(
        ".entry step\nstep:\nmov r10,0\nloop:\nmov r8,7\nmov [left+r10],r8\nmov r8,13\nmov [right+r10],r8\nmov r9,{PAGE_SIZE}\nadd r10,r9\nmov r9,{length}\ncmp r10,r9\njb loop\nret"
    ));
    let flow = f.stream.create(fragment.hash, &f.environment).unwrap();
    let activity = f
        .stream
        .start(&flow, &f.environment, &f.owner, None)
        .unwrap();
    for expected in [Progress::Yielded, Progress::Yielded, Progress::Ended] {
        f.next(&activity);
        assert_eq!(f.stream.drive(&activity).unwrap(), expected);
        for (object, word) in objects.iter().zip([7u64, 13]) {
            let mut bytes = vec![0; length];
            let mut version = 1;
            if expected == Progress::Ended {
                version += 1;
                for page in bytes.chunks_mut(PAGE_SIZE) {
                    page[..8].copy_from_slice(&word.to_le_bytes());
                }
            }
            assert_eq!(store.latest_version(object).unwrap(), version);
            assert_eq!(store.read(object, None).unwrap().data.bytes, bytes);
        }
    }
}

#[test]
fn deleted_checkpoint_target_discards_only_its_dirty_pages() {
    deletion_during_yield(false);
}

#[test]
fn admitted_atomic_target_survives_deletion_until_publication() {
    deletion_during_yield(true);
}

fn deletion_during_yield(atomic: bool) {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new));
    let f = Fixture::open_with_execution(store.clone(), Arc::new(Host::default()), !atomic);
    let mut targets = Vec::new();
    for name in ["left", "right"] {
        let object = f.objects.create("environment-region", ObjectData {
            bytes: vec![0; 8], references: vec![],
        }).unwrap().id;
        let slot = f.env.declare(&f.environment, name, TargetKind::Region, None).unwrap();
        f.env.bind(&f.environment, slot, BindingTarget::Region(Region {
            object: object.clone(), offset: 0, length: 8,
        })).unwrap();
        targets.push(object);
    }
    // The ordinary path has to re-admit after the yield. The shared path
    // continues reading the original admitted words on its second iteration.
    let body = if atomic {
        ".entry e\ne:\nmov r8,7\nxchg [left+0],r8\nmov r9,0\nloop:\nmov r11,[left+0]\nmov [right+0],r11\nadd r9,1\ncmp r9,2\njb loop\nret"
    } else {
        ".entry e\ne:\nmov r8,7\nmov [left+0],r8\nmov [right+0],r8\nmov r9,0\nloop:\nadd r9,1\ncmp r9,2\njb loop\nret"
    };
    let fragment = f.source(body);
    let flow = f.stream.create(fragment.hash, &f.environment).unwrap();
    let activity = f.stream.start(&flow, &f.environment, &f.owner, None).unwrap();
    f.next(&activity);
    if atomic {
        crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(1, core::sync::atomic::Ordering::SeqCst));
    }
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Yielded);
    if atomic {
        crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(0, core::sync::atomic::Ordering::SeqCst));
    }
    if atomic {
        // This manager interlocks deletion with shared admissions. Remove the
        // stored head directly to exercise a provider which permits deletion.
        assert_eq!(f.objects.delete(&targets[0]), Err(ObjectError::Conflict));
        store.delete(&targets[0]).unwrap();
    } else {
        f.objects.delete(&targets[0]).unwrap();
    }
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
    assert_eq!(f.objects.read(&targets[0], None), Err(ObjectError::NotFound));
    assert_eq!(f.objects.read(&targets[1], None).unwrap().data.bytes, 7u64.to_le_bytes());
    let events = f.events.drain(&f.owner, Delivery::Inbox, 128);
    let discards: Vec<_> = events.iter().filter(|e| e.kind == "stream.deleted_write_discarded").collect();
    assert_eq!(discards.len(), 1);
    assert_eq!(discards[0].content, Value::U64(1));
    assert!(discards[0].attributes.iter().any(|a| a.name == "target" && a.value == Value::Object(targets[0].clone())));
}

#[test]
fn prepared_word_call_preserves_register_order_and_errors() {
    struct Words;
    impl KernelInterface for Words {
        fn invoke(
            &self,
            _: &CallContext,
            _: Call,
        ) -> Result<iface_kernel::CallOutcome, iface_kernel::CallError> {
            panic!("prepared handler was not used")
        }
    }
    impl iface_environment::WordBuiltin for Words {
        fn invoke_words(
            &self,
            agent: &ObjectId,
            activity: &ObjectId,
            arguments: &[u64],
            results: &mut [u64],
        ) -> Result<(), iface_kernel::CallError> {
            assert_eq!(agent.kind, "agent");
            assert_eq!(activity.kind, "activity");
            let ([a, b], [x, y]) = (arguments, results) else {
                return Err(iface_kernel::CallError::InvalidArguments);
            };
            *x = *b;
            if *a == 0 {
                return Err(iface_kernel::CallError::InvalidArguments);
            }
            *y = *a;
            Ok(())
        }
    }

    let f = Fixture::new();
    let env = f.env.as_ref();
    let activity = id("activity", 71);
    let text = ".entry e\n.interface swap (i64,u64) -> (u64,i64)\ne:\ncall swap (r10,r8) -> (r10,r11)\nret";
    let signature = Signature::new(
        vec![
            Parameter::new("signed", ValueType::I64),
            Parameter::new("right", ValueType::U64),
        ],
        vec![ValueType::U64, ValueType::I64],
    );
    f.env
        .builtins()
        .register_word_call("host.swap", signature.clone(), Arc::new(Words))
        .unwrap();
    let slot = env
        .declare(&f.environment, "swap", TargetKind::Interface, None)
        .unwrap();
    let interface = Interface {
        signature,
        implementor: Implementor::Kernel { name: "host.swap".into() },
    };
    let mut mismatched = interface.clone();
    mismatched.signature.returns.reverse();
    assert!(env.prepare_builtin(&mismatched).unwrap().words.is_none());
    env.bind(&f.environment, slot, BindingTarget::Interface(interface))
        .unwrap();
    env.boundary(&f.environment).unwrap();
    f.source(text);
    let proof = crate::verify_in_environment(text, &f.environment, env).unwrap();
    let frame = BindingFrame::load(&proof, env, &f.environment).unwrap();
    let mut cursor = Cursor::new(proof.hash());

    let caller = CallContext {
        agent: f.owner.clone(),
        activity,
    };
    cursor.frame.words = [19, 3, u64::MAX, 17, 7, 8, 9, 10];
    assert!(matches!(
        frame
            .call_builtin(&proof, 0, &mut cursor, &caller, || panic!("unexpected clock"))
            .unwrap(),
        crate::execution::BuiltinStop::Complete
    ));
    assert_eq!(cursor.frame.words, [19, 3, 19, u64::MAX, 7, 8, 9, 10]);
    assert_eq!(cursor.pc, 1);
    let original = [2, 3, 0, 4, 7, 8, 9, 10];
    cursor.frame.words = original;
    assert!(
        frame
            .call_builtin(&proof, 0, &mut cursor, &caller, || 0)
            .is_err()
    );
    assert_eq!(cursor.frame.words, original);
    assert_eq!(cursor.pc, 0);
}

#[test]
fn owned_builtin_calls_check_results_and_preserve_pending_requests() {
    use crate::execution::BuiltinStop;
    use iface_kernel::{CallError, CallOutcome};

    struct Handler;
    impl KernelInterface for Handler {
        fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
            assert_eq!(caller.agent.kind, "agent");
            assert_eq!(caller.activity.kind, "activity");
            match (call.name.as_str(), call.arguments.as_slice()) {
                ("host.ping", []) | ("host.put", [Value::I64(-9)]) => {
                    Ok(CallOutcome::Returned(vec![]))
                }
                ("host.put", [Value::I64(42)]) => Ok(CallOutcome::Pending(id("request", 8))),
                ("host.put", [Value::I64(43)]) => Ok(CallOutcome::Returned(vec![Value::U64(1)])),
                _ => Err(CallError::InvalidArguments),
            }
        }
    }

    let f = Fixture::new();
    let env = f.env.as_ref();
    for (local, name, args) in [
        ("ping", "host.ping", vec![]),
        (
            "put",
            "host.put",
            vec![Parameter::new("value", ValueType::I64)],
        ),
    ] {
        let signature = Signature::new(args, vec![]);
        f.env
            .builtins()
            .register_call(name, signature.clone(), Arc::new(Handler))
            .unwrap();
        let slot = env
            .declare(&f.environment, local, TargetKind::Interface, None)
            .unwrap();
        env.bind(
            &f.environment,
            slot,
            BindingTarget::Interface(Interface {
                signature,
                implementor: Implementor::Kernel { name: name.into() },
            }),
        )
        .unwrap();
    }
    env.boundary(&f.environment).unwrap();
    let source = ".entry e\n.interface ping () -> ()\n.interface put (i64) -> ()\ne:\ncall ping () -> ()\ncall put (r8) -> ()\nret";
    f.source(source);
    let proof = crate::verify_in_environment(source, &f.environment, env).unwrap();
    let frame = BindingFrame::load(&proof, env, &f.environment).unwrap();
    let mut cursor = Cursor::new(proof.hash());
    let caller = CallContext {
        agent: f.owner.clone(),
        activity: id("activity", 9),
    };

    cursor.frame.words[0] = (-9i64) as u64;
    for pc in [0, 1] {
        assert!(matches!(
            frame.call_builtin(&proof, pc, &mut cursor, &caller, || 63).unwrap(),
            BuiltinStop::Complete
        ));
        assert_eq!(cursor.pc, pc + 1);
    }
    cursor.frame.words[0] = 42;
    assert!(
        matches!(frame.call_builtin(&proof, 1, &mut cursor, &caller, || 63).unwrap(),
                     BuiltinStop::Pending(request, 63) if request == id("request", 8))
    );
    assert_eq!(cursor.pc, 1);
    cursor.frame.words[0] = 43;
    assert!(
        frame
            .call_builtin(&proof, 1, &mut cursor, &caller, || 63)
            .is_err()
    );
    assert_eq!((cursor.pc, cursor.frame.words[0]), (1, 43));
}

#[test]
fn atomic_writes_survive_preemption_fault_and_publication_retry() {
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(1, SeqCst));
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    use iface_environment::{AtomicAdmission, AtomicRegionStep, EnvironmentError, WrittenPages};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Shared {
        word: AtomicU64,
        retry: AtomicBool,
        versions: Mutex<Vec<u64>>,
    }
    impl AtomicRegionStep for Shared {
        fn byte_len(&self, _: usize) -> usize { 8 }
        fn with_words(&self, run: &mut dyn FnMut(&[&[AtomicU64]])) -> Result<(), EnvironmentError> {
            run(&[core::slice::from_ref(&self.word)]);
            Ok(())
        }
        fn publish(&self, written: &[WrittenPages]) -> Result<(), EnvironmentError> {
            assert_eq!(written, &[WrittenPages::from([0])]);
            if self.retry.swap(false, SeqCst) {
                return Err(EnvironmentError::Busy);
            }
            self.versions.lock().unwrap().push(self.word.load(SeqCst));
            Ok(())
        }
    }
    struct Pins(Arc<Shared>);
    impl RegionPins for Pins {
        fn begin_atomic_step(&self, _: &ObjectId, _: &[PinRequest], _: Option<&ObjectId>)
            -> Result<AtomicAdmission, EnvironmentError> {
            Ok(AtomicAdmission::Granted(self.0.clone()))
        }
        fn with_fragment_pages(&self, _: &ObjectId, _: &[PinRequest], _: &mut FragmentAccess<'_>)
            -> Result<(), EnvironmentError> {
            unreachable!()
        }
    }
    let shared = Arc::new(Shared::default());
    let pins = Pins(shared.clone());
    let env = id("environment", 1);
    let binding = crate::tests::region("data", 1, 8);
    let proof = Arc::new(verify(
        ".entry e\ne:\nmov r9,1\nxadd [data+0],r9\nadd r10,1\ncmp r10,2\njb e\nmov r12,0\ndiv r10,r12\nret",
        core::slice::from_ref(&binding),
    ).unwrap());
    let frame = BindingFrame::new(&proof, vec![binding]).unwrap();
    let executor = crate::interpret::Interpreter::new(proof.clone());
    let run = |cursor: &mut Cursor| frame.enter_for(&executor, None, None, &env, &pins, None, cursor, false, &mut None, |_| {});
    let mut a = Cursor::new(proof.hash());
    let mut b = a.clone();
    assert_eq!(run(&mut a), Ok(NativeStop::Yield(0)));
    assert_eq!(run(&mut b), Ok(NativeStop::Yield(0)));
    assert_eq!((shared.word.load(SeqCst), b.frame.words[1]), (2, 1));
    assert!(shared.versions.lock().unwrap().is_empty());
    shared.retry.store(true, SeqCst);
    assert!(run(&mut a).is_err());
    assert_eq!(shared.word.load(SeqCst), 3);
    assert_eq!(run(&mut a), Ok(NativeStop::DivideByZero(6)));
    assert_eq!(run(&mut b), Ok(NativeStop::DivideByZero(6)));
    assert_eq!(&*shared.versions.lock().unwrap(), &[3, 4]);
    // A mixed fragment's ordinary byte remains private over the backwards
    // branch. Its aligned atomic word is already visible to a peer.
    let binding = crate::tests::region("data", 1, 8);
    let mixed = Arc::new(verify(
        ".entry e\ne:\nmov r9,1\nxadd [data+0],r9\nmov r11,17\nmovb [data+2],r11\nadd r10,1\ncmp r10,2\njb e\nret",
        core::slice::from_ref(&binding),
    ).unwrap());
    let bindings = BindingFrame::new(&mixed, vec![binding]).unwrap();
    let mut cursor = Cursor::new(mixed.hash());
    let interpreter = crate::interpret::Interpreter::new(mixed);
    let run_mixed = |c: &mut Cursor| bindings.enter_for(
        &interpreter, None, Some(&interpreter), &env, &pins, None, c, false, &mut None, |_| {}
    );
    assert_eq!(run_mixed(&mut cursor), Ok(NativeStop::Yield(0)));
    assert_eq!(shared.word.load(SeqCst), 5);
    assert!(matches!(run_mixed(&mut cursor), Ok(NativeStop::Return(_))));
    assert_eq!(shared.word.load(SeqCst), (17 << 16) + 6);
    let mut cancelled = Cursor::new(cursor.fragment);
    assert_eq!(run_mixed(&mut cancelled), Ok(NativeStop::Yield(0)));
    shared.retry.store(true, SeqCst);
    let publication = cancelled.retired_publication().unwrap();
    assert!(publication.publish().is_err());
    publication.publish().unwrap();
    assert!(cancelled.retired_publication().is_none());
    assert_eq!(&*shared.versions.lock().unwrap(), &[3, 4, (17 << 16) + 6, (17 << 16) + 7]);
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(0, SeqCst));

}

#[test]
fn atomic_operations_reject_a_buffer_only_provider_before_execution() {
    use iface_environment::EnvironmentError;
    struct Buffers;
    impl RegionPins for Buffers {
        fn with_fragment_pages(&self, _: &ObjectId, _: &[PinRequest], _: &mut FragmentAccess<'_>)
            -> Result<(), EnvironmentError> {
            panic!("atomic instructions must not enter the buffer transaction")
        }
    }
    let pins = Buffers;
    for (source, mixed) in [
        (".entry e\ne:\nmov r9,1\nxadd [data+0],r9\nret", false),
        (".entry e\ne:\nmov r9,1\nmovb [data+0],r9\nxadd [data+0],r9\nret", true),
    ] {
        let binding = crate::tests::region("data", 1, 8);
        let proof = Arc::new(verify(source, core::slice::from_ref(&binding)).unwrap());
        let bindings = BindingFrame::new(&proof, vec![binding]).unwrap();
        let mut cursor = Cursor::new(proof.hash());
        let interpreter = crate::interpret::Interpreter::new(proof);
        let stop = bindings.enter_for(&interpreter, None, mixed.then_some(&interpreter),
            &id("environment", 1), &pins, None, &mut cursor, false, &mut None, |_| {});
        assert!(matches!(stop, Err(iface_stream::StreamError::Fault(reason))
            if reason.contains("provider does not support shared atomic access")));
        assert_eq!(cursor.frame.words, [0; 8]);
    }
}

const MIXED_LOOP: &str = ".entry e\ne:\nmov r9,1\nxadd [data+0],r9\nmov r11,17\nmovb [data+8],r11\nadd r10,1\ncmp r10,2\njb e\nret";

fn mixed_flow(f: &Fixture) -> (iface_object::ObjectVersion, ObjectId) {
    let region = f.objects.create("environment-region", ObjectData {
        bytes: vec![0; 16], references: vec![],
    }).unwrap();
    let slot = f.env.declare(&f.environment, "data", TargetKind::Region, None).unwrap();
    f.env.bind(&f.environment, slot, BindingTarget::Region(Region {
        object: region.id.clone(), offset: 0, length: 16,
    })).unwrap();
    let hash = f.source(MIXED_LOOP).hash;
    (region, f.stream.create(hash, &f.environment).unwrap())
}

#[test]
fn mixed_execution_counts_the_interpreter_and_polls_only_taken_backedges() {
    use core::sync::atomic::Ordering::SeqCst;
    let f = Fixture::interpreted();
    let (region, flow) = mixed_flow(&f);
    let counts = || {
        let (native, interpreted, _) = f.stream.execution_counts();
        (native, interpreted)
    };
    let start = |flow| {
        let activity = f.stream.start(flow, &f.environment, &f.owner, None).unwrap();
        f.next(&activity);
        activity
    };
    let uninterrupted = start(&flow);
    assert_eq!(f.stream.drive(&uninterrupted).unwrap(), Progress::Ended);
    assert_eq!(counts(), (0, 1));
    let activity = start(&flow);
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(1, SeqCst));
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Yielded);
    assert_eq!(counts(), (0, 2));
    let mut bytes = [0; 8];
    assert!(f.objects.read_active_region(&region.id, 0, &mut bytes).unwrap());
    assert_eq!(u64::from_le_bytes(bytes), 3);
    f.next(&activity);
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Ended);
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(0, SeqCst));
    let final_frame = f.stream.read_frame(&activity).unwrap();
    assert_eq!((final_frame.registers[1], final_frame.registers[2]), (3, 2));
    let pure = f.stream.create(f.source(".entry e\ne:\nret").hash, &f.environment).unwrap();
    assert_eq!(f.stream.drive(&start(&pure)).unwrap(), Progress::Ended);
    assert_eq!(counts(), (0, 4));
}

#[test]
fn last_cancelled_stream_publishes_and_wakes_its_exclusive_waiter() {
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
    use iface_environment::{AtomicAdmission, AtomicRegionStep, EnvironmentError, WrittenPages};
    use std::{sync::mpsc, time::Duration};

    struct Step(Arc<dyn AtomicRegionStep>, Arc<AtomicUsize>);
    impl AtomicRegionStep for Step {
        fn byte_len(&self, index: usize) -> usize { self.0.byte_len(index) }
        fn with_words(&self, run: &mut dyn FnMut(&[&[AtomicU64]])) -> Result<(), EnvironmentError> {
            self.0.with_words(run)
        }
        fn publish(&self, pages: &[WrittenPages]) -> Result<(), EnvironmentError> {
            assert_eq!(pages, &[WrittenPages::from([0])]);
            if self.1.fetch_add(1, SeqCst) < 2 { return Err(EnvironmentError::Busy); }
            self.0.publish(pages)
        }
    }
    struct Pins(Arc<dyn RegionPins>, Arc<AtomicUsize>);
    impl RegionPins for Pins {
        fn begin_atomic_step(&self, env: &ObjectId, pins: &[PinRequest], holder: Option<&ObjectId>)
            -> Result<AtomicAdmission, EnvironmentError> {
            Ok(match self.0.begin_atomic_step(env, pins, holder)? {
                AtomicAdmission::Granted(step) => AtomicAdmission::Granted(Arc::new(Step(step, self.1.clone()))),
                other => other,
            })
        }
        fn with_fragment_pages(&self, env: &ObjectId, pins: &[PinRequest], run: &mut FragmentAccess<'_>)
            -> Result<(), EnvironmentError> { self.0.with_fragment_pages(env, pins, run) }
    }

    let attempts = Arc::new(AtomicUsize::new(0));
    let f = Fixture::open_with_pins(
        Arc::new(objstore::MemoryStore::new(HostLock::new)),
        Arc::new(Host::default()), false, |pins| Arc::new(Pins(pins, attempts.clone())));
    let (region, flow) = mixed_flow(&f);
    let activity = f.stream.start(&flow, &f.environment, &f.owner, None).unwrap();
    f.next(&activity);
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(1, SeqCst));
    assert_eq!(f.stream.drive(&activity).unwrap(), Progress::Yielded);
    crate::interpret::HOST_CHECKPOINT.with(|flag| flag.store(0, SeqCst));
    let writer = id("activity", 500);
    let mut pin = iface_object::BytePin { source: region.clone(), target: region, write: true };
    assert!(matches!(f.objects.clone().borrow_pages_for(&pin, &writer), Err(ObjectError::Conflict)));
    let (wake, waiter) = mpsc::channel();
    f.objects.wait_for_pages(&pin, &writer, Arc::new(move || { wake.send(()).unwrap(); })).unwrap();
    assert!(matches!(waiter.try_recv(), Err(mpsc::TryRecvError::Empty)));
    f.activities.cancel(&activity).unwrap();
    waiter.recv_timeout(Duration::from_secs(3)).expect("exclusive borrower woke after publication");
    let version = f.objects.read(&pin.target.id, None).unwrap().revision.version;
    assert_eq!(version, pin.target.version + 1);
    pin.target.version = version;
    pin.source.version = version;
    let lease = f.objects.clone().borrow_pages_for(&pin, &writer).unwrap();
    let mut bytes = [0; 16];
    lease.view().read_range(0, &mut bytes).unwrap();
    assert_eq!(&bytes[..8], &1u64.to_le_bytes());
    assert_eq!(&bytes[8..], &[0; 8]);
    assert_eq!(attempts.load(SeqCst), 3);
}

#[test]
fn repeated_replacements_share_the_index_at_every_tested_length() {
    use iface_object::ObjectStore;
    for length in [4, 16, 64, 256] {
        let store = Arc::new(MemoryStore::new(HostLock::new));
        let f = Fixture::open(store.clone(), Arc::new(Host::default()));
        let hashes: Vec<_> = (0..length).map(|i| {
            f.source(&format!(".entry e\n.exit next\ne:\nmov r8,{i}\nexit next")).hash
        }).collect();
        let flow = f.stream.create(hashes[0], &f.environment).unwrap();
        for pair in hashes.windows(2) {
            f.stream.edit(&flow, Edit::Append {
                edge: Fixture::edge(pair[0]), fragment: pair[1],
            }).unwrap();
        }
        let edge = Fixture::edge(hashes[0]);
        let mut previous = None;
        for (i, &fragment) in [hashes[2], hashes[1], hashes[2]].iter().enumerate() {
            f.stream.edit(&flow, Edit::Replace { edge, fragment }).unwrap();
            let public = f.objects.read(&flow, None).unwrap();
            let table = EdgeTable::decode(&public.data.bytes).unwrap();
            assert_eq!(table.target(edge).unwrap(), iface_stream::Target::Fragment(fragment));
            let roots = store.reclaimable_blocks(&public.revision).unwrap();
            let manifest = store.read_for_paging(&public.revision).unwrap();
            let unchanged = previous.as_ref().is_some_and(|old| old == &roots);
            std::println!("edit-shape {length} {i} {} {} {} {unchanged}",
                public.data.bytes.len(), manifest.data.bytes.len(), roots.len());
            if i != 0 {
                assert!(unchanged, "a repeat edit of one source rewrote immutable index blocks");
            }
            previous = Some(roots);
        }
    }
}

#[test]
fn a_manifest_owns_the_body_until_its_last_pin_is_released() {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let text = b".entry e\ne:\nret";
    let hash = f.source(core::str::from_utf8(text).unwrap()).hash;
    let flow = f.objects.create(crate::flow::FLOW_KIND, ObjectData {
        bytes: EdgeTable::new(hash, 0).encode(),
        references: Vec::new(),
    }).unwrap();
    let revision = f.objects.retain_version(&flow).unwrap();
    f.objects.delete(&flow.id).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hash).unwrap(), text);
    drop(revision);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
}

mod submission_publication {
    use super::*;
    use iface_object::{ContentHash, ObjectRecord, ObjectStore, ObjectVersion};
    use crate::runtime::submissions::Pin;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    type Pause = (mpsc::Sender<()>, mpsc::Receiver<()>);

    struct PausedStore {
        inner: Arc<MemoryStore<HostLock<objstore::MemoryState>>>,
        logical: bool,
        before_write: Mutex<Option<Pause>>,
    }

    impl ObjectStore for PausedStore {
        fn write(&self, id: &ObjectId, data: ObjectData) -> Result<u64, ObjectError> {
            self.inner.write(id, data)
        }
        fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
            self.inner.read(id, version)
        }
        fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> { self.inner.delete(id) }
        fn list(&self, kind: &str) -> Result<Vec<ObjectVersion>, ObjectError> { self.inner.list(kind) }
        fn put_block(&self, bytes: &[u8]) -> Result<ContentHash, ObjectError> { self.inner.put_block(bytes) }
        fn get_block(&self, hash: ContentHash) -> Result<Vec<u8>, ObjectError> { self.inner.get_block(hash) }
        fn put_reclaimable_block_pinned(&self, bytes: &[u8]) -> Result<(ContentHash, Pin), ObjectError> {
            self.inner.put_reclaimable_block_pinned(bytes)
        }
        fn activate_block_root(self: Arc<Self>, hash: ContentHash) -> Result<Pin, ObjectError> {
            if self.logical { self.inner.clone().activate_block_root(hash) } else { Err(ObjectError::Unsupported) }
        }
        fn pin_active_block(&self, hash: ContentHash) -> Result<Pin, ObjectError> {
            if self.logical { self.inner.pin_active_block(hash) } else { Err(ObjectError::Unsupported) }
        }
        fn write_with_reclaimable_blocks(&self, id: &ObjectId, data: ObjectData, roots: &[ContentHash]) -> Result<u64, ObjectError> {
            if id.kind == crate::flow::FLOW_KIND {
                let pause = self.before_write.lock().unwrap().take();
                if let Some((entered, resume)) = pause {
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            self.inner.write_with_reclaimable_blocks(id, data, roots)
        }
    }

    #[test]
    fn admission_survives_release_during_manifest_write_with_and_without_store_support() {
        for logical in [false, true] {
            let store = Arc::new(PausedStore {
                inner: Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true)),
                logical, before_write: Mutex::default(),
            });
            let f = Fixture::open(store.clone(), Arc::new(Host::default()));
            let batch = f.stream.open_submission_batch().unwrap();
            let hash = f.stream.submit_scoped(&batch, ".entry e\ne:\nret", &f.environment).unwrap().hash;
            let usage = f.owners.usage.get().unwrap()(&f.owner);
            assert_eq!((usage.shared_resident_bytes, usage.unknown_resident_blocks), (0, 1));
            let (entered, waiting) = mpsc::channel();
            let (resume, paused) = mpsc::channel();
            *store.before_write.lock().unwrap() = Some((entered, paused));
            let flow = std::thread::scope(|scope| {
                let create = scope.spawn(|| f.stream.create(hash, &f.environment));
                waiting.recv_timeout(Duration::from_secs(5)).unwrap();
                drop(batch);
                store.inner.collect_reclaimable_blocks();
                assert!(store.get_block(hash).is_ok());
                resume.send(()).unwrap();
                create.join().unwrap().unwrap()
            });
            let second = f.stream.create(hash, &f.environment).unwrap();
            f.objects.delete(&flow).unwrap();
            f.objects.delete(&second).unwrap();
            f.stream.reclaim_code_cache();
            assert_eq!(f.stream.create(hash, &f.environment), Err(iface_stream::StreamError::UnknownObject));
            store.inner.collect_reclaimable_blocks();
            assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
            let hash = store.put_block(b".entry e\ne:\nmov r8,1\nret").unwrap();
            assert_eq!(f.stream.create(hash, &f.environment), Err(iface_stream::StreamError::UnknownObject));
        }
    }
}

#[test]
fn historical_flow_and_cached_translation_do_not_admit_an_expired_hash() {
    for gc in [false, true] {
        let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(gc));
        let f = Fixture::open(store, Arc::new(Host::default()));
        let text = ".entry e\ne:\nret";
        let hash = f.source(text).hash;
        let first = f.stream.create(hash, &f.environment).unwrap();
        let second = f.stream.create(hash, &f.environment).unwrap();
        let pinned = f.objects.retain_version(&f.objects.read(&first, None).unwrap().revision).unwrap();
        f.objects.delete(&first).unwrap();
        let base = f.source(".entry e\n.exit next\ne:\nexit next").hash;
        let target = f.stream.create(base, &f.environment).unwrap();
        f.objects.delete(&second).unwrap();
        assert!(pinned.read().is_ok());
        assert_eq!(f.stream.create(hash, &f.environment), Err(iface_stream::StreamError::UnknownObject));
        assert_eq!(f.stream.edit(&target, Edit::Append { edge: Fixture::edge(base), fragment: hash }), Err(iface_stream::StreamError::UnknownObject));
        assert_eq!(f.source(text).hash, hash);
        f.stream.edit(&target, Edit::Append { edge: Fixture::edge(base), fragment: hash }).unwrap();
    }
}

#[test]
fn paging_out_a_submitted_body_reduces_only_physical_usage() {
    use iface_object::{AgentImage, ObjectStore, Reference, SwapStore};
    let area = Arc::new(objstore::SwapArea::new(Arc::new(host::RamDisk::new()), HostLock::new).unwrap());
    let store = Arc::new(MemoryStore::partitioned(HostLock::new).with_gc_enabled(true).with_native_swap(area.clone()));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let text = ".entry e\ne:\nret";
    let hash = f.stream.submit_for_agent(&f.owner, text, &f.environment).unwrap().hash;
    let usage = f.owners.usage.get().unwrap();
    let counts = || {
        let row = usage(&f.owner);
        (row.logical_bytes, row.shared_resident_bytes, row.unknown_resident_blocks)
    };
    assert_eq!(counts(), (text.len(), text.len(), 0));
    let agent = id("agent", 471);
    let context = id("context", 472);
    store.write_with_reclaimable_blocks(&context, ObjectData { bytes: vec![1], references: vec![] }, &[hash]).unwrap();
    let reference = Reference { target: context.clone(), kind: ReferenceKind::Strong };
    store.write(&agent, ObjectData { bytes: vec![2], references: vec![reference] }).unwrap();
    let image = AgentImage::new(store.read(&agent, None).unwrap(), store.read(&context, None).unwrap());
    let prepared = store.prepare_page_out_image(&image).unwrap();
    area.write_image(&prepared).unwrap();
    store.page_out_image(&image).unwrap();
    store.collect_evicted_blocks(&prepared);
    assert_eq!(counts(), (text.len(), 0, 0));
    assert_eq!(store.resident_block_bytes(hash), Some(0));
}

#[test]
fn subscribers_share_physical_payload_but_keep_their_own_logical_charge() {
    let f = Fixture::new();
    let other = id("agent", 101);
    let text = ".entry e\ne:\nret";
    let len = text.len();
    let usage = f.owners.usage.get().unwrap();
    let counts = |owner: &ObjectId| {
        let row = usage(owner);
        (row.logical_bytes, row.shared_resident_bytes, row.unknown_resident_blocks)
    };
    for owner in [&other, &f.owner, &other] {
        f.stream.submit_for_agent(owner, text, &f.environment).unwrap();
    }
    assert_eq!(counts(&other), (len, len, 0));
    assert_eq!(counts(&f.owner), (len, len, 0));
    f.owners.retire(&other);
    assert_eq!(counts(&other), (0, len, 0));
    assert_eq!(counts(&f.owner), (len, len, 0));
    f.owners.retire(&f.owner);
    assert_eq!(counts(&f.owner), (0, 0, 0));
}

#[test]
fn agent_submissions_expire_in_fifo_order_and_retirement_releases_cache_hits() {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let submit = |owner: &ObjectId, i: usize| {
        let text = format!(".entry e\ne:\nmov r8,{i}\nret");
        f.stream.submit_for_agent(owner, &text, &f.environment).map(|fragment| fragment.hash)
    };
    let other = id("agent", 101);
    let shared = submit(&other, 1).unwrap();
    let hashes: Vec<_> = (0..65).map(|i| submit(&f.owner, i).unwrap()).collect();
    assert_eq!(shared, hashes[1]);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hashes[0]), Err(ObjectError::NotFound));
    assert!(store.get_block(hashes[64]).is_ok());
    let flow = f.stream.create(hashes[2], &f.environment).unwrap();
    f.owners.retire(&f.owner);
    assert_eq!(submit(&f.owner, 64), Err(iface_stream::StreamError::UnknownObject));
    store.collect_reclaimable_blocks();
    assert!(store.get_block(shared).is_ok());
    assert!(store.get_block(hashes[2]).is_ok());
    for hash in &hashes[3..] {
        assert_eq!(store.get_block(*hash), Err(ObjectError::NotFound));
    }
    f.owners.retire(&other);
    f.objects.delete(&flow).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(shared), Err(ObjectError::NotFound));
    assert_eq!(store.get_block(hashes[2]), Err(ObjectError::NotFound));
}

#[test]
fn assembly_batches_hold_more_than_an_agent_and_release_only_their_own_submissions() {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let batch = f.stream.open_submission_batch().unwrap();
    let second = f.stream.open_submission_batch().unwrap();
    let submit = |batch: &iface_stream::SubmissionBatch, i: usize| {
        f.stream.submit_scoped(batch, &format!(".entry e\ne:\nmov r8,{i}\nret"), &f.environment)
            .map(|fragment| fragment.hash)
    };
    let hashes: Vec<_> = (0..68).map(|i| submit(&batch, i).unwrap()).collect();
    let shared = submit(&second, 1).unwrap();
    let other = Fixture::new().stream.open_submission_batch().unwrap();
    assert_eq!(submit(&other, 0), Err(iface_stream::StreamError::UnknownObject));
    let alias = batch.clone();
    drop(batch);
    store.collect_reclaimable_blocks();
    assert!(store.get_block(hashes[0]).is_ok());
    let flow = f.stream.create(hashes[2], &f.environment).unwrap();
    drop(alias);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(hashes[0]), Err(ObjectError::NotFound));
    assert!(store.get_block(shared).is_ok());
    assert!(store.get_block(hashes[2]).is_ok());
    assert_eq!(store.get_block(hashes[67]), Err(ObjectError::NotFound));
    drop(second);
    f.objects.delete(&flow).unwrap();
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(shared), Err(ObjectError::NotFound));
    assert_eq!(store.get_block(hashes[2]), Err(ObjectError::NotFound));
}

#[test]
fn batch_and_agent_release_unpublished_bodies_with_their_owner() {
    use iface_object::ObjectStore;

    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let batch = f.stream.open_submission_batch().unwrap();
    let other_handle = batch.clone();
    let sources = [".entry e\ne:\nret", ".entry e\ne:\nmov r8,1\nret"];
    let fragments = f.stream.submit_batch(&batch, &sources, &f.environment).unwrap();
    let flow = f.stream.create(fragments[0].hash, &f.environment).unwrap();
    drop(batch);
    store.collect_reclaimable_blocks();
    assert!(store.get_block(fragments[1].hash).is_ok());
    drop(other_handle);
    store.collect_reclaimable_blocks();
    assert!(store.get_block(fragments[0].hash).is_ok());
    assert_eq!(store.get_block(fragments[1].hash), Err(ObjectError::NotFound));

    let held = f.stream.submit_for_agent(&f.owner, sources[1], &f.environment).unwrap();
    store.collect_reclaimable_blocks();
    assert!(store.get_block(held.hash).is_ok());
    f.owners.retire(&f.owner);
    store.collect_reclaimable_blocks();
    assert_eq!(store.get_block(held.hash), Err(ObjectError::NotFound));
    f.objects.delete(&flow).unwrap();
}

#[test]
fn abandoned_submissions_release_all_bodies() {
    use iface_object::ObjectStore;
    let store = Arc::new(MemoryStore::new(HostLock::new).with_gc_enabled(true));
    let f = Fixture::open(store.clone(), Arc::new(Host::default()));
    let hashes = (0..128).map(|i| {
        f.source(&format!(".entry e\ne:\nmov r8,{i}\nret")).hash
    }).collect::<Vec<_>>();
    let resident = || hashes.iter().filter(|h| store.get_block(**h).is_ok()).count();
    store.collect_reclaimable_blocks();
    let before = resident();
    let flow = f.stream.create(hashes[0], &f.environment).unwrap();
    f.objects.delete(&flow).unwrap();
    drop(f);
    store.collect_reclaimable_blocks();
    let after = resident();
    std::println!("submitted_body_count before_release={before} after_release={after}");
    assert_eq!(before, 128);
    assert_eq!(after, 0);
}
