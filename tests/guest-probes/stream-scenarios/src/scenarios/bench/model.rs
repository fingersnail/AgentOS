use super::*;
use iface_context::Part;
use iface_model::{MODEL_PROGRESS, ModelIo, Request, Chunk};

#[derive(Clone)]
struct Pending {
    id: ObjectId,
    activity: ObjectId,
    queued: u64,
}

struct Requester {
    model: String,
    seed: u64,
    index: AtomicU64,
    contexts: Arc<dyn Contexts>,
    io: Arc<dyn ModelIo>,
    clock: Arc<dyn Clock>,
    pending: ThreadLock<Option<Pending>>,
    completed: ThreadLock<Option<Vec<Chunk>>>,
}

impl Harness for Requester {
    fn step(&self, input: Input) -> Result<Step, String> {
        let pending = self.pending.with(|slot| slot.clone());
        let continuation = if let Some(job) = pending {
            assert_eq!(job.activity, input.caller.activity);
            match self.io.take_result(&input.caller, &job.id) {
                Some(outcome) => {
                    let chunks = outcome.map_err(|e| format!("{e:?}"))?;
                    self.completed.with(|slot| *slot = Some(chunks));
                    self.pending.with(Option::take);
                    Continuation::Finished
                }
                None => Continuation::Wait(WaitCondition::Model(job.id)),
            }
        } else {
            let i = self.index.fetch_add(1, Ordering::Relaxed);
            let context = self.contexts.create(SegmentKind::User).unwrap();
            self.contexts
                .append(
                    &context,
                    Part::Text(format!("M5 step {i} seed {}", self.seed)),
                )
                .unwrap();
            self.contexts.seal(&context, SegmentKind::Model).unwrap();
            let activity = input.caller.activity.clone();
            let request = Request {
                caller: input.caller,
                context: self.contexts.view(&context, &[0]).unwrap(),
                model: self.model.clone(),
                parameters: vec![],
                tools: vec![],
            };
            let queued = self.clock.now_ns();
            let id = self.io.submit(request).map_err(|e| format!("{e:?}"))?;
            self.pending.with(|slot| {
                *slot = Some(Pending {
                    activity,
                    queued,
                    id: id.clone(),
                })
            });
            Continuation::Wait(WaitCondition::Model(id))
        };
        Ok(Step {
            calls: vec![],
            continuation,
        })
    }
}

impl Requester {
    fn start(&self, s: &Scene, agent: &ObjectId) -> Pending {
        s.runtime
            .send(agent, agent, None, Value::Text("model step".into()))
            .unwrap();
        let activity = s.runtime.wake_one().unwrap().expect("model requester");
        s.next(&activity);
        s.runtime.run_step(&activity).unwrap();
        let job = self
            .pending
            .with(|slot| slot.clone())
            .expect("submitted request");
        assert_eq!(job.activity, activity);
        job
    }

    fn receive(&self, s: &Scene, job: &Pending) -> Vec<Chunk> {
        let deadline = job.queued.saturating_add(60_000_000_000);
        loop {
            let activity = s.activities.get(&job.activity).unwrap();
            // A direct provider can complete before wait registration. The saved
            // continuation still identifies the wait that made this activity runnable.
            assert!(matches!(activity.resume, ResumeState::System { step: 1, .. }));
            match activity.state {
                State::Waiting(WaitCondition::Model(ref id)) if id == &job.id => {
                    assert!(s.clock.now_ns() < deadline, "model request timeout");
                    (s.idle.0)();
                }
                State::Ready => {
                    s.next(&job.activity);
                    s.runtime.run_step(&job.activity).unwrap();
                    if let Some(result) = self.completed.with(Option::take) {
                        return result;
                    }
                }
                state => panic!("model requester {state:?}"),
            }
        }
    }
}

pub(super) fn run(b: &Bench) {
    let s = &b.s;
    let Some(model) = b
        .config
        .get("MODEL_NAME")
        .filter(|_| b.config.get("MODEL_BASE_URL").is_some())
    else {
        s.line("m5 unsupported model endpoint");
        return;
    };
    let env = s.env.create().unwrap();
    let requester = Arc::new(Requester {
        model: model.into(),
        seed: b.seed,
        index: AtomicU64::new(0),
        contexts: s.contexts.clone(),
        io: b.io.clone(),
        clock: s.clock.clone(),
        pending: ThreadLock::new(None),
        completed: ThreadLock::new(None),
    });
    let agent = s.harness_agent("bench.model", &env, requester.clone());
    s.subscribe_delivery(
        &agent,
        ObjectScope::Related(agent.clone()),
        MODEL_PROGRESS,
        Delivery::Inbox,
    );
    let first = s.fragment(
        &env,
        &format!(
            ".entry init\n.exit next\ninit:\nmov r8,{}\nexit next",
            b.seed
        ),
    );
    let flow = s.stream.create(first, &env).unwrap();
    let activity = s.stream.start(&flow, &env, &agent, None).unwrap();
    s.next(&activity);
    let mut value = boundary(s, &activity, first).frame.registers[0];
    let mut previous = first;
    let n = b.param("steps");
    let mut pending = (n > 0).then(|| requester.start(s, &agent));
    let mut replies = Vec::new();
    let (mut input, mut output) = (0, 0);
    for i in 0..n {
        let job = pending.take().unwrap();
        let chunks = requester.receive(s, &job);
        let progress = s.events.drain(&agent, Delivery::Inbox, 256);
        let times: Vec<_> = progress
            .iter()
            .filter(|e| e.source == job.id && matches!(&e.content,Value::Text(t) if !t.is_empty()))
            .map(|e| e.time_ns)
            .collect();
        let first_ns = *times.first().expect("first content token");
        let last_ns = *times.last().unwrap();
        let metrics: Vec<_> = (0..2)
            .flat_map(|cpu| s.measurements.drain(cpu, 2048).records)
            .collect();
        let sent = metrics
            .iter()
            .find(|m| m.kind == "model.request" && m.object.as_ref() == Some(&job.id))
            .expect("provider start")
            .time_ns;
        let mut reply = String::new();
        for chunk in chunks {
            match chunk {
                Chunk::Text(text) => {
                    b.copied(text.len());
                    reply.push_str(&text);
                }
                Chunk::Finished(usage) => {
                    input += usage.input_tokens;
                    output += usage.output_tokens;
                }
                _ => panic!("unexpected model tool call"),
            }
        }
        if i + 1 < n {
            pending = Some(requester.start(s, &agent));
        }
        let begin = s.clock.now_ns();
        let addend: u64 = reply
            .strip_prefix("add ")
            .expect("model addition")
            .parse()
            .unwrap();
        let selected = s.fragment(
            &env,
            &format!(".entry step{i}\n.exit next\nstep{i}:\nmov r9,{addend}\nadd r8,r9\nexit next"),
        );
        append(s, &flow, previous, selected);
        value = boundary(s, &activity, selected).frame.registers[0];
        let end = s.clock.now_ns();
        b.record(
            json!({"kind":"model-step","i":i,"reply":reply,"value":value,"queued_ns":job.queued,
            "sent_ns":sent,"first_ns":first_ns,"last_ns":last_ns,"begin_ns":begin,"end_ns":end}),
        );
        replies.push(reply);
        previous = selected;
    }
    s.stop(&flow, previous);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    b.outcome(json!({"kind":"outcome","result":value,"reply":replies,"input_tokens":input,"output_tokens":output}));
}
