//! Exercise the dispatcher with production subscriptions, wake activities and child computations.
use agent_assembly::Registry;
use agent_base::{machine::print, sync::ThreadLock};
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, WaitCondition};
use iface_environment::{Builtins, Environments};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::{Call, CallContext, CallOutcome, KernelInterface, Value};
use iface_object::ObjectId;
use iface_platform::{BootFiles, Carriers, Clock, Entropy, Locked};
use iface_stream::ProgramStreams;
use serde::{Deserialize, Serialize};
use stream::InstalledStreamRuntime as Streams;

const ARRIVAL: &str = "bench.d68.arrival";
const OUTPUT: &str = "bench.d68.output";

#[derive(Deserialize)]
struct Plan {
    nodes: usize,
    edges: Vec<[usize; 2]>,
    #[serde(default)]
    ranking_edges: Vec<[usize; 2]>,
    roots: Vec<Vec<usize>>,
    iterations: u64,
    engine: String,
    wave_us: u64,
}

#[derive(Serialize)]
struct Job {
    node: usize,
    wave: u64,
    published: u64,
    entered: u64,
    finished: u64,
}

fn invoke(
    api: &dyn KernelInterface,
    ctx: &CallContext,
    name: &str,
    arguments: Vec<Value>,
) -> Vec<Value> {
    let result = api
        .invoke(
            ctx,
            Call {
                name: name.into(),
                arguments,
            },
        )
        .unwrap();
    match result {
        CallOutcome::Returned(values) => values,
        _ => panic!("unexpected pending interface {name}"),
    }
}

enum Worker {
    Stream(Arc<Streams>, ObjectId),
    Linux(Arc<dyn Builtins>, ObjectId),
}

impl Worker {
    fn start(&self, ctx: &CallContext, env: &ObjectId, n: u64) -> ObjectId {
        let result = match self {
            Self::Stream(streams, flow) => invoke(
                streams.as_ref(),
                ctx,
                "stream.start",
                vec![Value::Object(flow.clone()), Value::Object(env.clone())],
            ),
            Self::Linux(api, program) => {
                let args = vec![
                    Value::Object(env.clone()),
                    Value::Text(format!("{program}")),
                    Value::Text(format!(r#"["sum","{n}"]"#)),
                    Value::Text("[]".into()),
                    Value::Bool(false),
                ];
                invoke(api.as_ref(), ctx, "linux.run", args)
            }
        };
        let [Value::Object(child)] = result.as_slice() else {
            panic!("expected child activity")
        };
        child.clone()
    }

    fn check(&self, ctx: &CallContext, child: &ObjectId, n: u64) {
        let expected = n * (n + 1) / 2;
        match self {
            Self::Stream(streams, _) => {
                assert_eq!(streams.read_frame(child).unwrap().registers[0], expected)
            }
            Self::Linux(api, _) => {
                let result = invoke(
                    api.as_ref(),
                    ctx,
                    "linux.result",
                    vec![Value::Object(child.clone())],
                );
                assert_eq!(result.first(), Some(&Value::I64((expected & 127) as i64)));
            }
        }
    }
}

struct Bench {
    worker: Worker,
    n: u64,
    env: ObjectId,
    bus: Arc<dyn Events>,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    acts: Arc<dyn Activities>,
    pending: ThreadLock<BTreeMap<ObjectId, (ObjectId, Job)>>,
    done: ThreadLock<Vec<Job>>,
    samples: ThreadLock<Vec<(u64, usize)>>,
}

impl Bench {
    fn sample(&self) {
        let count = self.acts.ready_count();
        let t = self.clock.now_ns();
        self.samples.with(|s| s.push((t, count)));
    }

    fn publish(&self, source: &ObjectId, kind: &str, wave: u64) {
        self.bus
            .publish(Event {
                id: ObjectId::generate("event", self.entropy.as_ref()).unwrap(),
                source: source.clone(),
                kind: kind.into(),
                time_ns: self.clock.now_ns(),
                related: vec![],
                cause: None,
                attributes: vec![],
                content: Value::U64(wave),
            })
            .unwrap();
    }
}

struct Node(usize, Arc<Bench>);

impl Harness for Node {
    fn step(&self, input: Input) -> Result<Step, String> {
        let b = &self.1;
        let now = b.clock.now_ns();
        let ctx = &input.caller;
        let pending = b.pending.with(|p| p.remove(&ctx.activity));
        b.sample();
        if let Some((child, mut job)) = pending {
            b.worker.check(ctx, &child, b.n);
            job.finished = now;
            b.publish(&ctx.agent, OUTPUT, job.wave);
            b.done.with(|d| d.push(job));
            return Ok(agent_services::system::step(Continuation::Finished));
        }
        let [event] = input.events.as_slice() else {
            panic!("expected one subscription wake")
        };
        let Value::U64(wave) = event.content else {
            panic!("missing wave")
        };
        let job = Job {
            node: self.0,
            wave,
            published: event.time_ns,
            entered: now,
            finished: 0,
        };
        let child = b.worker.start(ctx, &b.env, b.n);
        b.pending
            .with(|p| p.insert(ctx.activity.clone(), (child.clone(), job)));
        b.acts.delegate_to_executor(&child);
        Ok(agent_services::system::step(Continuation::Wait(
            WaitCondition::Activity(child),
        )))
    }
}

fn arrival(index: usize) -> ObjectId {
    ObjectId {
        kind: "d68-arrival".into(),
        random: index as u128 + 1,
    }
}

pub fn run(r: &Registry) {
    let files = r.require::<Arc<dyn BootFiles>>();
    let plan: Plan = serde_json::from_slice(files.get("d68.json").unwrap()).unwrap();
    let n = plan.iterations;
    assert!((1..=100_000_000).contains(&n) && !plan.roots.is_empty());
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let entropy = r.require::<Arc<dyn Entropy>>();
    let worker = match plan.engine.as_str() {
        "stream" => {
            assert!(files.get("d68-sum").is_none(), "unexpected Linux worker");
            let streams = r.require::<Arc<Streams>>().clone();
            let batch = streams.open_submission_batch().unwrap();
            let text = format!(
                ".entry e\ne:\nmov r8,0\nmov r9,{n}\nmov r10,1\nmov r11,0\nagain:\nadd r8,r9\nsub r9,r10\ncmp r9,r11\njne again\nret"
            );
            let fragment = streams.submit_scoped(&batch, &text, &env).unwrap();
            let flow = streams.create(fragment.hash, &env).unwrap();
            Worker::Stream(streams, flow)
        }
        "linux" => {
            let api = r.require::<Arc<dyn Builtins>>();
            let boot = ObjectId::generate("boot", entropy.as_ref()).unwrap();
            let ctx = CallContext {
                agent: boot.clone(),
                activity: boot,
            };
            let args = vec![Value::Bytes(files.get("d68-sum").unwrap().to_vec())];
            let program = invoke(api.as_ref(), &ctx, "linux.import", args);
            let [Value::Object(id)] = program.as_slice() else {
                panic!("linux.import result")
            };
            Worker::Linux(api.clone(), id.clone())
        }
        _ => panic!("unknown work engine"),
    };
    let total = plan.nodes * plan.roots.len();
    let b = Arc::new(Bench {
        worker,
        n,
        env,
        bus: Arc::clone(r.require()),
        clock: Arc::clone(r.require()),
        entropy: entropy.clone(),
        acts: Arc::clone(r.require()),
        pending: ThreadLock::new(BTreeMap::new()),
        done: ThreadLock::new(Vec::with_capacity(total)),
        samples: ThreadLock::new(Vec::with_capacity(4 * total)),
    });
    let agents: Vec<_> = (0..plan.nodes)
        .map(|i| {
            agent_services::system::mount(
                r,
                &format!("bench.d68.{i}"),
                Arc::new(Node(i, b.clone())),
            )
            .unwrap()
        })
        .collect();
    let subscribe = |src: ObjectId, dst: usize, kind: &str| {
        let id = ObjectId::generate("subscription", entropy.as_ref()).unwrap();
        b.bus
            .subscribe(Subscription {
                id: id.clone(),
                owner: agents[dst].clone(),
                filter: Filter {
                    kind: Some(kind.into()),
                    scope: ObjectScope::Source(src),
                    attributes: vec![],
                    semantic: None,
                },
                delivery: Delivery::Wake,
                coalesce: false,
            })
            .unwrap();
        id
    };
    let mut subscriptions = Vec::new();
    for &[src, dst] in &plan.edges {
        subscriptions.push(subscribe(agents[src].clone(), dst, OUTPUT));
    }
    for &[src, dst] in &plan.ranking_edges {
        subscriptions.push(subscribe(agents[src].clone(), dst, "bench.d68.rank-only"));
    }
    for &root in &plan.roots[0] {
        subscriptions.push(subscribe(arrival(root), root, ARRIVAL));
    }
    let host = r.require::<Arc<dyn HarnessHost>>();
    let before = b.acts.subscription_reorders();
    let previous = b.acts.set_manual_claims(true);
    print(format_args!("d68: begin\n"));
    super::host_gate(r);
    let start = b.clock.now_ns();
    b.sample();
    let mut wave = 0usize;
    let mut next_sample = start;
    let mut arrivals = Vec::new();
    let mut first_ready = 0;
    while b.done.with(|rows| rows.len()) < total {
        let now = b.clock.now_ns();
        if wave < plan.roots.len() && now - start >= wave as u64 * plan.wave_us * 1000 {
            arrivals.push(now);
            for &node in &plan.roots[wave] {
                b.publish(&arrival(node), ARRIVAL, wave as u64);
                if wave == 0 {
                    host.wake_one().unwrap().expect("initial ready activity");
                }
            }
            if wave == 0 {
                first_ready = b.acts.ready_count();
                assert_eq!(first_ready, plan.roots[0].len());
                b.sample();
                b.acts.set_manual_claims(false);
                // A Ready generation keeps the admission mode it was born in.
                // Fetch the staged roots on real carriers through the normal
                // scheduler. Children and later wakes use automatic admission.
                let carriers = r.require::<Arc<dyn Carriers>>();
                for cpu in 0..agent_base::smp::count() {
                    let acts = b.acts.clone();
                    carriers
                        .dispatch(
                            cpu,
                            Box::new(move || {
                                while let Some(claim) = acts.next_shared(cpu) {
                                    acts.execute(&claim).unwrap();
                                    agent_base::carriers::yield_now();
                                }
                            }),
                        )
                        .unwrap();
                }
            }
            wave += 1;
        }
        if now >= next_sample {
            b.sample();
            next_sample = now + 50_000;
        }
        agent_base::carriers::yield_now();
    }
    let end = b.clock.now_ns();
    b.sample();
    let changes = b.acts.subscription_reorders() - before;
    print(format_args!("d68: end\n"));
    super::host_gate(r);
    b.acts.set_manual_claims(previous);
    for id in subscriptions {
        b.bus.unsubscribe(&id).unwrap();
    }
    let jobs = b.done.with(core::mem::take);
    let ready = b.samples.with(core::mem::take);
    let engine = match &b.worker {
        Worker::Stream(..) => "stream",
        Worker::Linux(..) => "linux",
    };
    let result = serde_json::json!({"engine":engine,"jobs":jobs,"ready":ready,"start":start,"end":end,
        "arrivals":arrivals,"initial_ready":first_ready,"subscription_rank_changes":changes,
        "cpus":agent_base::smp::count(),"work_checksum":n*(n+1)/2});
    print(format_args!(
        "d68: result {result}\ntest-subscription-load: ok\n"
    ));
}
