//! Fixed program run by a real Harness activation. Only its first invocation
//! reports a wake. Model and timer completions resume the same activity.
//! Set TRACE_TURN_DETAIL=1 in the guest boot configuration for diagnostic
//! replays. Each completed turn writes `agent.finished {json}` to serial.
//! The JSON joins on (instance, turn_id). All times are guest nanoseconds.
//! waits contains [model or tool, start, end] intervals subtracted from
//! finished - delivered to obtain the formal system_ns observation.
use super::{
    ArrivalTime, err, plan, row,
    timing::{Intervals, ToolTimers},
};
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_activity::WaitCondition;
use iface_context::{
    ContextView, Contexts, OpenSegment, Part, PinnedSnapshot, Segment, SegmentKind,
};
use iface_environment::{Parameter, Signature, ValueType};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::Value;
use iface_model::{ModelIo, Request, RequestInterval, Tool};
use iface_object::{ContentHash, ObjectId};
use iface_platform::{Clock, Locked};
use iface_serial::SerialDevice;
use serde_json::json;

/// A timed placeholder still occupies wall time. Token-based analysis has
/// additional eligibility requirements for token sources and groups.
#[derive(Clone, Copy)]
pub(super) struct ModelEvidence {
    pub timed: bool,
    pub placeholder: bool,
    pub eligible: bool,
}

enum Work {
    Tool {
        segment: Arc<str>,
        status: Option<Arc<str>>,
        at_ms: Option<u64>,
        duration_ms: Option<u64>,
    },
    Model {
        at_ms: Option<u64>,
        segment: Arc<str>,
        cached: u64,
        evidence: ModelEvidence,
    },
}
pub(super) struct Recipe {
    pub turn: Arc<str>,
    family: Arc<str>,
    phases: Vec<Work>,
}
impl Recipe {
    pub fn read(t: &plan::Turn<'_>, measured: bool) -> Self {
        let phases = t
            .phases
            .iter()
            .filter_map(|p| match p.kind {
                "model" => Some(Work::Model {
                    at_ms: p.at_ms,
                    segment: p.segment_id.into(),
                    cached: p.cached_input_tokens.unwrap_or(0),
                    evidence: ModelEvidence {
                        timed: p.duration_ms.is_some(),
                        placeholder: p.usage_source == Some("placeholder")
                            || p.input_tokens.is_none()
                            || p.output_tokens.is_none(),
                        eligible: measured,
                    },
                }),
                "tool" => Some(Work::Tool {
                    segment: p.segment_id.into(),
                    status: p.tool_status.map(Arc::from),
                    at_ms: p.duration_ms.and(p.at_ms),
                    duration_ms: p.duration_ms,
                }),
                _ => None,
            })
            .collect();
        Self {
            turn: t.turn_id.into(),
            family: t
                .prefix_model
                .as_ref()
                .map_or(t.agent_id, |p| p.family)
                .into(),
            phases,
        }
    }
}

pub(super) enum Observation {
    Entered {
        copy: usize,
        turn: Arc<str>,
        activity: ObjectId,
        latency: u64,
    },
    Model {
        request: ObjectId,
        copy: usize,
        turn: Arc<str>,
        start: u64,
        end: u64,
        evidence: ModelEvidence,
        valid: bool,
    },
    Tool {
        start: u64,
        end: u64,
        recorded: bool,
        failed: bool,
    },
    Finished {
        latency: u64,
        model_ns: u64,
        tool_ns: u64,
        system_ns: u64,
    },
    Failed,
}
struct Invocation {
    copy: usize,
    instance: Arc<str>,
    recipe: Arc<Recipe>,
    phase: usize,
    request: Option<(ObjectId, Arc<RequestInterval>, ModelEvidence)>,
    arrival: ArrivalTime,
    inbox_ns: Option<u64>,
    delivered: u64,
    model_ns: u64,
    timers: ToolTimers,
    service: Intervals,
    waits: Option<Box<Vec<(&'static str, u64, u64)>>>,
}

#[derive(Default)]
struct State {
    previous_root: BTreeMap<ObjectId, Arc<dyn iface_activity::ReclamationResult>>,
    names: BTreeMap<ObjectId, (Arc<str>, Arc<str>)>,
    admissions: BTreeMap<u64, Invocation>,
    running: BTreeMap<ObjectId, Invocation>,
    model_starts: BTreeMap<ObjectId, (Arc<RequestInterval>, bool)>,
    observations: Vec<Observation>,
    output: Vec<String>,
    prefixes: BTreeMap<(Arc<str>, Arc<str>, u64), (ContentHash, Arc<PinnedSnapshot>)>,
    next: u64,
    segments: BTreeMap<ObjectId, (Arc<str>, Arc<str>, Arc<str>)>,
}

pub(super) struct Worker {
    activities: Arc<dyn iface_activity::Activities>,
    pub clock: Arc<dyn Clock>,
    pub serial: Arc<dyn SerialDevice>,
    pub contexts: Arc<dyn Contexts>,
    pub io: Arc<dyn ModelIo>,
    pub model: String,
    turn_detail: bool,
    #[cfg(target_os = "none")]
    pub progress: agent_base::carriers::Event,
    state: ThreadLock<State>,
}
impl Worker {
    pub fn new(r: &agent_assembly::Registry) -> Self {
        let (model, io) = web_agent_assembly::configured_model(r).expect("configured model");
        Self {
            activities: Arc::clone(r.require()),
            clock: Arc::clone(r.require()),
            serial: Arc::clone(r.require()),
            contexts: Arc::clone(r.require()),
            io,
            model,
            turn_detail: r
                .get::<Arc<dyn iface_platform::BootConfig>>()
                .is_some_and(|cfg| cfg.get("TRACE_TURN_DETAIL") == Some("1")),
            #[cfg(target_os = "none")]
            progress: agent_base::carriers::Event::new(),
            state: ThreadLock::new(State::default()),
        }
    }
    pub fn name(&self, owner: ObjectId, instance: Arc<str>, agent: &str) {
        self.state
            .with(|s| s.names.insert(owner, (instance, agent.into())));
    }
    pub fn admit(
        &self,
        copy: usize,
        instance: Arc<str>,
        recipe: Arc<Recipe>,
        arrival: ArrivalTime,
    ) -> u64 {
        self.state.with(|s| {
            s.next += 1;
            s.admissions.insert(
                s.next,
                Invocation {
                    copy,
                    instance,
                    recipe,
                    phase: 0,
                    request: None,
                    arrival,
                    inbox_ns: None,
                    delivered: 0,
                    model_ns: 0,
                    timers: ToolTimers::default(),
                    service: Intervals::default(),
                    waits: self.turn_detail.then(Box::default),
                },
            );
            s.next
        })
    }
    pub fn inbox(&self, ticket: u64, at: u64) {
        self.state.with(|s| {
            if let Some(job) = s.admissions.get_mut(&ticket) {
                job.inbox_ns = Some(at);
            }
        });
    }
    pub fn open_models(&self, now: u64) -> Vec<(u64, u64, bool)> {
        self.state.with(|s| {
            s.model_starts
                .values()
                .filter_map(|(clock, placeholder)| {
                    let (start, until) = clock.bounds()?;
                    Some((start, until.unwrap_or(now).min(now), *placeholder))
                })
                .collect()
        })
    }
    pub fn observations(&self) -> Vec<Observation> {
        self.state.with(|s| core::mem::take(&mut s.observations))
    }
    pub fn flush_output(&self) {
        // All rows have their original guest timestamps. Writing outside the
        // measured replay prevents a full UART queue from blocking wake carriers.
        for line in self.state.with(|s| core::mem::take(&mut s.output)) {
            self.serial.write(line.as_bytes()).unwrap();
        }
    }

    fn observe(&self, observation: Observation) {
        self.record(observation, None);
    }

    fn record(&self, observation: Observation, output: Option<String>) {
        let first = self.state.with(|s| {
            let first = s.observations.is_empty();
            s.observations.push(observation);
            if let Some(line) = output {
                s.output.push(line);
            }
            first
        });
        if first {
            #[cfg(target_os = "none")]
            self.progress.signal();
        }
    }
    pub fn attempt_segment(
        &self,
        request: &ObjectId,
        retrying: bool,
    ) -> Option<(Arc<str>, Arc<str>, Arc<str>)> {
        self.state.with(|s| {
            if retrying {
                s.segments.get(request).cloned()
            } else {
                s.segments.remove(request)
            }
        })
    }
    fn failed(&self, job: &Invocation, message: String) -> Step {
        row(
            &*self.serial,
            json!({"kind":"turn-failed","instance":&*job.instance,"turn_id":&*job.recipe.turn,
            "phase":job.phase,"message":message}),
        );
        self.observe(Observation::Failed);
        Step {
            calls: vec![],
            continuation: Continuation::Finished,
        }
    }
    fn enter(&self, input: &Input) -> Result<Invocation, String> {
        let Some(event) = input.events.first() else {
            return self
                .state
                .with(|s| s.running.remove(&input.caller.activity))
                .ok_or_else(|| "trace resumed unknown activity".into());
        };
        let step_at = self.clock.now_ns();
        let Value::U64(ticket) = event.content else {
            return Err("unplanned wake".into());
        };
        let (mut job, (instance, agent)) = self
            .state
            .with(|s| {
                s.admissions
                    .remove(&ticket)
                    .zip(s.names.get(&input.caller.agent).cloned())
            })
            .ok_or("unknown trace delivery")?;
        job.delivered = event.time_ns;
        let inbox = job.inbox_ns.ok_or("missing wake inbox timestamp")?;
        let (ready, claimed) = self
            .activities
            .running_times(&input.caller.activity)
            .ok_or("missing wake dispatch timestamps")?;
        let watch = self
            .activities
            .watch_reclamation(&input.caller.activity)
            .map_err(|_| "wake activity disappeared")?
            .ok_or("missing terminal watch")?;
        let previous = self.state.with(|s| {
            s.previous_root
                .insert(input.caller.agent.clone(), watch.result)
        });
        let free = previous
            .map(|root| root.ended_at_ns().ok_or("previous wake root still running"))
            .transpose()?;
        let latency = step_at - event.time_ns;
        let trigger = |key| {
            event
                .attributes
                .iter()
                .find(|a| a.name == key)
                .and_then(|a| {
                    if let Value::Text(t) = &a.value {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
        };
        let wake = json!({"kind":"wake","instance":&*instance,"agent_id":&*agent,
            "turn_id":&*job.recipe.turn, "trigger_message_id":trigger("message"),
            "trigger_step_id":trigger("step"), "elapsed_ns":latency,"published_ns":event.time_ns,
            "planned_ns":job.arrival.planned_ns,"arrival_dependency":job.arrival.dependency,
            "inbox_ns":inbox, "ready_ns":ready, "claimed_ns":claimed,
            "previous_end_ns":free.filter(|end| *end > event.time_ns), "step_ns":step_at});
        self.record(
            Observation::Entered {
                copy: job.copy,
                turn: job.recipe.turn.clone(),
                activity: input.caller.activity.clone(),
                latency,
            },
            Some(format!("q1 trace {wake}\n")),
        );
        Ok(job)
    }
    fn prefix(
        &self,
        job: &Invocation,
        tokens: u64,
    ) -> Result<(ContentHash, Arc<PinnedSnapshot>), String> {
        let key = (job.instance.clone(), job.recipe.family.clone(), tokens);
        if let Some(prefix) = self.state.with(|s| s.prefixes.get(&key).cloned()) {
            return Ok(prefix);
        }
        // The trace contains counts and fork families only. Model one repeated
        // anonymous word per cached token in shared, bounded-size blocks.
        let ctx = self.contexts.create(SegmentKind::System).map_err(err)?;
        let text = format!("{} {}{}", key.0, key.1, " x".repeat(tokens as usize));
        self.contexts.append(&ctx, Part::Text(text)).map_err(err)?;
        let hash = self.contexts.seal(&ctx, SegmentKind::User).map_err(err)?;
        let snapshot = Arc::new(self.contexts.snapshot_pinned(&ctx).map_err(err)?);
        Ok(self
            .state
            .with(|s| s.prefixes.entry(key).or_insert((hash, snapshot)).clone()))
    }
    fn submit(
        &self,
        job: &Invocation,
        input: &Input,
        cached: u64,
        interval: Arc<RequestInterval>,
    ) -> Result<ObjectId, String> {
        let mut segments = Vec::new();
        let mut sources = Vec::new();
        for (length, count) in [(1024, cached / 1024), (cached % 1024, 1)] {
            if length == 0 || count == 0 {
                continue;
            }
            let (hash, source) = self.prefix(job, length)?;
            sources.push(source);
            segments.extend((0..count).map(|_| Segment::Sealed {
                kind: SegmentKind::System,
                hash,
            }));
        }
        segments.push(Segment::Open(OpenSegment {
            kind: SegmentKind::User,
            parts: vec![Part::Text(format!(
                "Q1_TURN {} {}",
                job.instance, job.recipe.turn
            ))],
        }));
        self.io
            .submit_with(
                Request {
                    caller: input.caller.clone(),
                    model: self.model.clone(),
                    context: ContextView {
                        context: input.context.clone(),
                        segments,
                    },
                    parameters: vec![],
                    tools: vec![Tool {
                        name: "q1_effect".into(),
                        parameter_descriptions: vec![],
                        description: "Apply this recorded turn's effects".into(),
                        signature: Signature {
                            parameters: vec![
                                Parameter::new("instance", ValueType::Text),
                                Parameter::new("turn", ValueType::Text),
                                Parameter::new("ordinal", ValueType::U64),
                            ],
                            returns: vec![],
                        },
                    }],
                },
                iface_model::SubmitOptions { sources, interval: Some(interval) },
            )
            .map_err(err)
    }
}
impl Harness for Worker {
    fn step(&self, input: Input) -> Result<Step, String> {
        let mut job = match self.enter(&input) {
            Ok(job) => job,
            Err(message) => {
                row(
                    &*self.serial,
                    json!({"kind":"turn-failed","activity":input.caller.activity.to_string(),
                                         "message":message}),
                );
                self.state
                    .with(|s| s.model_starts.remove(&input.caller.activity));
                self.observe(Observation::Failed);
                return Ok(Step {
                    calls: vec![],
                    continuation: Continuation::Finished,
                });
            }
        };
        if let Some((id, interval, evidence)) = job.request.take() {
            self.state
                .with(|s| s.model_starts.remove(&input.caller.activity));
            let Some(result) = self.io.take_result(&input.caller, &id) else {
                return Ok(self.failed(&job, "missing model result".into()));
            };
            let Some((start, Some(end))) = interval.bounds() else {
                return Ok(self.failed(
                    &job,
                    result
                        .err()
                        .map(err)
                        .unwrap_or_else(|| "missing model send or terminal timestamp".into()),
                ));
            };
            let valid = result.as_ref().is_ok_and(|chunks| {
                matches!(chunks.last(), Some(iface_model::Chunk::Finished(_)))
                    && !chunks
                        .iter()
                        .any(|c| matches!(c, iface_model::Chunk::InvalidTool { .. }))
            });
            job.model_ns += end - start;
            job.service.insert(start, end);
            if let Some(waits) = &mut job.waits {
                waits.push(("model", start, end));
            }
            self.observe(Observation::Model {
                request: id,
                copy: job.copy,
                turn: job.recipe.turn.clone(),
                start,
                end,
                evidence,
                valid,
            });
            if !valid {
                let message = result
                    .err()
                    .map(err)
                    .unwrap_or_else(|| "incomplete trace model response".into());
                return Ok(self.failed(&job, message));
            }
        }
        let continuation = loop {
            let next = job.recipe.phases.get(job.phase);
            let at_ms = next.and_then(|phase| match phase {
                Work::Tool { at_ms, .. } | Work::Model { at_ms, .. } => *at_ms,
            });
            let now = self.clock.now_ns();
            if let Some(deadline_ns) = job.timers.deadline(now, at_ms) {
                self.state
                    .with(|s| s.running.insert(input.caller.activity.clone(), job));
                break Continuation::Wait(WaitCondition::Timer { deadline_ns });
            }
            let Some(phase) = next else {
                let finished = now;
                let latency = finished - job.delivered;
                let tool_ns = job.service.within(job.delivered, finished) - job.model_ns;
                let output = job.waits.as_ref().map(|waits| {
                    let tools: Vec<_> = job
                        .recipe
                        .phases
                        .iter()
                        .filter_map(|phase| match phase {
                            Work::Tool {
                                segment, status, ..
                            } => Some((segment.as_ref(), status.as_deref())),
                            _ => None,
                        })
                        .collect();
                    let detail = json!({"instance":&*job.instance, "turn_id":&*job.recipe.turn,
                        "delivered":job.delivered, "finished":finished,
                        "wall_ns":finished-job.delivered, "model_wait_ns":job.model_ns,
                        "tool_exclusive_ns":tool_ns, "system_ns":finished-job.delivered-job.model_ns-tool_ns, "waits":**waits,"tool_effects":tools});
                    format!("agent.finished {detail}\n")
                });
                self.record(
                    Observation::Finished {
                        latency,
                        model_ns: job.model_ns,
                        tool_ns,
                        system_ns: latency - job.model_ns - tool_ns,
                    },
                    output,
                );
                break Continuation::Finished;
            };
            job.phase += 1;
            let wait = match *phase {
                Work::Tool {
                    at_ms,
                    duration_ms,
                    ref status,
                    ..
                } => {
                    let start = now;
                    let end =
                        start.saturating_add(duration_ms.unwrap_or(0).saturating_mul(1_000_000));
                    job.timers.record(at_ms, start, end);
                    job.service.insert(start, end);
                    if let Some(waits) = &mut job.waits {
                        waits.push(("tool", start, end));
                    }
                    self.observe(Observation::Tool {
                        start,
                        end,
                        recorded: duration_ms.is_some(),
                        failed: status.as_deref() == Some("failed"),
                    });
                    continue;
                }
                Work::Model {
                    cached,
                    evidence,
                    ref segment,
                    ..
                } => {
                    let interval = Arc::new(RequestInterval::default());
                    self.state.with(|s| {
                        s.model_starts.insert(
                            input.caller.activity.clone(),
                            (interval.clone(), evidence.placeholder),
                        )
                    });
                    let id = match self.submit(&job, &input, cached, interval.clone()) {
                        Ok(id) => id,
                        Err(error) => {
                            self.state
                                .with(|s| s.model_starts.remove(&input.caller.activity));
                            return Ok(self.failed(&job, error));
                        }
                    };
                    self.state.with(|s| {
                        s.segments.insert(
                            id.clone(),
                            (
                                job.instance.clone(),
                                job.recipe.turn.clone(),
                                segment.clone(),
                            ),
                        )
                    });
                    job.request = Some((id.clone(), interval, evidence));
                    WaitCondition::Model(id)
                }
            };
            self.state
                .with(|s| s.running.insert(input.caller.activity.clone(), job));
            break Continuation::Wait(wait);
        };
        Ok(Step {
            calls: vec![],
            continuation,
        })
    }
}
