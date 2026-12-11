use crate::err;
use web_agent_assembly::MountedAgent;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use iface_context::Contexts;
use iface_display::ConversationRecords;
use iface_environment::Environments;
use iface_event::{Attribute, Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Harness, Input, Step};
use iface_kernel::{CallContext, Value};
use iface_model::{MODEL_COMPLETED, MODEL_FAILED, MODEL_PROGRESS, MODEL_RETRY};
use iface_object::{ObjectId, ObjectStore};
use iface_platform::{Clock, Locked};
use iface_serial::SerialDevice;
use model_harness::{Config, ModelHarness, Notice, Observer, Services};
use serde_json::{Value as Json, json};

pub(super) type Output = Arc<dyn Fn(&ObjectId, &str, bool) -> Result<(), String> + Send + Sync>;
struct Job {
    caller: CallContext,
    source: ObjectId,
    text: String,
}
#[derive(Default)]
struct Stats {
    rounds: usize,
    successes: usize,
    errors: usize,
    replies: usize,
}
struct Monitor {
    scene: &'static str,
    activities: Arc<dyn iface_activity::Activities>,
    serial: Arc<dyn SerialDevice>,
    clock: Arc<dyn Clock>,
    jobs: ThreadLock<BTreeMap<ObjectId, Job>>,
    stats: ThreadLock<Stats>,
    output: Option<Output>,
    store: Arc<dyn ObjectStore>,
    records: Option<Arc<dyn ConversationRecords>>,
    events: Arc<dyn Events>,
    child_wakes: ThreadLock<BTreeMap<ObjectId, (ObjectId, Event)>>,
}
impl Monitor {
    fn record(&self, kind: &str, mut fields: Json) {
        fields["kind"] = kind.into();
        fields["time_ns"] = self.clock.now_ns().to_string().into();
        self.serial
            .write(format!("m3 {} {fields}\n", self.scene).as_bytes())
            .expect("serial");
    }
    fn project(&self, source: &ObjectId, text: &str, done: bool) -> Result<(), String> {
        if let Some(output) = &self.output {
            output(source, text, done)?;
        }
        Ok(())
    }
    fn event(&self, event: &Event) -> Result<(), String> {
        if self.output.is_some()
            && matches!(event.kind.as_str(), "stream.code_missing" | "stream.fault")
            && let Some(origin) = web_agent_assembly::handoff::for_event(self.store.as_ref(), event)?
        {
            self.child_wakes
                .with(|w| w.insert(event.id.clone(), (origin, event.clone())));
        }
        let Some(mut job) = self.jobs.with(|jobs| jobs.remove(&event.source)) else {
            return Ok(());
        };
        if !event.related.contains(&job.caller.activity)
            || !event.related.contains(&job.caller.agent)
        {
            return Err("model event attributed to another activity".into());
        }
        match (event.kind.as_str(), &event.content) {
            (MODEL_PROGRESS, Value::Text(delta)) => {
                job.text.push_str(delta);
                self.project(&job.source, &job.text, false)?;
            }
            (MODEL_RETRY, _) => {
                if !job.text.is_empty() {
                    job.text.clear();
                    self.project(&job.source, "", false)?;
                }
                self.record("retry", json!({"request":event.source.to_string()}));
            }
            _ => {}
        }
        if !matches!(event.kind.as_str(), MODEL_COMPLETED | MODEL_FAILED) {
            self.jobs
                .with(|jobs| jobs.insert(event.source.clone(), job));
        }
        Ok(())
    }
}
use alloc::string::ToString;
impl Observer for Monitor {
    fn origin(&self, caller: &CallContext, event: &Event) -> Result<ObjectId, String> {
        self.child_wakes.with(|w| w.remove(&event.id));
        let Some(records) = &self.records else {
            return Ok(event.source.clone());
        };
        let origin = if let Value::Object(input) = &event.content
            && event.source.kind == "message"
        {
            Some(input.clone())
        } else {
            web_agent_assembly::handoff::for_event(self.store.as_ref(), event)?
        };
        let Some(input) = origin else {
            return Ok(event.source.clone());
        };
        let link = records
            .handoff_for_input(&input)
            .map_err(err)?
            .ok_or("missing handoff")?;
        if link.recipient != caller.agent {
            return Err("input belongs to another Agent".into());
        }
        self.record(
            "wake",
            json!({"agent":caller.agent.to_string(), "activity":caller.activity.to_string(),
            "event_kind":event.kind, "event_source":event.source.to_string(), "message":link.message.to_string(),"input":input.to_string()}),
        );
        Ok(input)
    }

    fn followups(&self, caller: &CallContext, origin: &ObjectId) -> Result<Vec<Event>, String> {
        if self.child_wakes.with(|w| w.is_empty()) {
            return Ok(Vec::new());
        }
        // Driver::tick owns wake dispatch in this assembly. Consume only the
        // contiguous queue head belonging to this original. An unrelated
        // user input keeps its position and starts a separate Harness wake.
        let queued = self.events.pending_wakes(&caller.agent);
        Ok(self.child_wakes.with(|w| {
            queued
                .iter()
                .map_while(|id| {
                    let (source, event) = w.get(id)?;
                    (source == origin).then(|| event.clone())
                })
                .collect()
        }))
    }

    fn acknowledge_followups(&self, caller: &CallContext, events: &[Event]) {
        if events.is_empty() {
            return;
        }
        // Driver::tick is the sole wake consumer in this assembly. Newly published
        // events can only extend the tail while the transcript is being submitted.
        let queued = self.events.pending_wakes(&caller.agent);
        if !queued
            .iter()
            .take(events.len())
            .eq(events.iter().map(|e| &e.id))
        {
            return;
        }
        for e in self
            .events
            .drain(&caller.agent, Delivery::Wake, events.len())
        {
            if let Some((origin, _)) = self.child_wakes.with(|w| w.remove(&e.id)) {
                self.record(
                    "followup",
                    json!({"agent":caller.agent.to_string(), "activity":caller.activity.to_string(),
                    "input":origin.to_string(), "event_kind":e.kind, "event_source":e.source.to_string()}),
                );
            }
        }
    }

    fn observe(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        notice: Notice<'_>,
    ) -> Result<(), String> {
        let (kind, mut fields) = match notice {
            Notice::Request { round, id, tools } => {
                self.jobs.with(|jobs| {
                    jobs.insert(
                        id.clone(),
                        Job {
                            caller: caller.clone(),
                            source: source.clone(),
                            text: String::new(),
                        },
                    )
                });
                self.stats.with(|s| s.rounds += 1);
                (
                    "request",
                    json!({"round":round,"request":id.to_string(),"tools":tools.iter().map(|t| &t.name).collect::<Vec<_>>()}),
                )
            }
            Notice::Call {
                id,
                name,
                arguments,
            } => (
                "tool",
                json!({"tool_call_id":id,"name":name,"arguments":match arguments {
                    Ok(values) => model_harness::values_json(values),
                    Err(reason) => json!({"error":reason}),
                }}),
            ),
            Notice::Result {
                id,
                name: tool,
                success,
                values,
                text,
            } => {
                if success {
                    web_agent_assembly::handoff::created(
                        self.store.as_ref(),
                        self.activities.as_ref(),
                        self.records.as_ref().map(|_| source),
                        tool,
                        values,
                    )?;
                }
                self.stats.with(|s| {
                    if success {
                        s.successes += 1;
                    } else {
                        s.errors += 1;
                    }
                });
                (
                    "tool_result",
                    json!({"tool_call_id":id,"success":success,"text":text}),
                )
            }
            Notice::Finished(text) => {
                self.project(source, text, true)?;
                self.stats.with(|s| s.replies += 1);
                ("reply", json!({"text":text}))
            }
            Notice::Failed(reason) => {
                self.project(source, reason, true)?;
                ("failed", json!({"reason":reason}))
            }
        };
        fields["agent"] = caller.agent.to_string().into();
        fields["activity"] = caller.activity.to_string().into();
        fields["source"] = source.to_string().into();
        self.record(kind, fields);
        Ok(())
    }
}

pub(super) struct Driver {
    pub mount: MountedAgent,
    monitor: Arc<Monitor>,
}
struct AssignedHarness {
    model: Arc<ModelHarness>,
    contexts: Arc<dyn Contexts>,
}
impl Harness for AssignedHarness {
    fn supports_event_batch(&self) -> bool {
        self.model.supports_event_batch()
    }

    fn step(&self, mut input: Input) -> Result<Step, String> {
        for event in &mut input.events {
            if event.source.kind == "message"
                && let Value::Object(id) = &event.content
            {
                event.attributes.push(Attribute {
                    name: "summary".into(),
                    value: Value::Text(web_echo_agent::input_text(self.contexts.as_ref(), id)?),
                });
            }
        }
        self.model.step(input)
    }
}
impl Driver {
    #[cfg(any(test, feature = "acceptance"))]
    pub(super) fn replies(&self) -> usize {
        self.monitor.stats.with(|s| s.replies)
    }
    pub fn new(
        r: &Registry,
        scene: &'static str,
        model: &str,
        output: Option<Output>,
    ) -> Result<Self, String> {
        let contexts = r.require::<Arc<dyn Contexts>>().clone();
        let env = r.require::<Arc<dyn Environments>>().clone();
        let monitor = Arc::new(Monitor {
            activities: Arc::clone(r.require()),
            scene,
            serial: r.require::<Arc<dyn SerialDevice>>().clone(),
            clock: r.require::<Arc<dyn Clock>>().clone(),
            jobs: ThreadLock::new(BTreeMap::new()),
            stats: ThreadLock::new(Stats::default()),
            records: output.is_some().then(|| Arc::clone(r.require())),
            output,
            store: Arc::clone(r.require()),
            events: Arc::clone(r.require()),
            child_wakes: ThreadLock::new(BTreeMap::new()),
        });
        let mut config = Config::new(model.into());
        config
            .parameters
            .push(("max_tokens".into(), Value::U64(2048)));
        let harness = Arc::new(
            ModelHarness::new(
                Services {
                    activities: Arc::clone(r.require()),
                    contexts: contexts.clone(),
                    environments: env,
                    model: r.require::<Arc<dyn iface_model::ModelIo>>().clone(),
                },
                config,
                monitor.clone(),
            )
            .with_objects(Arc::clone(r.require()))
            .with_dispatch(Arc::clone(r.require())),
        );
        let executor: Arc<dyn Harness> = if monitor.records.is_some() {
            Arc::new(AssignedHarness {
                model: harness,
                contexts,
            })
        } else {
            harness
        };
        let mount = MountedAgent::attach(r, "generic.model", executor, |environment| {
            format!(
                "你是用户对话的门面 Agent。根据用户消息使用当前环境的工具。对象 ID 按原样作为字符串传递。当前环境 environment={}。",
                environment.to_string()
            )
        })?;
        let events = r.require::<Arc<dyn Events>>();
        let entropy = r.require::<Arc<dyn iface_platform::Entropy>>();
        for (kind, delivery) in [
            (None, Delivery::Inbox),
            (Some("stream.code_missing"), Delivery::Wake),
            (Some("stream.fault"), Delivery::Wake),
        ] {
            events
                .subscribe(Subscription {
                    id: ObjectId::generate("subscription", entropy.as_ref()).map_err(err)?,
                    owner: mount.owner.clone(),
                    filter: Filter {
                        kind: kind.map(String::from),
                        scope: ObjectScope::Related(mount.owner.clone()),
                        attributes: vec![],
                        semantic: None,
                    },
                    delivery,
                    coalesce: false,
                })
                .map_err(err)?;
        }
        Ok(Self { mount, monitor })
    }

    pub fn tick(&self, r: &Registry) -> Result<(), String> {
        for e in r
            .require::<Arc<dyn Events>>()
            .drain(&self.mount.owner, Delivery::Inbox, 32)
        {
            self.monitor.event(&e)?;
        }
        r.require::<web_agent_assembly::Dispatch>().take_error()
    }
}

#[cfg(feature = "scenarios")]
pub(super) fn scenario(r: &Registry) {
    let driver = Driver::new(r, "harness-model", "mock", None).expect("model agent");
    let clock = r.require::<Arc<dyn Clock>>();
    for (i, summary) in ["创建一个环境并报告结果。", "检查工具错误，修正后报告结果。"]
        .iter()
        .enumerate()
    {
        r.require::<Arc<dyn iface_harness::HarnessHost>>()
            .send(
                &driver.mount.context,
                &driver.mount.owner,
                None,
                Value::Bytes(serde_json::to_vec(&json!({"summary":summary})).unwrap()),
            )
            .unwrap();
        let until = clock.now_ns().saturating_add(30_000_000_000);
        while driver.monitor.stats.with(|s| s.replies) <= i {
            assert!(clock.now_ns() < until, "harness-model timeout");
            driver.tick(r).expect("drive Harness");
        }
    }
    assert!(
        driver
            .monitor
            .stats
            .with(|s| s.rounds >= 5 && s.successes >= 2 && s.errors >= 1)
    );
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"harness-model: ok\n")
        .unwrap();
}
