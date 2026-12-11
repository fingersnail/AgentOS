extern crate std;

use super::*;
use agent_assembly::{Registry, RunUntilIdle};
use alloc::boxed::Box;
use iface_context::{Part, Segment};
use iface_environment::{Builtins, Interface, Parameter, Signature, TargetKind, ValueType};
use iface_event::{Attribute, Event};
use iface_kernel::{Call, KernelInterface};
use iface_model::{Chunk, ModelError, Usage};
use iface_platform::{Carriers, Clock, Entropy, PlatformError};
use iface_serial::{SerialDevice, SerialError};
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

struct Platform(AtomicU64);
impl Clock for Platform {
    fn now_ns(&self) -> u64 {
        1
    }
}
impl Entropy for Platform {
    fn fill(&self, out: &mut [u8]) -> Result<(), PlatformError> {
        for b in out.chunks_mut(8) {
            b.copy_from_slice(&self.0.fetch_add(1, Ordering::Relaxed).to_le_bytes()[..b.len()]);
        }
        Ok(())
    }
}
impl SerialDevice for Platform {
    fn write(&self, _: &[u8]) -> Result<(), SerialError> {
        Ok(())
    }
    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}
impl Carriers for Platform {
    fn dispatch(&self, _: u32, f: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        f();
        Ok(())
    }
}
fn id(kind: &str, n: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random: u128::MAX - n,
    }
}

#[derive(Default)]
struct Backend {
    results: Mutex<BTreeMap<ObjectId, iface_model::Outcome>>,
    requests: Mutex<Vec<Request>>,
    calls: Mutex<Vec<(CallContext, Call)>>,
    outcomes: Mutex<alloc::collections::VecDeque<Result<CallOutcome, CallError>>>,
    finishes: Mutex<Vec<String>>,
    completions: Mutex<Vec<Option<String>>>,
    followups: Mutex<Vec<Event>>,
    peeks: AtomicU64,
    dirty: AtomicU64,
    published: AtomicU64,
    reject_request: AtomicU64,
}
impl ModelIo for Backend {
    fn take_result(&self, _: &CallContext, request: &ObjectId) -> Option<iface_model::Outcome> {
        self.results.lock().unwrap().remove(request)
    }
    fn submit_with(&self, req: Request, _: iface_model::SubmitOptions) -> Result<ObjectId, ModelError> {
        let mut requests = self.requests.lock().unwrap();
        if self.reject_request.load(Ordering::Relaxed) == requests.len() as u64 + 1 {
            return Err(ModelError::Transport);
        }
        requests.push(req);
        Ok(id("req", requests.len() as u128))
    }
    fn cancel(&self, _: &ObjectId) -> Result<(), ModelError> {
        Ok(())
    }
}
impl KernelInterface for Backend {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        self.calls.lock().unwrap().push((caller.clone(), call));
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(CallOutcome::Returned(vec![])))
    }
}
impl Observer for Backend {
    fn complete_tool(
        &self,
        _: &CallContext,
        _: &ObjectId,
        kernel: Option<&str>,
        result: Result<Vec<Value>, CallError>,
    ) -> Result<Vec<Value>, CallError> {
        self.completions
            .lock()
            .unwrap()
            .push(kernel.map(String::from));
        result
    }
    fn dirty_step(&self, _: &ObjectId) {
        self.dirty.fetch_add(1, Ordering::Relaxed);
    }
    fn snapshot_published(&self, _: &ObjectId) {
        self.published.fetch_add(1, Ordering::Relaxed);
    }
    fn followups(&self, _: &CallContext, _: &ObjectId) -> Result<Vec<Event>, String> {
        self.peeks.fetch_add(1, Ordering::Relaxed);
        Ok(self.followups.lock().unwrap().clone())
    }
    fn acknowledge_followups(&self, _: &CallContext, events: &[Event]) {
        let mut pending = self.followups.lock().unwrap();
        assert!(pending.starts_with(events));
        pending.drain(..events.len());
    }
    fn observe(&self, _: &CallContext, _: &ObjectId, n: Notice<'_>) -> Result<(), String> {
        if let Notice::Finished(text) = n {
            self.finishes.lock().unwrap().push(text.into());
        }
        Ok(())
    }
}
pub(super) fn wake_start(environment: &ObjectId) -> iface_activity::Start {
    iface_activity::Start {
        agent: id("agent", 1),
        program: iface_object::ObjectVersion {
            id: id("program", 1),
            version: 1,
        },
        environment: environment.clone(),
        input: None,
        cause: None,
        parent: None,
        resume: iface_activity::ResumeState::System {
            step: 0,
            saved: Vec::new(),
        },
    }
}
fn wake(r: &Registry, environment: &ObjectId) -> ObjectId {
    r.require::<Arc<dyn Activities>>()
        .create_with_attachment(
            wake_start(environment),
            Arc::new(iface_harness::TurnSlot::default()),
        )
        .unwrap()
}

pub(super) fn test_registry() -> Registry {
    let mut r = Registry::default();
    let p = Arc::new(Platform(100.into()));
    r.provide::<Arc<dyn Clock>>(p.clone());
    r.provide::<Arc<dyn Entropy>>(p.clone());
    r.provide::<Arc<dyn SerialDevice>>(p.clone());
    r.provide::<Arc<dyn Carriers>>(p);
    r.provide(RunUntilIdle(|| {}));
    agent_services::install(&mut r);
    agent_env::install(&mut r);
    r
}

struct Fixture {
    backend: Arc<Backend>,
    r: Registry,
    input: Input,
}
impl Fixture {
    fn new() -> Self {
        let r = test_registry();
        let env = r.require::<Arc<dyn Environments>>();
        let backend = Arc::new(Backend::default());
        let catalog = r.require::<Arc<dyn Builtins>>();
        catalog
            .register_call("bound", Signature::new(vec![], vec![]), backend.clone())
            .unwrap();
        let send = Signature::new(
            vec![
                Parameter::new("to", ValueType::Object),
                Parameter::new("body", ValueType::Text),
            ],
            vec![],
        );
        catalog
            .register_call("test.send", send.clone(), backend.clone())
            .unwrap();
        let environment = env.create().unwrap();
        env.bind(
            &environment,
            env.find(&environment, iface_kernel::AGENT_SEND).unwrap(),
            Target::Interface(Interface {
                signature: send,
                implementor: Implementor::Kernel { name: "test.send".into() },
            }),
        )
        .unwrap();
        let slot = env
            .declare(&environment, "local.alias", TargetKind::Interface, None)
            .unwrap();
        env.bind_documented(
            &environment,
            slot,
            Target::Interface(Interface {
                signature: Signature {
                    parameters: vec![],
                    returns: vec![],
                },
                implementor: Implementor::Kernel { name: "bound".into() },
            }),
            Some(iface_environment::CallDoc {
                description: "description".into(),
                parameters: vec![],
            }),
        )
        .unwrap();
        env.boundary(&environment).unwrap();
        let caller = CallContext {
            agent: id("agent", 1),
            activity: wake(&r, &environment),
        };
        let context = r
            .require::<Arc<dyn Contexts>>()
            .create(SegmentKind::System)
            .unwrap();
        let input = Input {
            caller,
            context,
            environment,
            results: vec![],
            events: vec![Event {
                id: id("event", 2),
                kind: "wake".into(),
                source: id("agent", 9),
                related: vec![],
                time_ns: 8,
                cause: None,
                attributes: vec![],
                content: Value::Text(r#"{"summary":"用户问题"}"#.into()),
            }],
        };
        Self { r, input, backend }
    }
    fn harness(&self) -> ModelHarness {
        let env = self.r.require::<Arc<dyn Environments>>().clone();
        let mut config = Config::new("mock".into());
        config.reply_to_sender = true;
        ModelHarness::new(
            Services {
                activities: Arc::clone(self.r.require()),
                model: self.backend.clone(),
                environments: env.clone(),
                contexts: self.r.require::<Arc<dyn Contexts>>().clone(),
            },
            config,
            self.backend.clone(),
        )
        .with_objects(Arc::clone(self.r.require()))
    }
    fn model_reply(&self, round: u128, mut chunks: Vec<Chunk>) -> Input {
        chunks.push(Chunk::Finished(Usage::default().into()));
        self.model_outcome(round, Ok(chunks))
    }
    fn model_outcome(&self, round: u128, outcome: iface_model::Outcome) -> Input {
        self.backend.results.lock().unwrap().insert(id("req", round), outcome);
        Input {
            events: vec![],
            results: vec![Reply::Model {
                request: id("req", round),
            }],
            ..self.input.clone()
        }
    }
}
fn tool(call_id: &str) -> Chunk {
    Chunk::Tool {
        id: call_id.into(),
        call: Call {
            name: "local.alias".into(),
            arguments: vec![],
        },
    }
}

struct UnexpectedCarrier;

#[test]
fn parallel_failed_lookups_use_one_recovery_round() {
    let f = Fixture::new();
    let mut h = f.harness();
    h.config.max_consecutive_errors = 2;
    h.step(f.input.clone()).unwrap();
    for round in 1..=2 {
        let misses = (0..4)
            .map(|i| Chunk::InvalidTool {
                id: format!("lookup-{round}-{i}"),
                name: "unknown".into(),
                arguments: "{}".into(),
            })
            .chain(core::iter::once(Chunk::Finished(
                Usage::default().into(),
            )))
            .collect();
        let step = h.step(f.model_outcome(round, Ok(misses)));
        if round == 1 {
            assert_eq!(
                step.unwrap().continuation,
                Continuation::Wait(WaitCondition::Model(id("req", 2)))
            );
        } else {
            assert!(step.unwrap_err().contains("consecutive tool failure limit"));
        }
    }
}
impl ToolDispatch for UnexpectedCarrier {
    fn submit(&self, _: &ObjectId, _: ToolOperation) -> Result<CallOutcome, CallError> {
        panic!("a short kernel interface should run on the calling activity")
    }
}

#[test]
fn two_calls_resume_in_order_after_an_interface_reply() {
    let f = Fixture::new();
    let h = f.harness().with_dispatch(Arc::new(UnexpectedCarrier));
    assert_eq!(
        h.step(f.input.clone()).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 1)))
    );
    let contexts = f.r.require::<Arc<dyn Contexts>>();
    let user = contexts.view(&f.input.context, &[1]).unwrap();
    let Segment::Sealed { hash, .. } = user.segments[0] else {
        panic!()
    };
    assert_eq!(
        contexts.resolve(hash).unwrap().parts,
        [Part::Text("用户问题".into())]
    );
    assert_eq!(
        f.backend.requests.lock().unwrap()[0]
            .tools
            .iter()
            .find(|t| t.name == "local.alias")
            .unwrap()
            .description,
        "description"
    );
    let pending = id("rpc", 9);
    f.backend.outcomes.lock().unwrap().extend([
        Ok(CallOutcome::Pending(pending.clone())),
        Err(CallError::InvalidArguments),
    ]);
    let wait = Continuation::Wait(WaitCondition::InterfaceReply(pending.clone()));
    assert_eq!(
        h.step(f.model_reply(1, vec![tool("first"), tool("second")]))
            .unwrap()
            .continuation,
        wait
    );
    assert_eq!(h.step(f.model_reply(3, vec![])).unwrap().continuation, wait);
    let resumed = Input {
        events: vec![],
        results: vec![Reply::Interface {
            request: pending,
            result: Ok(CallOutcome::Returned(vec![Value::U64(42)])),
        }],
        ..f.input.clone()
    };
    assert_eq!(
        h.step(resumed).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 2)))
    );
    let view = contexts.view(&f.input.context, &[3, 4]).unwrap();
    for (seg, (id, content)) in view
        .segments
        .iter()
        .zip([("first", "[42]"), ("second", "InvalidArguments")])
    {
        let Segment::Sealed {
            kind: SegmentKind::Tool,
            hash,
        } = seg
        else {
            panic!()
        };
        let parts = contexts.resolve(*hash).unwrap().parts;
        let [Part::Bytes(b)] = parts.as_slice() else {
            panic!()
        };
        let j: serde_json::Value = serde_json::from_slice(b).unwrap();
        assert_eq!(j["tool_call_id"], id);
        assert!(j["content"].as_str().unwrap().contains(content));
    }
    assert_eq!(
        h.step(f.model_reply(2, vec![Chunk::Text("完成".into())]))
            .unwrap()
            .continuation,
        Continuation::Finished
    );
    assert_eq!(
        *f.backend.completions.lock().unwrap(),
        [Some("bound".into()), Some("bound".into())]
    );
    let calls = f.backend.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (caller, call) in &calls[..2] {
        assert_eq!(caller, &f.input.caller);
        assert_eq!(call.name, "bound");
    }
    assert_eq!(
        calls[2].1.arguments,
        [Value::Object(id("agent", 9)), Value::Text("完成".into())]
    );
}

#[test]
fn independent_wakes_resume_their_own_transcripts() {
    let f = Fixture::new();
    let mut h = f.harness();
    h.config.fork_per_activity = true;
    h.step(f.input.clone()).unwrap();
    let mut second = f.input.clone();
    second.caller.activity = wake(&f.r, &second.environment);
    second.events[0].content = Value::Text("second delegation".into());
    assert_eq!(
        h.step(second.clone()).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 2)))
    );
    {
        let requests = f.backend.requests.lock().unwrap();
        assert_ne!(requests[0].context.context, requests[1].context.context);
        assert!(
            requests
                .iter()
                .all(|r| r.context.context != f.input.context)
        );
    }
    let mut reply = f.model_reply(2, vec![Chunk::Text("two".into())]);
    reply.caller = second.caller;
    assert_eq!(h.step(reply).unwrap().continuation, Continuation::Finished);
    assert_eq!(
        h.step(f.model_reply(1, vec![Chunk::Text("one".into())]))
            .unwrap()
            .continuation,
        Continuation::Finished
    );
}

#[test]
fn batched_wakes_preserve_order_and_reply_to_each_origin() {
    let f = Fixture::new();
    let h = f.harness();
    assert!(h.supports_event_batch());
    let mut input = f.input.clone();
    let mut second = input.events[0].clone();
    second.content = Value::Bytes(br#"{"summary":"second"}"#.to_vec());
    let mut third = second.clone();
    third.source = id("agent", 10);
    third.content = Value::Bytes(br#"{"summary":"third"}"#.to_vec());
    input.events.extend([second, third]);
    h.step(input).unwrap();
    let contexts = f.r.require::<Arc<dyn Contexts>>();
    let user = contexts.view(&f.input.context, &[1]).unwrap();
    let Segment::Sealed { hash, .. } = user.segments[0] else {
        panic!()
    };
    assert_eq!(
        contexts.resolve(hash).unwrap().parts,
        [Part::Text("用户问题\nsecond".into())]
    );
    assert_eq!(
        h.step(f.model_reply(1, vec![Chunk::Text("first reply".into())]))
            .unwrap()
            .continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 2)))
    );
    assert_eq!(
        h.step(f.model_reply(2, vec![Chunk::Text("next reply".into())]))
            .unwrap()
            .continuation,
        Continuation::Finished
    );
    let calls = f.backend.calls.lock().unwrap();
    assert_eq!(
        calls[0].1.arguments,
        [
            Value::Object(id("agent", 9)),
            Value::Text("first reply".into())
        ]
    );
    assert_eq!(
        calls[1].1.arguments,
        [
            Value::Object(id("agent", 10)),
            Value::Text("next reply".into())
        ]
    );
}

#[test]
fn only_changed_steps_replace_the_public_snapshot() {
    let f = Fixture::new();
    let h = f.harness();
    let counts = || {
        (
            f.backend.dirty.load(Ordering::Relaxed),
            f.backend.published.load(Ordering::Relaxed),
        )
    };
    h.step(f.input.clone()).unwrap();
    let slot = h.slot(&f.input.caller.activity).unwrap();
    let waiting = slot.load().unwrap();
    assert_eq!(counts(), (1, 1));
    h.step(f.input.clone()).unwrap();
    assert!(Arc::ptr_eq(&waiting, &slot.load().unwrap()));
    assert_eq!(counts(), (1, 1));
    h.step(f.model_reply(1, vec![Chunk::Text("done".into())]))
        .unwrap();
    let complete = slot.load().unwrap();
    assert!(!Arc::ptr_eq(&waiting, &complete));
    assert_eq!(counts(), (2, 2));
    h.step(f.input.clone()).unwrap();
    assert!(Arc::ptr_eq(&complete, &slot.load().unwrap()));
    assert_eq!(counts(), (2, 2));
}

#[test]
fn writer_reservation_protects_a_first_step_before_publication() {
    let f = Fixture::new();
    let h = f.harness();
    let owner = h.slot(&f.input.caller.activity).unwrap();
    owner.stepping.store(true, Ordering::Release);
    owner.claim(&f.input.context);
    let mut second = f.input.clone();
    second.caller.activity = wake(&f.r, &second.environment);
    assert!(owner.load().is_none());
    assert_eq!(
        h.step(second).unwrap().continuation,
        Continuation::Wait(WaitCondition::Activity(f.input.caller.activity.clone()))
    );
    assert!(f.backend.requests.lock().unwrap().is_empty());
    owner.release(&f.input.context);
    owner.stepping.store(false, Ordering::Release);
}

#[test]
fn shared_context_waits_and_preserves_each_wake() {
    let f = Fixture::new();
    let h = f.harness();
    h.step(f.input.clone()).unwrap();
    let mut second = f.input.clone();
    second.caller.activity = wake(&f.r, &second.environment);
    second.events[0].content = Value::Text(r#"{"summary":"第二次唤醒"}"#.into());
    assert_eq!(
        h.step(second.clone()).unwrap().continuation,
        Continuation::Wait(WaitCondition::Activity(f.input.caller.activity.clone()))
    );
    h.step(f.model_reply(1, vec![Chunk::Text("one".into())]))
        .unwrap();
    second.events.clear();
    assert_eq!(
        h.step(second).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 2)))
    );
    let requests = f.backend.requests.lock().unwrap();
    assert!(requests[1].context.segments.iter().any(|segment| {
        match segment {
            Segment::Sealed { hash, .. } => {
                f.r.require::<Arc<dyn Contexts>>()
                    .resolve(*hash)
                    .unwrap()
                    .parts
                    == [Part::Text("第二次唤醒".into())]
            }
            _ => false,
        }
    }));
    assert_eq!(
        h.step(f.input.clone()).unwrap().continuation,
        Continuation::Finished
    );
}

#[test]
fn output_limit_keeps_the_turn_and_caps_consecutive_retries() {
    let f = Fixture::new();
    let mut h = f.harness();
    h.config.max_consecutive_errors = 2;
    h.step(f.input.clone()).unwrap();
    let limit = |round| f.model_outcome(round, Err(ModelError::OutputLimit));
    assert_eq!(
        h.step(limit(1)).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(id("req", 2)))
    );
    assert!(f.backend.calls.lock().unwrap().is_empty());
    let contexts = f.r.require::<Arc<dyn Contexts>>();
    let prompts = f.backend.requests.lock().unwrap();
    assert!(prompts[1].context.segments.iter().any(|s| {
        match s {
            Segment::Sealed { hash, .. } => contexts
                .resolve(*hash)
                .unwrap()
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text(text)
                    if text == "The previous model response reached its output limit.")),
            _ => false,
        }
    }));
    drop(prompts);
    assert!(h.step(limit(2)).unwrap_err().contains("OutputLimit"));
}

#[test]
fn truncated_turn_continues_with_only_its_executed_tool_results() {
    for offer_tools in [false, true] {
        let f = Fixture::new();
        let mut h = f.harness();
        h.config.offer_tools = offer_tools;
        h.config.reply_to_sender = false;
        h.step(f.input.clone()).unwrap();
        let mut round = 1;
        if offer_tools {
            h.step(f.model_reply(round, vec![tool("counted")])).unwrap();
            round += 1;
        }
        let cut = Chunk::Finished(iface_model::Finished {
            reason: iface_model::FinishReason::Length,
            usage: Usage::default(),
        });
        let reply = f.model_outcome(round, Ok(vec![tool("unfinished"), cut]));
        assert_eq!(
            h.step(reply).unwrap().continuation,
            Continuation::Wait(WaitCondition::Model(id("req", round + 1)))
        );
        let contexts = f.r.require::<Arc<dyn Contexts>>();
        let requests = f.backend.requests.lock().unwrap();
        let retry = requests.last().unwrap();
        let results: Vec<_> = retry
            .context
            .segments
            .iter()
            .filter_map(|segment| match segment {
                Segment::Sealed {
                    kind: SegmentKind::Tool,
                    hash,
                } => {
                    let body = contexts.resolve(*hash).unwrap();
                    let [Part::Bytes(bytes)] = body.parts.as_slice() else {
                        panic!("missing tool receipt")
                    };
                    Some(serde_json::from_slice::<serde_json::Value>(bytes).unwrap())
                }
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), usize::from(offer_tools));
        if offer_tools {
            assert_eq!(results[0]["tool_call_id"], "counted");
            assert_eq!(results[0]["content"], context::result_text(&[]));
        } else {
            assert!(retry.tools.is_empty());
        }
        drop(requests);
        assert_eq!(
            h.step(f.model_reply(round + 1, vec![Chunk::Text("Seven".into())]))
                .unwrap()
                .continuation,
            Continuation::Finished
        );
        assert_eq!(
            f.backend.calls.lock().unwrap().len(),
            usize::from(offer_tools)
        );
    }
}

#[test]
fn summary_fallback_and_per_wake_limits() {
    let f = Fixture::new();
    let mut e = f.input.events[0].clone();
    e.attributes.push(Attribute {
        name: "summary".into(),
        value: Value::Text("snapshot".into()),
    });
    e.content = Value::Bytes(br#"{"summary":"from content"}"#.to_vec());
    assert_eq!(context::summary(&e), "from content");
    e.content = Value::Unit;
    assert!(context::summary(&e).starts_with("wake from agent_"));
    assert!(context::summary(&e).contains("snapshot"));
    e.attributes.clear();
    e.content = Value::Text("detail".into());
    let rendered = context::summary(&e);
    for word in ["wake", "agent_", "detail"] {
        assert!(rendered.contains(word));
    }
    let mut h = f.harness();
    h.config.max_rounds = Some(1);
    h.step(f.input.clone()).unwrap();
    assert!(
        h.step(f.model_reply(1, vec![tool("a")]))
            .unwrap_err()
            .contains("round limit")
    );
    let f = Fixture::new();
    let mut h = f.harness();
    h.config.max_consecutive_errors = 1;
    h.step(f.input.clone()).unwrap();
    let failed = f.model_outcome(1, Ok(vec![
        Chunk::InvalidTool {
            id: "bad".into(),
            name: "other".into(),
            arguments: "{}".into(),
        },
        Chunk::Finished(Usage::default().into()),
    ]));
    assert!(
        h.step(failed)
            .unwrap_err()
            .contains("failure limit")
    );
    assert!(f.backend.calls.lock().unwrap().is_empty());
}

#[test]
fn queued_wake_rechecks_its_delegation_after_the_previous_writer_fails() {
    use core::sync::atomic::{AtomicBool, Ordering};
    struct Failed(AtomicBool);
    impl Observer for Failed {
        fn accepts_wake(&self, _: &CallContext, _: &ObjectId) -> Result<bool, String> {
            Ok(!self.0.load(Ordering::Acquire))
        }
        fn observe(&self, _: &CallContext, _: &ObjectId, notice: Notice<'_>) -> Result<(), String> {
            if matches!(notice, Notice::Failed(_)) {
                self.0.store(true, Ordering::Release);
            }
            Ok(())
        }
    }
    let f = Fixture::new();
    let mut h = f.harness();
    h.observer = Arc::new(Failed(AtomicBool::new(false)));
    h.step(f.input.clone()).unwrap();
    let mut late = f.input.clone();
    late.caller.activity = wake(&f.r, &late.environment);
    assert_eq!(
        h.step(late.clone()).unwrap().continuation,
        Continuation::Wait(WaitCondition::Activity(f.input.caller.activity.clone()))
    );
    assert!(h.step(f.model_outcome(1, Err(ModelError::InvalidResponse))).is_err());
    late.events.clear();
    assert_eq!(
        h.step(late.clone()).unwrap().continuation,
        Continuation::Finished
    );
    assert_eq!(h.step(late).unwrap().continuation, Continuation::Finished);
    assert_eq!(f.backend.requests.lock().unwrap().len(), 1);
}

#[test]
fn admission_on_one_context_leaves_other_contexts_available() {
    use std::{sync::mpsc, thread, time::Duration};
    let first = id("context", 91);
    let other = id("context", 92);
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            admission::with(&first, move || {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            })
        });
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let (done, completed) = mpsc::channel();
        scope.spawn(|| admission::with(&other, move || done.send(()).unwrap()));
        completed.recv_timeout(Duration::from_secs(10)).unwrap();
        release.send(()).unwrap();
    });
}

#[test]
fn attached_turns_release_on_completion_and_cancelled_writers_yield_admission() {
    let f = Fixture::new();
    let h = f.harness();
    let activities = &h.services.activities;
    let mut external = f.input.clone();
    external.caller.activity = activities
        .create(wake_start(&external.environment))
        .unwrap();
    assert!(h.step(external.clone()).unwrap_err().contains("TurnSlot"));
    external.caller.activity = wake(&f.r, &external.environment);
    h.step(external.clone()).unwrap();
    let mut reply = f.model_reply(1, vec![Chunk::Text("finished".into())]);
    reply.caller = external.caller.clone();
    assert_eq!(h.step(reply).unwrap().continuation, Continuation::Finished);

    external.caller.activity = wake(&f.r, &external.environment);
    h.step(external.clone()).unwrap();
    assert_eq!(
        h.step(f.input.clone()).unwrap().continuation,
        Continuation::Wait(WaitCondition::Activity(external.caller.activity.clone()))
    );
    activities.cancel(&external.caller.activity).unwrap();
    let mut resume = f.input.clone();
    resume.events.clear();
    assert!(matches!(
        h.step(resume).unwrap().continuation,
        Continuation::Wait(WaitCondition::Model(_))
    ));
    let store = f.r.require::<Arc<dyn iface_object::ObjectStore>>();
    for kind in ["model-harness-turn", "model-context-writer"] {
        assert!(store.list(kind).unwrap().is_empty());
    }
}

#[test]
fn terminal_retry_preserves_cancellation() {
    let f = Fixture::new();
    let h = f.harness();
    h.step(f.input.clone()).unwrap();
    h.services
        .activities
        .cancel(&f.input.caller.activity)
        .unwrap();
    assert!(h.step(f.input.clone()).unwrap_err().contains("cancelled"));
    assert_eq!(f.backend.requests.lock().unwrap().len(), 1);
}

#[test]
fn forked_turns_release_their_own_context_on_reply_failure_or_abandonment() {
    for exit in ["reply", "empty", "abandoned"] {
        let f = Fixture::new();
        let mut h = f.harness();
        h.config.fork_per_activity = true;
        h.config.offer_tools = false;
        h.step(f.input.clone()).unwrap();
        let first = f.backend.requests.lock().unwrap()[0].clone();
        assert!(first.tools.is_empty());
        let fork = first.context.context;
        assert_ne!(fork, f.input.context);
        let contexts = f.r.require::<Arc<dyn Contexts>>();
        assert!(contexts.snapshot(&fork).is_ok());
        match exit {
            "reply" => {
                let result = h
                    .step(f.model_reply(1, vec![Chunk::Text("完成".into())]))
                    .unwrap();
                assert_eq!(result.continuation, Continuation::Finished);
            }
            "empty" => {
                assert!(
                    h.step(f.model_reply(1, vec![Chunk::Text(" \n\t".into())]))
                        .is_err()
                );
                assert!(f.backend.finishes.lock().unwrap().is_empty());
                assert!(f.backend.calls.lock().unwrap().is_empty());
            }
            _ => {
                let activities = &h.services.activities;
                activities.cancel(&f.input.caller.activity).unwrap();
                activities
                    .release(&f.input.caller.activity, iface_activity::ReleaseWhen::Now)
                    .unwrap();
                drop(h);
            }
        }
        assert!(contexts.snapshot(&fork).is_err(), "{exit}");
        assert!(contexts.snapshot(&f.input.context).is_ok());
    }
}

#[test]
fn followups_are_acknowledged_only_after_the_next_request_is_submitted() {
    for (max_rounds, reject_second) in [(1, false), (2, true), (2, false)] {
        let f = Fixture::new();
        let mut h = f.harness();
        h.config.max_rounds = Some(max_rounds);
        if reject_second {
            f.backend.reject_request.store(2, Ordering::Relaxed);
        }
        h.step(f.input.clone()).unwrap();
        f.backend
            .followups
            .lock()
            .unwrap()
            .extend(f.input.events.clone());
        let result = h.step(f.model_reply(1, vec![tool("call")]));
        let failed = max_rounds == 1 || reject_second;
        assert_eq!(result.is_err(), failed);
        assert_eq!(
            f.backend.peeks.load(Ordering::Relaxed),
            u64::from(max_rounds == 2)
        );
        assert_eq!(
            f.backend.followups.lock().unwrap().len(),
            usize::from(failed)
        );
    }
}

#[test]
fn worker_with_no_round_budget_finishes_after_its_sixty_fifth_tool_call() {
    let f = Fixture::new();
    let mut h = f.harness();
    h.config.max_rounds = None;
    h.step(f.input.clone()).unwrap();
    for round in 1..=65 {
        h.step(f.model_reply(round, vec![tool(&format!("call-{round}"))]))
            .unwrap();
    }
    assert_eq!(f.backend.calls.lock().unwrap().len(), 65);
    h.step(f.model_reply(66, vec![Chunk::Text("complete".into())]))
        .unwrap();
    assert_eq!(f.backend.requests.lock().unwrap().len(), 66);
    assert_eq!(f.backend.finishes.lock().unwrap().as_slice(), ["complete"]);
}

#[test]
fn oversized_model_call_preserves_its_small_tool_reply() {
    let f = Fixture::new();
    let contexts = f.r.require::<Arc<dyn Contexts>>().as_ref();
    let id = &f.input.context;
    context::wake_text(contexts, id, "run the command".into()).unwrap();
    let call = serde_json::json!({"id":"shell-1", "arguments":{"command":"x".repeat(2048)}});
    contexts
        .append(id, Part::Bytes(serde_json::to_vec(&call).unwrap()))
        .unwrap();
    let reply = r#"{"state":"completed","exit_code":0,"total_bytes":0,"text":""}"#;
    context::tool_result(contexts, id, "shell-1", reply).unwrap();
    let reply_hash = contexts.seal(id, SegmentKind::Model).unwrap();
    let (view, _pin) = context::window_view(contexts, id, Some(512)).unwrap();
    assert!(view.segments.iter().any(|s| matches!(
        s, Segment::Sealed { kind: SegmentKind::Tool, hash } if *hash == reply_hash
    )));
}

#[test]
fn oversized_tool_result_keeps_call_id_and_pinned_transcript() {
    let f = Fixture::new();
    let contexts = f.r.require::<Arc<dyn Contexts>>().as_ref();
    let id = &f.input.context;
    context::wake_text(contexts, id, "request".into()).unwrap();
    let original = "哈".repeat(10000);
    context::tool_result(contexts, id, "call-1", &original).unwrap();
    let hash = contexts.seal(id, SegmentKind::Model).unwrap();
    let (view, _pin) = context::window_view(contexts, id, Some(512)).unwrap();
    let result = view
        .segments
        .iter()
        .find_map(|s| match s {
            Segment::Open(body) if body.kind == SegmentKind::Tool => Some(body),
            _ => None,
        })
        .unwrap();
    let [Part::Bytes(bytes)] = result.parts.as_slice() else {
        panic!("expected tool message")
    };
    let message: serde_json::Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(message["tool_call_id"], "call-1");
    assert!(bytes.len() <= 512);
    assert!(
        message["content"]
            .as_str()
            .unwrap()
            .contains("30000 bytes total")
    );
    let source = contexts.read_sealed(hash).unwrap();
    let [Part::Bytes(raw)] = source.body.parts.as_slice() else {
        panic!("expected original")
    };
    let stored: serde_json::Value = serde_json::from_slice(raw).unwrap();
    assert_eq!(stored["content"], original);
}
