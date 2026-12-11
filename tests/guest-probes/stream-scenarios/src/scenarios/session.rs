//! Session benchmark. A direct delegation executes the provider's tool plan in
//! a real Harness activity. The web path mounts the ordinary demo and provider.
use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicUsize};
use iface_platform::{BootFiles, MemoryAccounting};
use stream::ExecutionSample;

#[derive(Default)]
struct Phases {
    lookup: u64,
    bind: u64,
    acquire: u64,
    native: u64,
    publish: u64,
    between: u64,
    entries: u64,
    checks: u64,
    store_exits: u64,
    copied_bytes: u64,
    published_pages: u64,
    released: u64,
}

struct Capture {
    rows: BTreeMap<ObjectId, (ObjectId, [u64; 4], Phases)>,
    scheduler: Option<Arc<dyn Measurements>>,
    transitions: BTreeMap<ObjectId, (u64, u64)>,
    dispatches: BTreeMap<ObjectId, Vec<[u64; 3]>>,
    samples: usize,
    lost: u64,
    memory: Arc<dyn MemoryAccounting>,
    baseline: u64,
    peak: u64,
}
static CAPTURE: ThreadLock<Option<Capture>> = ThreadLock::new(None);

impl Capture {
    fn drain(&mut self) {
        let Some(source) = &self.scheduler else {
            return;
        };
        for cpu in 0..agent_base::smp::count() {
            let batch = source.drain(cpu, 4096);
            self.lost += batch.lost;
            for r in batch.records {
                if let Some(id) = r.activity {
                    match r.kind {
                        "activity.state.running" => {
                            self.dispatches.entry(id.clone()).or_default().push([
                                r.time_ns - r.value, r.time_ns, u64::from(r.cpu),
                            ]);
                            self.transitions.entry(id).or_default().0 += r.value;
                        }
                        "activity.state.completed" => {
                            self.transitions.entry(id).or_default().1 = r.time_ns
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

pub(crate) fn observe(sample: ExecutionSample<'_>) {
    CAPTURE.with(|capture| {
        let Some(c) = capture.as_mut() else { return };
        let (_, row, phases) = c.rows.entry(sample.activity.clone()).or_insert_with(|| {
            (
                sample.environment.clone(),
                [sample.entered, sample.pinned, 0, 0],
                Phases::default(),
            )
        });
        phases.lookup += sample.looked_up - sample.entered;
        phases.bind += sample.bound - sample.looked_up;
        phases.acquire += sample.pinned - sample.bound;
        phases.native += sample.ended - sample.pinned;
        phases.publish += sample.released - sample.ended;
        if phases.released != 0 {
            phases.between += sample.entered - phases.released;
        }
        phases.entries += sample.entries;
        phases.store_exits += sample.entries.saturating_sub(1);
        phases.copied_bytes += sample.copied_bytes as u64;
        phases.published_pages += sample.published_pages as u64;
        phases.checks += sample.entries * sample.views as u64;
        phases.released = sample.released;
        row[2] = sample.ended;
        row[3] += 1;
        c.peak = c.peak.max(c.memory.snapshot().used_bytes);
        c.samples += 1;
        if c.samples.is_multiple_of(8) {
            c.drain();
        }
    });
}

fn sync(s: &Scene) {
    s.line("session sync");
    loop {
        match s.serial.try_read().unwrap() {
            Some(b's') => s.line(&format!("session clock {}", s.clock.now_ns())),
            Some(b'g') => return,
            _ => agent_base::carriers::yield_now(),
        }
    }
}

fn begin(s: &Scene, r: &Registry) {
    let memory = service::<dyn MemoryAccounting>(r);
    let baseline = memory.snapshot().used_bytes;
    let spec: Json =
        serde_json::from_slice(service::<dyn BootFiles>(r).get("session-spec").unwrap()).unwrap();
    let scheduler = spec["scheduler_trace"]
        .as_bool()
        .unwrap_or(false)
        .then(|| s.measurements.clone());
    if let Some(source) = &scheduler {
        source.enable(true);
    }
    CAPTURE.with(|c| {
        *c = Some(Capture {
            rows: BTreeMap::new(),
            memory,
            scheduler,
            transitions: BTreeMap::new(),
            dispatches: BTreeMap::new(),
            samples: 0,
            lost: 0,
            baseline,
            peak: baseline,
        })
    });
    sync(s);
}

fn end(s: &Scene) {
    sync(s);
    let mut c = CAPTURE.with(Option::take).unwrap();
    if let Some(source) = &c.scheduler {
        source.enable(false);
    }
    c.drain();
    for (id, intervals) in c.dispatches {
        s.line(&format!("session dispatch {}", json!({"activity":id.to_string(),"intervals":intervals})));
    }
    for (id, (env, times, p)) in c.rows {
        let scheduler = c.transitions.get(&id);
        s.line(&format!(
            "session sample {}",
            json!({"activity":id.to_string(),"env":env.to_string(),"times":times,"phases":{
                "lookup":p.lookup,"bind":p.bind,"acquire":p.acquire,"native":p.native,
                "publish":p.publish,"between":p.between,"entries":p.entries,"view_checks":p.checks,
                "store_exits":p.store_exits,"copied_bytes":p.copied_bytes,"published_pages":p.published_pages,
                "released":p.released},"scheduler":scheduler})
        ));
    }
    s.line(&format!(
        "session memory {}",
        json!({"base":c.baseline,"peak":c.peak.max(c.memory.snapshot().used_bytes),"scheduler_lost":c.lost})
    ));
}

pub fn gateway(r: &Registry) {
    let s = Scene::new("session-gateway", r);
    begin(&s, r);
    r.run("m4-demo");
    end(&s);
}

fn argument(j: &Json, refs: &BTreeMap<String, Value>) -> Value {
    if let Some(n) = j.as_u64() {
        return Value::U64(n);
    }
    let text = j.as_str().expect("session tool argument");
    refs.get(text)
        .cloned()
        .unwrap_or_else(|| Value::Text(text.into()))
}

#[derive(Default)]
struct Conversation {
    delegation: Option<(ObjectId, ObjectId)>,
    readers: Vec<String>,
    turn: usize,
    refs: BTreeMap<String, Value>,
    children: Vec<String>,
    issued: u64,
    reads: Vec<u64>,
    steps: Vec<[u64; 4]>,
}

struct Worker {
    s: Scene,
    plan: Arc<Vec<Json>>,
    state: ThreadLock<Option<Conversation>>,
    recipient: ObjectId,
}

impl Worker {
    fn advance(&self, input: Input, c: &mut Conversation) -> Result<Continuation, String> {
        let s = &self.s;
        for event in &input.events {
            if event.kind == iface_event::MESSAGE_KIND {
                assert_eq!(event.source, self.recipient);
                let delivery = (event.id.clone(), input.caller.activity.clone());
                assert!(c.delegation.replace(delivery).is_none(), "duplicate direct delegation");
            }
        }
        if c.turn == 0 {
            c.refs
                .insert("$env".into(), Value::Object(input.environment.clone()));
        }
        while let Some(call) = self.plan.get(c.turn) {
            let name = call["name"].as_str().ok_or("missing tool name")?;
            if name == "stream.start" {
                c.issued = s.clock.now_ns();
            } else if name == "stream.frame.read" {
                c.reads.push(s.clock.now_ns());
                c.readers.push(input.caller.activity.to_string());
            }
            let args = call["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| argument(a, &c.refs))
                .collect();
            let slot = s
                .env
                .find(&input.environment, name)
                .map_err(|e| format!("{name} {e:?}"))?;
            let CallOutcome::Returned(result) = s
                .env
                .invoke(&input.caller, &input.environment, slot, args)
                .map_err(|e| format!("{name} {e:?}"))?
            else {
                return Err(format!("unexpected pending {name}"));
            };
            if let Some(save) = call["save"].as_str() {
                c.refs.insert(save.into(), result[0].clone());
            }
            if name == "stream.start" {
                let [Value::Object(child)] = result.as_slice() else {
                    return Err("missing stream activity".into());
                };
                c.children.push(child.to_string());
                c.turn += 1;
                return Ok(Continuation::Wait(WaitCondition::Activity(child.clone())));
            }
            if name == "stream.frame.read" {
                let [Value::Bytes(bytes)] = result.as_slice() else {
                    return Err("missing stream frame".into());
                };
                let step = call["step"].as_u64().unwrap();
                if bytes.len() != core::mem::size_of::<stream::NativeFrame>() || bytes[8..16] != step.to_le_bytes() {
                    return Err(format!("unexpected frame on step {step}"));
                }
                let sum = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                c.steps.push([step, c.issued, s.clock.now_ns(), sum]);
            }
            c.turn += 1;
        }
        let sum = c.steps.last().ok_or("missing final frame")?[3];
        s.runtime
            .send(
                &input.caller.agent,
                &self.recipient,
                Some(iface_event::Cause::Activity(input.caller.activity)),
                Value::Text(sum.to_string()),
            )
            .map_err(|e| format!("send session reply: {e:?}"))?;
        Ok(Continuation::Finished)
    }
}

impl Harness for Worker {
    fn step(&self, input: Input) -> Result<Step, String> {
        let mut c = self
            .state
            .with(Option::take)
            .expect("single receiving activity");
        let continuation = self.advance(input, &mut c)?;
        self.state.with(|state| *state = Some(c));
        Ok(Step {
            calls: vec![],
            continuation,
        })
    }
}

struct Client {
    replies: ThreadLock<BTreeMap<ObjectId, (String, u64)>>,
    clock: Arc<dyn Clock>,
}

impl Harness for Client {
    fn step(&self, input: Input) -> Result<Step, String> {
        for event in input.events {
            let Value::Text(answer) = event.content else {
                return Err("expected text reply".into());
            };
            let replaced = self
                .replies
                .with(|r| r.insert(event.source, (answer, self.clock.now_ns())));
            if replaced.is_some() {
                return Err("duplicate session reply".into());
            }
        }
        Ok(Step {
            calls: vec![],
            continuation: Continuation::Finished,
        })
    }
}

fn dispatch(s: &Scene, cpu: u32) {
    if let Some(a) = s.activities.next_shared(cpu) {
        if matches!(a.resume, ResumeState::System { .. }) {
            s.runtime.run_step(&a.id).expect("receiving Agent");
        } else {
            s.activities.execute(&a).expect("stream child");
        }
    } else {
        agent_base::carriers::yield_now();
    }
}

pub fn direct(r: &Registry) {
    let s = Scene::new("session-direct", r);
    let spec: Json =
        serde_json::from_slice(service::<dyn BootFiles>(r).get("session-spec").unwrap()).unwrap();
    let count = spec["count"].as_u64().unwrap() as usize;
    assert!(count > 0);
    let plan = Arc::new(spec["plan"].as_array().unwrap().clone());
    let client = Arc::new(Client {
        replies: ThreadLock::new(BTreeMap::new()),
        clock: s.clock.clone(),
    });
    let sender = s.harness_agent("session.client", &s.env.create().unwrap(), client.clone());
    begin(&s, r);
    let start = s.clock.now_ns();
    let mut jobs = Vec::new();
    let mut explicit = BTreeMap::new();
    for index in 0..count {
        let env = s.env.create().unwrap();
        let worker = Arc::new(Worker {
            s: s.clone(),
            plan: plan.clone(),
            state: ThreadLock::new(Some(Conversation::default())),
            recipient: sender.clone(),
        });
        let agent = s.harness_agent(&format!("session.worker.{index}"), &env, worker.clone());
        let message = s
            .runtime
            .send(&sender, &agent, None, Value::Text("integer-session".into()))
            .unwrap();
        // Another receiver can take this event while wake_one
        // runs. Match the successful receipt to the worker's actual root.
        let mut received = None;
        if let Some(root) = s
            .runtime
            .wake_one_with(|_, event| received = Some(event.id.clone()))
            .unwrap()
        {
            assert!(explicit.insert(received.expect("wake receipt"), root).is_none());
        }
        jobs.push((agent, env, worker, message));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicUsize::new(0));
    for cpu in 1..agent_base::smp::count() {
        let (lane, stop, running) = (s.clone(), stop.clone(), running.clone());
        running.fetch_add(1, Ordering::Relaxed);
        s.carriers
            .dispatch(
                cpu,
                Box::new(move || {
                    while !stop.load(Ordering::Acquire) {
                        dispatch(&lane, cpu);
                    }
                    running.fetch_sub(1, Ordering::Release);
                }),
            )
            .unwrap();
    }
    let mut later_roots = alloc::collections::BTreeSet::new();
    while client.replies.with(|r| r.len()) < count {
        if let Some(root) = s.runtime.wake_one().unwrap() {
            later_roots.insert(root);
        }
        dispatch(&s, 0);
    }
    stop.store(true, Ordering::Release);
    while running.load(Ordering::Acquire) != 0 {
        agent_base::carriers::yield_now();
    }
    s.line("session finished");
    for (index, (agent, env, worker, message)) in jobs.iter().enumerate() {
        let (reply, received) = client
            .replies
            .with(|r| r.remove(agent))
            .expect("session reply");
        let c = worker.state.with(Option::take).unwrap();
        let (delivered, root) = c.delegation.as_ref().expect("direct delegation");
        assert_eq!(delivered, message);
        assert!(!later_roots.contains(root), "worker was still awaiting admission");
        if let Some(woken) = explicit.get(message) {
            assert_eq!(woken, root, "explicit wake and worker used different roots");
        }
        s.line(&format!("session answer {}", json!({"index":index,"env":env.to_string(),"steps":c.steps,"reads":c.reads,"readers":c.readers,"children":c.children,"reply":reply,"elapsed_ns":received-start})));
    }
    end(&s);
}
