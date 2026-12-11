//! A burst of distinct registered callers through the ordinary model service.
//! Prepare their contexts before the timed interval. Keep the observer out of
//! the transport, where it could otherwise change pooling or TLS identity.
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_runtime::{AgentSpec, Runtime};
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_context::{ContextView, Contexts, OpenSegment, Part, Segment, SegmentKind};
use iface_environment::Environments;
use iface_kernel::CallContext;
use iface_model::{ModelControl, ModelError, ModelIo, Request, Chunk};
use iface_object::{ObjectId, Objects};
use iface_platform::{BootConfig, Clock, Locked, MechanismSwitches};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;

struct Observation {
    clock: Arc<dyn Clock>,
    finished: VecDeque<(u64, u64)>,
}
static OBS: ThreadLock<Option<Observation>> = ThreadLock::new(None);
fn mark(kind: &'static str, key: u64, _: u64) {
    if matches!(kind, "model.completed" | "model.failed") {
        OBS.with(|slot| {
            let observation = slot.as_mut().expect("active model-load run");
            observation
                .finished
                .push_back((key, observation.clock.now_ns()));
        });
    }
}

struct Caller {
    owner: CallContext,
    context: ObjectId,
    sequence: usize,
}
impl Caller {
    fn request(&self, model: &str) -> Request {
        Request {
            caller: self.owner.clone(),
            model: model.into(),
            parameters: vec![],
            tools: vec![],
            context: ContextView {
                context: self.context.clone(),
                segments: vec![Segment::Open(OpenSegment {
                    kind: SegmentKind::User,
                    parts: vec![Part::Text(format!("model-load {}", self.sequence))],
                })],
            },
        }
    }
}

struct LoadProgram {
    io: Arc<dyn ModelIo>,
    model: String,
}
impl LoadProgram {
    fn submit(&self, caller: &Caller) -> Result<ObjectId, ModelError> {
        self.io.submit(caller.request(&self.model))
    }
}
impl iface_harness::Harness for LoadProgram {
    fn step(&self, input: iface_harness::Input) -> Result<iface_harness::Step, String> {
        use iface_harness::{Continuation, Step};
        let continuation = match input.events.first().map(|e| &e.content) {
            Some(iface_kernel::Value::U64(n)) => {
                let id = self
                    .submit(&Caller {
                        owner: input.caller,
                        context: input.context,
                        sequence: *n as usize,
                    })
                    .map_err(crate::err)?;
                Continuation::Wait(iface_activity::WaitCondition::Model(id))
            }
            _ => Continuation::Finished,
        };
        Ok(Step {
            calls: vec![],
            continuation,
        })
    }
}

fn callers(r: &Registry, n: usize, harness: Arc<LoadProgram>) -> Vec<Caller> {
    use iface_activity::{Activities, ResumeState, Start};
    let contexts = r.require::<Arc<dyn Contexts>>();
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let program = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin("model.load".into()),
            interfaces: vec![],
            origin: None,
            previous: None,
        })
        .unwrap();
    let runtime = r.require::<Arc<Runtime>>();
    runtime.register_harness(&program, harness).unwrap();
    let activities = r.require::<Arc<dyn Activities>>();
    let mut callers = Vec::with_capacity(n);
    for first in (0..n).step_by(64) {
        r.require::<Arc<dyn Objects>>()
            .try_batch_changes(&mut || {
                for sequence in first..(first + 64).min(n) {
                    let context = contexts.create(SegmentKind::Model).unwrap();
                    let agent = runtime
                        .create(AgentSpec {
                            program: program.clone(),
                            context: context.clone(),
                            environment: env.clone(),
                            private: vec![],
                        })
                        .unwrap();
                    let activity = activities
                        .create(Start {
                            agent: agent.clone(),
                            program: program.clone(),
                            environment: env.clone(),
                            input: None,
                            cause: None,
                            parent: None,
                            resume: ResumeState::System {
                                step: 0,
                                saved: vec![],
                            },
                        })
                        .unwrap();
                    callers.push(Caller {
                        owner: CallContext {
                            agent,
                            activity,
                        },
                        context,
                        sequence,
                    });
                }
            })
            .unwrap();
    }
    callers
}

fn percentile(rows: &mut [u64], percent: usize) -> u64 {
    rows.sort_unstable();
    rows[(rows.len() * percent).div_ceil(100) - 1]
}

pub(super) fn run(r: &Registry) {
    let cfg = r.require::<Arc<dyn BootConfig>>();
    let n: usize = cfg.get("LOAD_AGENTS").unwrap_or("1").parse().unwrap();
    assert!((1..=10_000).contains(&n));
    let tokens: usize = cfg.get("LOAD_TOKENS").unwrap_or("24").parse().unwrap();
    let clock: Arc<dyn Clock> = Arc::clone(r.require());
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let (model, _) = web_agent_assembly::configured_model(r).expect("configured model");
    // One driver owns poll during the experiment so every submit belongs to
    // the same burst. Network, TLS, context updates and result ownership use
    // the installed providers. Idle transport turns yield to device work.
    let scheduler =
        agent_model::manual_driver(r, ThreadLock::new, agent_base::smp::current, mark, false);
    assert!(
        r.require::<Arc<dyn MechanismSwitches>>()
            .enabled(iface_platform::parameters::MODEL_IO)
            .unwrap(),
        "model-load measures queued model I/O"
    );
    let scheduler = Arc::new(scheduler);
    let harness = Arc::new(LoadProgram {
        io: scheduler.clone(),
        model,
    });
    let callers = callers(r, n, harness.clone());
    OBS.with(|s| {
        *s = Some(Observation {
            clock: clock.clone(),
            finished: VecDeque::with_capacity(n),
        })
    });
    let mut pending = BTreeMap::new();
    let mut starts = vec![0; n];
    let mut times = Vec::with_capacity(n);
    let mut rejected = 0;
    serial.write(b"model-load begin\n").unwrap();
    agent_base::carriers::idle_until(|| serial.try_read().unwrap().is_some());
    let begin = clock.now_ns();
    for caller in &callers {
        starts[caller.sequence] = clock.now_ns();
        match harness.submit(caller) {
            Ok(id) => {
                assert!(pending.insert(id.random as u64, (id, caller)).is_none());
            }
            Err(ModelError::QueueFull) => rejected += 1,
            Err(e) => panic!("load admission {e:?}"),
        }
    }
    let admitted = pending.len();
    while !pending.is_empty() {
        if let Some((key, finish)) = OBS.with(|s| s.as_mut().unwrap().finished.pop_front()) {
            let (id, caller) = pending.remove(&key).unwrap();
            let chunks = scheduler
                .take_result(&caller.owner, &id)
                .expect("recipient result")
                .expect("model completion");
            let mut text = String::new();
            for chunk in chunks {
                if let Chunk::Text(delta) = chunk {
                    text.push_str(&delta);
                }
            }
            assert_eq!(
                text,
                format!("{}{}", caller.sequence, ".".repeat(tokens - 1))
            );
            let usage = scheduler.usage(&caller.owner.agent);
            assert_eq!(
                (usage.input_tokens, usage.output_tokens),
                (1, tokens as u64)
            );
            times.push(finish - starts[caller.sequence]);
            if times.len() % 512 == 0 {
                serial
                    .write(format!("model-load progress {}/{}\n", times.len(), n).as_bytes())
                    .unwrap();
            }
        } else if !scheduler.poll().unwrap() {
            agent_base::carriers::yield_now();
        }
    }
    let elapsed = clock.now_ns() - begin;
    serial.write(b"model-load end\n").unwrap();
    agent_base::carriers::idle_until(|| serial.try_read().unwrap().is_some());
    OBS.with(Option::take);
    let counters = scheduler.counters();
    let result = serde_json::json!({"n":n,"admitted":admitted,"rejected":rejected,"completed":times.len(),
        "elapsed_ns":elapsed,"output_tokens":times.len()*tokens,"connections":counters.connections,
        "handshakes":counters.tls_handshakes,"requests_sent":counters.model_io_requests+counters.direct_requests,
        "latency_p50_ns":percentile(&mut times,50),"latency_p99_ns":percentile(&mut times,99)});
    serial
        .write(format!("model-load result {result}\nmodel-load: ok\n").as_bytes())
        .unwrap();
}
