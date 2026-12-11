//! Scripted controllers run as registered Agent programs. The traces are read
//! from the same dispatcher, event bus, native publisher and objects as the guest.
mod tools;
#[cfg(target_os = "none")]
pub(super) mod session;
pub(super) mod model_probe;
pub(super) mod workloads;
pub(super) mod bench;
pub(super) mod review;
pub use tools::stream_tools;
use stream::InstalledStreamRuntime as Service;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_runtime::Runtime;
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_activity::{Activities, ResumeState, State, WaitCondition};
use iface_context::{Contexts, SegmentKind};
use iface_environment::{
    Builtins, Environments, Implementor, Interface, Parameter, Region, Signature,
    Target as BindingTarget, TargetKind, ValueType,
};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::{Call, CallContext, CallOutcome, Value};
use iface_measure::{Measurements, Record};
use iface_object::{ContentHash, ObjectData, ObjectId, Objects};
use iface_platform::{Clock, Entropy, Interrupt, Interrupts, Locked, TimerMode};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;
use iface_stream::{Capture, Edit, Exit, Observation, ProgramStreams, Target};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use stream::Progress;

const CPU: u32 = 0;
type Instruction = Box<dyn FnOnce(&CallContext) + Send>;
struct Script(ThreadLock<Option<Instruction>>);
impl Harness for Script {
    fn step(&self, input: Input) -> Result<Step, String> {
        let instruction = self
            .0
            .with(Option::take)
            .ok_or("missing controller instruction")?;
        instruction(&input.caller);
        Ok(Step {
            calls: Vec::new(),
            continuation: Continuation::Finished,
        })
    }
}
#[derive(Clone)]
struct Controller {
    agent: ObjectId,
    script: Arc<Script>,
}
#[derive(Clone)]
struct Scene {
    name: &'static str,
    runtime: Arc<Runtime>,
    contexts: Arc<dyn Contexts>,
    entropy: Arc<dyn Entropy>,
    stream: Arc<Service>,
    batch: iface_stream::SubmissionBatch,
    env: Arc<dyn Environments>,
    activities: Arc<dyn Activities>,
    events: Arc<dyn Events>,
    objects: Arc<dyn Objects>,
    programs: Arc<dyn Programs>,
    kernel: Arc<dyn Builtins>,
    clock: Arc<dyn Clock>,
    serial: Arc<dyn SerialDevice>,
    measurements: Arc<dyn Measurements>,
    cpu:fn()->u32,carriers:Arc<dyn iface_platform::Carriers>,idle:agent_assembly::RunUntilIdle,
}
fn service<T: ?Sized + 'static>(r: &Registry) -> Arc<T> {
    r.require::<Arc<T>>().clone()
}
fn pos(h: ContentHash, pc: u32) -> String {
    format!("{h}:{pc}")
}
fn frame_id(frame: &iface_stream::BoundaryFrame) -> String {
    let mut digest = Sha256::new();
    for w in &frame.registers {
        digest.update(w.to_le_bytes());
    }
    for v in &frame.vectors {
        digest.update(v);
    }
    ContentHash(digest.finalize().into()).to_string()
}
fn edge(h: ContentHash) -> Exit {
    Exit {
        fragment: h,
        number: 0,
    }
}
fn attr<'a>(e: &'a Event, name: &str) -> &'a Value {
    &e.attributes
        .iter()
        .find(|a| a.name == name)
        .expect("event attribute")
        .value
}

struct ManualClaims {
    activities: Arc<dyn Activities>,
    previous: bool,
}

impl Drop for ManualClaims {
    fn drop(&mut self) {
        self.activities.set_manual_claims(self.previous);
    }
}

impl Scene {
    // Scripted controllers inspect the ready activity before executing its next step.
    fn manual(name: &'static str, r: &Registry) -> (Self, ManualClaims) {
        let scene = Self::new(name, r);
        let activities = scene.activities.clone();
        let previous = activities.set_manual_claims(true);
        (scene, ManualClaims { activities, previous })
    }

    fn new(name: &'static str, r: &Registry) -> Self {
        let measurements = service::<dyn Measurements>(r);
        measurements.enable(true);
        let stream = service::<Service>(r);
        Self {
            name,
            runtime: service(r),
            contexts: service(r),
            entropy: service(r),
            batch: stream.open_submission_batch().unwrap(),
            stream,
            env: service(r),
            activities: service(r),
            events: service(r),
            objects: service(r),
            programs: service(r),
            kernel: service(r),
            clock: service(r),
            serial: service(r),
            measurements,cpu:*r.require(),carriers:service(r),idle:*r.require(),
        }
    }
    fn id(&self, kind: &str) -> ObjectId {
        ObjectId::generate(kind, self.entropy.as_ref()).unwrap()
    }
    fn trace(&self, kind: &str, mut data: Json) {
        data["kind"] = json!(kind);
        data["time_ns"] = json!(self.clock.now_ns().to_string());
        self.line(&format!("m2 {} {}", self.name, data));
    }
    fn stage(
        &self,
        kind: &str,
        subject: &ObjectId,
        activity: Option<&ObjectId>,
        cause: Option<&ObjectId>,
        data: Json,
    ) {
        self.measurements.record(Record {
            kind: iface_measure::names::register(&format!("stream.example.{kind}")),
            time_ns: self.clock.now_ns(),
            cpu: (self.cpu)(),
            object: Some(subject.clone()),
            activity: activity.cloned(),
            cause: cause.cloned(),
            value: 1,
        });
        self.trace(kind, data);
    }
    fn export(&self) {
        for cpu in [0,1]{loop {
            let batch = self.measurements.drain(cpu, 128);
            assert_eq!(batch.lost, 0, "measurement overflow");
            let more = batch.records.len() == 128;
            for r in batch.records {
                if let Some(point) = r.kind.strip_prefix("stream.example.") {
                    let data = json!({"kind":"measure","time_ns":r.time_ns.to_string(),"point":point,"object":r.object.as_ref().unwrap().to_string(),
                        "activity":r.activity.as_ref().map(ToString::to_string),"cause":r.cause.as_ref().map(ToString::to_string),"cpu":r.cpu});
                    self.line(&format!("m2 {} {}", self.name, data));
                }
            }
            if !more {
                break;
            }
        }}
    }
    fn on_secondary<T:Send+'static>(&self,work:impl FnOnce(&Scene)->T+Send+'static)->T{
        let task=Arc::new(ThreadLock::new(Some(work)));
        let output=Arc::new(ThreadLock::new(None));
        let (scene,slot,result)=(self.clone(),task.clone(),output.clone());
        match self.carriers.dispatch(1,Box::new(move||{
            let value=slot.with(Option::take).unwrap()(&scene);
            result.with(|out|*out=Some(value));
        })){
            Ok(())=>{(self.idle.0)();output.with(Option::take).unwrap()}
            Err(iface_platform::PlatformError::InvalidCpu)=>task.with(Option::take).unwrap()(self),
            Err(e)=>panic!("binding carrier {e:?}"),
        }
    }
    fn line(&self, text: &str) {
        self.serial.write(format!("{text}\n").as_bytes()).unwrap();
    }
    fn end(&self) {
        self.line(&format!("m2 {} end", self.name));
    }
    fn controller(&self, label: &str, env: &ObjectId) -> Controller {
        let script = Arc::new(Script(ThreadLock::new(None)));
        let agent = self.harness_agent(label, env, script.clone());
        Controller { agent, script }
    }
    fn harness_agent(&self, label: &str, env: &ObjectId, harness: Arc<dyn Harness>) -> ObjectId {
        let program = self
            .programs
            .register(Program {
                entry: Entry::Builtin(label.into()),
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .unwrap();
        self.runtime
            .register_harness(&program, harness)
            .unwrap();
        let context = self.contexts.create(SegmentKind::System).unwrap();
        let boot = CallContext {
            agent: self.id("boot"),
            activity: self.id("boot"),
        };
        let CallOutcome::Returned(values) = self
            .kernel
            .invoke(
                &boot,
                Call {
                    name: "agent.create".into(),
                    arguments: vec![
                        Value::Object(program.id.clone()),
                        Value::U64(program.version),
                        Value::Object(context),
                        Value::Object(env.clone()),
                    ],
                },
            )
            .unwrap()
        else {
            panic!("Agent creation suspended")
        };
        let [Value::Object(agent)] = values.as_slice() else {
            panic!("Agent identity");
        };
        agent.clone()
    }
    fn act<T: Send + 'static>(
        &self,
        agent: &Controller,
        cause: Option<&ObjectId>,
        action: impl FnOnce(&Scene, &CallContext) -> T + Send + 'static,
    ) -> T {
        self.act_on_ready(agent, cause, |_| {}, action)
    }
    fn act_on_ready<T: Send + 'static>(
        &self,
        agent: &Controller,
        cause: Option<&ObjectId>,
        ready: impl FnOnce(&ObjectId),
        action: impl FnOnce(&Scene, &CallContext) -> T + Send + 'static,
    ) -> T {
        let output = Arc::new(ThreadLock::new(None));
        let slot = output.clone();
        let scene = self.clone();
        agent.script.0.with(|next| {
            assert!(next.is_none());
            *next = Some(Box::new(move |ctx| {
                let result = action(&scene, ctx);
                slot.with(|out| *out = Some(result));
            }));
        });
        let event = cause.cloned().unwrap_or_else(|| {
            self.runtime
                .send(&agent.agent, &agent.agent, None, Value::Text("run".into()))
                .unwrap()
        });
        let work = self.runtime.wake_one().unwrap().expect("controller wake");
        ready(&work);
        self.next(&work);
        let start = self.activities.get(&work).unwrap().start;
        assert_eq!(start.agent, agent.agent);
        assert_eq!(start.cause.as_ref(), Some(&event));
        self.runtime.run_step(&work).unwrap();
        output.with(Option::take).expect("controller result")
    }
    fn start(&self, agent: &Controller, flow: &ObjectId, env: &ObjectId) -> ObjectId {
        let (flow, env) = (flow.clone(), env.clone());
        self.act(agent, None, move |s, ctx| {
            // The scene inspects this stream across several short controller wakes.
            s.stream
                .start(&flow, &env, &ctx.agent, None)
                .unwrap()
        })
    }
    fn scheduled(
        &self,
        id: &ObjectId,
        run: fn(&Service, &ObjectId) -> Result<Progress, iface_stream::StreamError>,
    ) -> Progress {
        loop {
            let progress = run(&self.stream, id).unwrap();
            if progress != Progress::Yielded {
                return progress;
            }
            self.next(id);
        }
    }
    fn next(&self, id: &ObjectId) {
        let _dispatch = iface_environment::timing::scope(iface_environment::timing::Phase::Dispatch, || self.clock.now_ns());
        assert_eq!(self.activities.next((self.cpu)()).expect("ready activity").id, *id);
    }
    fn subscribe(&self, owner: &ObjectId, scope: ObjectScope, kind: &str) {
        // Code and binding handlers are woken by the same event that is inspected
        // through the inbox. Agent messages already have a default wake subscription.
        let deliveries: &[Delivery] = match kind {
            "stream.code_missing" | "stream.fault" | "environment.missing" => {
                &[Delivery::Inbox, Delivery::Wake]
            }
            _ => &[Delivery::Inbox],
        };
        for delivery in deliveries {
            self.subscribe_delivery(owner, scope.clone(), kind, *delivery);
        }
    }
    fn subscribe_delivery(
        &self,
        owner: &ObjectId,
        scope: ObjectScope,
        kind: &str,
        delivery: Delivery,
    ) {
        self.events
            .subscribe(Subscription {
                id: self.id("subscription"),
                owner: owner.clone(),
                delivery,
                coalesce: false,
                filter: Filter {
                    scope,
                    kind: Some(kind.into()),
                    attributes: vec![],
                    semantic: None,
                },
            })
            .unwrap();
    }
    fn take_event(&self, owner: &ObjectId, kind: &str) -> Event {
        let mut list = self
            .events
            .drain(owner, Delivery::Inbox, 128)
            .into_iter()
            .filter(|e| e.kind == kind);
        let e = list.next().expect("subscribed event");
        assert!(list.next().is_none(), "duplicate event");
        e
    }
    fn fragment(&self, env: &ObjectId, text: &str) -> ContentHash {
        self.stream.submit_scoped(&self.batch, text, env).unwrap().hash
    }
    fn fragments<const N: usize>(&self, env: &ObjectId, sources: [&str; N]) -> [ContentHash; N] {
        let fragments = self.stream.submit_batch(&self.batch, &sources, env).unwrap();
        assert_eq!(fragments.len(), N);
        core::array::from_fn(|i| fragments[i].hash)
    }
    fn data(&self, env: &ObjectId, name: &str, words: &[u64]) -> ObjectId {
        let bytes: Vec<_> = words.iter().flat_map(|n| n.to_le_bytes()).collect();
        let len = bytes.len() as u64;
        let object = self
            .objects
            .create(
                "environment-region",
                ObjectData {
                    bytes,
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        self.bind_region(env, name, &object, len);
        object
    }
    fn bind_region(&self, env: &ObjectId, name: &str, object: &ObjectId, len: u64) -> u32 {
        let slot = self
            .env
            .declare(env, name, TargetKind::Region, None)
            .unwrap();
        self.env
            .bind(
                env,
                slot,
                BindingTarget::Region(Region {
                    object: object.clone(),
                    offset: 0,
                    length: len,
                }),
            )
            .unwrap();
        slot
    }
    fn read(&self, env: &ObjectId, name: &str, n: usize) -> Vec<u8> {
        let mut bytes = vec![0; n];
        let slot = self.env.find(env, name).unwrap();
        self.env.read_region(env, slot, 0, &mut bytes).unwrap();
        bytes
    }
    fn call(&self, ctx: &CallContext, name: &str, args: Vec<Value>) -> Vec<Value> {
        let CallOutcome::Returned(values) = self
            .kernel
            .invoke(
                ctx,
                Call {
                    name: name.into(),
                    arguments: args,
                },
            )
            .unwrap()
        else {
            panic!("controller tool suspended")
        };
        values
    }
    fn append(
        &self,
        ctx: &CallContext,
        flow: &ObjectId,
        from: Exit,
        op: &str,
        target: ContentHash,
    ) {
        self.call(
            ctx,
            "stream.edit",
            vec![
                Value::Object(flow.clone()),
                Value::Bytes(from.fragment.0.to_vec()),
                Value::U64(from.number as u64),
                Value::Text(op.into()),
                Value::Bytes(target.0.to_vec()),
            ],
        );
    }
    fn stop(&self, flow: &ObjectId, h: ContentHash) {
        self.stream
            .edit(
                flow,
                Edit::Disconnect {
                    edge: edge(h),
                    end: true,
                },
            )
            .unwrap();
    }
}

pub fn extended_isa(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-isa-extended", r);
    let env = s.env.create().unwrap();
    let agent = s.controller("stream.isa.controller", &env);
    s.data(&env, "data", &[0, 0]);
    let entry = s.fragment(&env, include_str!("../../../../components/stream/test_support/isa-arithmetic.stream"));
    let flow = s.stream.create(entry, &env).unwrap();
    let activity = s.start(&agent, &flow, &env);
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    let frame = s.stream.read_frame(&activity).unwrap();
    assert_eq!(&frame.registers[4..], &[1, 12, 48, 2]);
    assert_eq!(&frame.vectors[4][..8], &536u64.to_le_bytes());
    assert_eq!(&frame.vectors[4][8..], &382u64.to_le_bytes());
    let output = s.read(&env, "data", 16);
    assert_eq!(&output[..8], &268u64.to_le_bytes());
    assert_eq!(&output[8..], &191u64.to_le_bytes());
    // The destination reads the same immutable region through a different site.
    // Its first entry must preserve the word loaded before the transfer.
    let [first, next] = s.fragments(&env, [
        ".entry e\n.exit next\ne:\nmov r8,[data+0]\nexit next",
        ".entry e\ne:\nmov r9,[data+8]\nadd r8,r9\nret",
    ]);
    let flow = s.stream.create(first, &env).unwrap();
    s.stream.edit(&flow, Edit::Append { edge: edge(first), fragment: next }).unwrap();
    let activity = s.start(&agent, &flow, &env);
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    assert_eq!(s.stream.read_frame(&activity).unwrap().registers[0], 459);
    s.line("stream-isa-extended: ok");
    s.end();
}

pub fn runtime(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-runtime", r);
    let env = s.env.create().unwrap();
    let agent = s.controller("stream.runtime.controller", &env);
    let first = s.fragment(&env, ".entry e\n.exit next\ne:\nmov r8,10\nexit next");
    let flow = s.stream.create(first, &env).unwrap();
    for kind in ["stream.code_missing", "stream.fault", "stream.end"] {
        s.subscribe(&agent.agent, ObjectScope::Source(flow.clone()), kind);
    }
    let activity = s.start(&agent, &flow, &env);
    s.next(&activity);
    assert_eq!(s.stream.drive(&activity).unwrap(), Progress::Waiting);
    let missing = s.take_event(&agent.agent, "stream.code_missing");
    assert_eq!(missing.source, flow);
    s.act(&agent, Some(&missing.id), move |s, ctx| {
        let next = s.fragment(
            &env,
            ".entry e\n.exit end\ne:\nmov r11,2\nadd r8,r11\ndiv r8,r9\nexit end",
        );
        s.append(ctx, &flow, edge(first), "append", next);
        s.stop(&flow, next);
    });
    s.next(&activity);
    assert_eq!(s.stream.drive(&activity).unwrap(), Progress::Waiting);
    let fault = s.take_event(&agent.agent, "stream.fault");
    let paused = activity.clone();
    s.act(&agent, Some(&fault.id), move |s, ctx| {
        let [Value::Bytes(bytes)] = &mut s.call(
            ctx,
            "stream.frame.read",
            vec![Value::Object(paused.clone())],
        )[..] else {
            panic!("frame")
        };
        assert_eq!(&bytes[..8], &12u64.to_le_bytes());
        bytes[8..16].copy_from_slice(&3u64.to_le_bytes());
        s.call(
            ctx,
            "stream.frame.write",
            vec![Value::Object(paused.clone()), Value::Bytes(bytes.clone())],
        );
        s.call(ctx, "stream.repair", vec![Value::Object(paused)]);
    });
    s.next(&activity);
    assert_eq!(s.stream.drive(&activity).unwrap(), Progress::Ended);
    assert_eq!(s.stream.read_frame(&activity).unwrap().registers[0], 4);
    let end = s.take_event(&agent.agent, "stream.end");
    s.trace("completed",json!({"activity":activity.to_string(),"missing":missing.id.to_string(),"fault":fault.id.to_string(),"end":end.id.to_string(),"result":4}));
    s.end();
}

pub fn trial(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-trial", r);
    let env = s.env.create().unwrap();
    let agent = s.controller("stream.trial.controller", &env);
    s.data(&env, "input", &[5]);
    s.data(&env, "result", &[5]);
    let [first, old, new] = s.fragments(&env, [
        ".entry first\n.exit next\nfirst:\nmov r8,[input+0]\nexit next",
        ".entry old\n.exit done\nold:\nexit done",
        ".entry new\n.exit done\nnew:\nmov r8,[input+0]\nmov [result+0],r8\nexit done",
    ]);
    let flow = s.stream.create(first, &env).unwrap();
    let outgoing = edge(first);
    s.stream
        .edit(
            &flow,
            Edit::Append {
                edge: outgoing,
                fragment: old,
            },
        )
        .unwrap();
    s.stream
        .observe(
            &flow,
            Observation {
                id: s.id("point"),
                edge: outgoing,
                fields: vec![
                    Capture::Register(0),
                    Capture::Region {
                        name: "result".into(),
                        offset: 0,
                        length: 8,
                    },
                ],
            },
        )
        .unwrap();
    s.subscribe(
        &agent.agent,
        ObjectScope::Source(flow.clone()),
        "stream.observation",
    );
    let main = s.stream.start(&flow, &env, &agent.agent, None).unwrap();
    s.next(&main);
    assert_eq!(s.stream.step(&main).unwrap(), Progress::Boundary(outgoing));
    let event = s.take_event(&agent.agent, "stream.observation");
    assert_eq!(attr(&event, "field.0"), &Value::U64(5));
    assert_eq!(
        attr(&event, "field.1"),
        &Value::Bytes(s.read(&env, "result", 8))
    );
    let t = s.stream.fork_trial(&main).unwrap();
    let frame = frame_id(&s.stream.boundary(&main).unwrap().frame);
    let ResumeState::Stream { frame: tf, .. } = s.activities.get(&t.activity).unwrap().resume
    else {
        panic!("trial frame")
    };
    let bytes = s.read(&env, "result", 8);
    s.trace("fork",json!({"main":flow.to_string(),"trial":t.flow.to_string(),"frame":frame,"trial_frame":frame_id(&tf),"main_bytes":bytes,"trial_bytes":s.read(&t.environment,"result",8),"main_version":old.to_string()}));
    let input = s.env.find(&t.environment, "input").unwrap();
    s.env
        .write_region(&t.environment, input, 0, &9u64.to_le_bytes())
        .unwrap();
    s.stream
        .edit(
            &t.flow,
            Edit::Replace {
                edge: outgoing,
                fragment: new,
            },
        )
        .unwrap();
    s.stop(&t.flow, new);
    s.next(&t.activity);
    assert_eq!(s.stream.drive(&t.activity).unwrap(), Progress::Ended);
    let Target::Fragment(tried) = s.stream.target(&t.flow, outgoing).unwrap() else {
        panic!("trial target")
    };
    let Target::Fragment(original) = s.stream.target(&flow, outgoing).unwrap() else {
        panic!("main target")
    };
    s.trace("trial-ran",json!({"main":flow.to_string(),"trial":t.flow.to_string(),"frame":frame_id(&s.stream.boundary(&main).unwrap().frame),"main_bytes":s.read(&env,"result",8),
        "trial_bytes":s.read(&t.environment,"result",8),"main_version":original.to_string(),"trial_version":tried.to_string()}));
    s.stream.commit_edits(&t, &flow).unwrap();
    s.trace(
        "commit",
        json!({"main":flow.to_string(),"trial":t.flow.to_string(),"trial_version":tried.to_string()}),
    );
    assert_eq!(s.stream.step(&main).unwrap(), Progress::Boundary(edge(new)));
    let arrived = s.stream.boundary(&main).unwrap();
    s.trace("main-boundary",json!({"main":flow.to_string(),"main_bytes":s.read(&env,"result",8),"version":arrived.edge.fragment.to_string()}));
    assert_eq!(s.stream.drive(&main).unwrap(), Progress::Ended);
    s.stream.discard_trial(t).unwrap();
    s.end();
}

static TIMERS: AtomicU64 = AtomicU64::new(0);
fn timer(_: Interrupt) {
    TIMERS.fetch_add(1, Ordering::Relaxed);
}
pub fn checkpoint(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-checkpoint", r);
    let env = s.env.create().unwrap();
    let controller = s.controller("stream.checkpoint.controller", &env);
    let looping=s.fragment(&env,".entry start\n.exit end\nstart:\nmov r9,1\nmov r10,0\nagain:\nadd r8,r9\ncmp r9,r10\nje finished\njmp again\nfinished:\nexit end");
    let bounded = s.fragment(&env, ".entry e\n.exit end\ne:\nmov r8,42\nexit end");
    let slow = s.stream.create(looping, &env).unwrap();
    let fast = s.stream.create(bounded, &env).unwrap();
    s.stop(&fast, bounded);
    let loop_id = s
        .stream
        .start(&slow, &env, &controller.agent, None)
        .unwrap();
    let interrupts = service::<dyn Interrupts>(r);
    interrupts.register(0x40, timer).expect("timer observation");
    s.next(&loop_id);
    s.trace("loop-running", json!({"cpu":CPU,"activity":loop_id.to_string()}));
    let before = TIMERS.load(Ordering::Relaxed);
    interrupts.arm(CPU, 1_000_000, TimerMode::Periodic).unwrap();
    let deadline = s.clock.now_ns().saturating_add(1_000_000_000);
    // The interrupt worker can deliver the callback between two stream slices.
    // Keep running the back edge until a real tick is observed on this CPU.
    let interrupts_seen = loop {
        assert_eq!(s.stream.drive(&loop_id).unwrap(), Progress::Yielded);
        s.next(&loop_id);
        let seen = TIMERS.load(Ordering::Relaxed) - before;
        if seen > 0 {
            break seen;
        }
        assert!(s.clock.now_ns() < deadline, "periodic stream timer did not fire");
    };
    s.trace(
        "timer",
        json!({"cpu":CPU,"activity":loop_id.to_string(),"interrupts":interrupts_seen}),
    );
    // The loop owns the CPU and the peer is ready for its next checkpoint.
    let other = s
        .stream
        .start(&fast, &env, &controller.agent, None)
        .unwrap();
    assert_eq!(s.stream.drive(&loop_id).unwrap(), Progress::Yielded);
    let saved = s.activities.get(&loop_id).unwrap().resume;
    let ResumeState::Stream {
        fragment,
        instruction,
        ref frame,
    } = saved
    else {
        panic!("loop continuation")
    };
    s.trace("checkpoint-yield",json!({"cpu":CPU,"activity":loop_id.to_string(),"pc":pos(fragment,instruction),"frame":frame_id(frame)}));
    s.next(&other);
    assert_eq!(s.stream.drive(&other).unwrap(), Progress::Ended);
    let result = s.stream.read_frame(&other).unwrap();
    assert_eq!(result.registers[0], 42);
    s.trace(
        "other-completed",
        json!({"cpu":CPU,"activity":other.to_string(),"value":result.registers[0]}),
    );
    s.next(&loop_id);
    assert_eq!(s.activities.get(&loop_id).unwrap().resume, saved);
    assert_eq!(s.stream.drive(&loop_id).unwrap(), Progress::Yielded);
    let ResumeState::Stream { frame: second, .. } = s.activities.get(&loop_id).unwrap().resume
    else {
        panic!("loop frame")
    };
    assert!(second.registers[0] > frame.registers[0]);
    s.trace("loop-resumed",json!({"cpu":CPU,"activity":loop_id.to_string(),"pc":pos(fragment,instruction),"frame":frame_id(frame)}));
    s.stream.end(&loop_id).unwrap();
    s.end();
}

const PARSE: &str = ".entry parse
.exit stats
parse:
    mov r8,[records+0]
    mov r9,8
    exit stats";

const STATISTICS: &str = ".entry stats
.exit parse_loop
.interface summarize (u64,u64) -> (u64)
stats:
    mov r11,0
    cmp r8,r11
    je summarize_buckets
record:
    mov r10,[records+r9]
    mov r11,8
    add r9,r11
    mov r11,65
    cmp r10,r11
    je group_a
    mov r10,[records+r9]
    mov r11,[result+16]
    add r11,r10
    mov [result+16],r11
    mov r10,1
    mov r11,[result+24]
    add r11,r10
    mov [result+24],r11
    jmp next_record
group_a:
    mov r10,[records+r9]
    mov r11,[result+0]
    add r11,r10
    mov [result+0],r11
    mov r10,1
    mov r11,[result+8]
    add r11,r10
    mov [result+8],r11
next_record:
    mov r11,8
    add r9,r11
    mov r11,1
    sub r8,r11
    mov r11,0
    cmp r8,r11
    jne record
summarize_buckets:
    mov r11,[result+48]
    mov r10,1
    add r11,r10
    mov [result+48],r11
    mov r8,[result+0]
    mov r9,[result+8]
    call summarize (r8,r9) -> (r8)
    mov [result+32],r8
    mov r8,[result+16]
    mov r9,[result+24]
    call summarize (r8,r9) -> (r8)
    mov [result+40],r8
    exit parse_loop";

const OLD: &str = ".entry parse
.exit again
.interface optimize (u64) -> ()
parse:
    mov r8,0
    mov r9,8
    call optimize (r9) -> ()
check_record:
    mov r10,[records+0]
    mov r11,16
    imul r10,r11
    mov r11,8
    add r10,r11
    cmp r9,r10
    je finished
    mov r10,[records+r9]
    add r9,r11
    mov r11,65
    cmp r10,r11
    jne advance
    mov r10,[records+r9]
    add r8,r10
advance:
    mov r11,8
    add r9,r11
    jmp check_record
finished:
    exit again";

const NEW: &str = ".entry parse
.exit end
parse:
    mov r8,[result+0]
    exit end";

pub fn example(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-example", r);
    let env = s.env.create().unwrap();
    let report_env = s.env.create().unwrap();
    let main = s.controller("stream.example.main", &env);
    let optimizer = s.controller("stream.example.optimizer", &env);
    let reporter = s.controller("stream.example.report", &report_env);
    // Records carry a group tag and a value after the count header.
    s.data(
        &env,
        "records",
        &[
            3,
            u64::from(b'A'),
            2,
            u64::from(b'B'),
            6,
            u64::from(b'A'),
            4,
        ],
    );
    let result = s.data(&env, "result", &[0; 7]);
    let root = s.fragment(&env, PARSE);
    let flow = s.stream.create(root, &env).unwrap();
    s.subscribe(
        &main.agent,
        ObjectScope::Source(flow.clone()),
        "stream.code_missing",
    );
    s.subscribe(
        &main.agent,
        ObjectScope::Source(env.clone()),
        "environment.missing",
    );
    s.subscribe(
        &optimizer.agent,
        ObjectScope::Related(optimizer.agent.clone()),
        iface_event::MESSAGE_KIND,
    );
    let activity = s.start(&main, &flow, &env);
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let miss = s.take_event(&main.agent, "stream.code_missing");
    let boundary = s.stream.boundary(&activity).unwrap();
    let exit = pos(boundary.edge.fragment, boundary.edge.number);
    let frame = frame_id(&boundary.frame);
    s.stage("code-miss",&flow,Some(&activity),Some(&miss.id),json!({"flow":miss.source.to_string(),"activity":activity.to_string(),"exit":exit,"frame":frame,"event":miss.id.to_string()}));
    let (stats,old) = s.act(&main, Some(&miss.id), {
        let (env, flow, handler, cause) = (env.clone(), flow.clone(), optimizer.agent.clone(), miss.id.clone());
        move |s,ctx| {
            let stats=s.fragment(&env,STATISTICS);
            let old=s.fragment(&env,OLD);
            let slot=s.env.find(&env,"optimize").unwrap();
            let binding=Interface {
                signature:Signature{parameters:vec![Parameter{name:"value".into(),kind:ValueType::U64}],returns:vec![]},
                implementor:Implementor::Agent(handler),
            };
            s.env.bind(&env,slot,BindingTarget::Interface(binding)).unwrap();
            s.append(ctx,&flow,boundary.edge,"append",stats);
            s.append(ctx,&flow,edge(stats),"append",old);
            s.append(ctx,&flow,edge(old),"redirect",old);
            let data=json!({"flow":flow.to_string(),"exit":exit,"agent":ctx.agent.to_string(),"fragment":stats.to_string(),"cause":cause.to_string()});
            s.stage("code-fill",&flow,None,Some(&cause),data);
            (stats,old)
        }
    });
    s.next(&activity);
    let resumed = s.stream.boundary(&activity).unwrap();
    s.stage("code-resume",&flow,Some(&activity),None,json!({"flow":flow.to_string(),"activity":activity.to_string(),"exit":pos(resumed.edge.fragment,resumed.edge.number),"frame":frame_id(&resumed.frame),"fragment":stats.to_string()}));
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let call = s.take_event(&main.agent, "environment.missing");
    let State::Waiting(WaitCondition::Binding {
        environment: ref active_env,
        ref name,
    }) = s.activities.get(&activity).unwrap().state
    else {
        panic!("binding wait");
    };
    let ResumeState::Stream {
        fragment,
        instruction,
        frame: args_frame,
    } = s.activities.get(&activity).unwrap().resume
    else {
        panic!("call continuation");
    };
    let args = vec![args_frame.registers[0], args_frame.registers[1]];
    assert_eq!(args, [6, 2]);
    assert_eq!(active_env, &env);
    assert_eq!(name, "summarize");
    let pc = pos(fragment, instruction);
    s.stage("binding-miss",&env,Some(&activity),Some(&call.id),json!({"flow":flow.to_string(),"activity":activity.to_string(),"env":call.source.to_string(),"name":name,"pc":pc,"args":args,"event":call.id.to_string()}));
    let inner=s.act(&main,Some(&call.id),{
        let (env,name,cause)=(env.clone(),name.clone(),call.id.clone());
        move |s,_| s.on_secondary(move|s| {
            let target_env=s.env.create().unwrap();
            let hash=s.fragment(&target_env,".entry summarize\nsummarize:\ndiv r8,r9\nret");
            let inner=s.stream.create(hash,&target_env).unwrap();
            let slot=s.env.find(&env,&name).unwrap();
            let signature=Signature{
                parameters:["sum","count"].iter().map(|n|Parameter{name:(*n).into(),kind:ValueType::U64}).collect(),
                returns:vec![ValueType::U64],
            };
            let implementor=Implementor::Stream{flow:inner.clone(),environment:target_env,entry:hash};
            s.env.bind(&env,slot,BindingTarget::Interface(Interface{signature,implementor})).unwrap();
            let data=json!({"env":env.to_string(),"name":name,"implementation_flow":inner.to_string(),"cause":cause.to_string()});
            s.stage("binding-fill",&env,None,Some(&cause),data);
            inner
        })
    });
    s.next(&activity);
    let ResumeState::Stream {
        fragment: retry,
        instruction: rp,
        frame: rf,
    } = s.activities.get(&activity).unwrap().resume
    else {
        panic!("retry")
    };
    assert_eq!(s.scheduled(&activity, Service::step), Progress::Continue);
    s.stage("binding-retry",&env,Some(&activity),None,json!({"flow":flow.to_string(),"activity":activity.to_string(),"env":env.to_string(),"name":name,"pc":pos(retry,rp),"args":[rf.registers[0],rf.registers[1]],"implementation_flow":inner.to_string()}));
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let message = s.take_event(&optimizer.agent, iface_event::MESSAGE_KIND);
    let Value::Object(request) = attr(&message, "request") else {
        panic!("typed Agent request");
    };
    let new=s.act(&optimizer,Some(&message.id),{
        let (env,flow,activity,request)=(env.clone(),flow.clone(),activity.clone(),request.clone());
        move |s,ctx| {
            let new=s.fragment(&env,NEW);
            s.append(ctx,&flow,edge(old),"replace",new);
            s.stop(&flow,new);
            let data=json!({"flow":flow.to_string(),"agent":ctx.agent.to_string(),"old_version":old.to_string(),"new_version":new.to_string()});
            s.stage("replace",&flow,None,None,data);
            s.call(ctx,"stream.reply",vec![Value::Object(activity),Value::Object(request)]);
            new
        }
    });
    s.next(&activity);
    assert_eq!(
        s.scheduled(&activity, Service::step),
        Progress::Boundary(edge(old))
    );
    let current = s.stream.boundary(&activity).unwrap();
    assert_eq!(current.frame.registers[0], 6);
    s.stage(
        "current-iteration",
        &flow,
        None,
        None,
        json!({"flow":flow.to_string(),"version":current.edge.fragment.to_string()}),
    );
    assert_eq!(
        s.scheduled(&activity, Service::step),
        Progress::Boundary(edge(new))
    );
    let next = s.stream.boundary(&activity).unwrap();
    assert_eq!(next.frame.registers[0], 6);
    s.stage(
        "next-iteration",
        &flow,
        None,
        None,
        json!({"flow":flow.to_string(),"version":next.edge.fragment.to_string()}),
    );
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    let produced = s.read(&env, "result", 56);
    s.stage(
        "result-written",
        &result,
        None,
        None,
        json!({"flow":flow.to_string(),"region":result.to_string()}),
    );
    s.act(&reporter,None,move |s,ctx|{
        let slot=s.bind_region(&report_env,"report",&result,56);
        let BindingTarget::Region(region)=s.env.resolve(&report_env,slot).unwrap().target else{panic!("report region");};
        let bytes=s.read(&report_env,"report",56);assert_eq!(bytes,produced);
        let words:Vec<_>=bytes.chunks_exact(8).map(|w|u64::from_le_bytes(w.try_into().unwrap())).collect();
        assert_eq!(words,[6,2,6,1,3,6,1]);
        s.stage("report-read",&region.object,None,None,json!({"region":region.object.to_string(),"agent":ctx.agent.to_string(),"counts":{"A":words[1],"B":words[3]},"means":{"A":words[4],"B":words[5]}}));
    });
    s.export();
    s.end();
}
