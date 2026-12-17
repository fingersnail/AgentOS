#![no_std]
#![forbid(unsafe_code)]
//! One model-driven wake activity. Model I/O owns streaming into the open
//! segment. The Harness owns turns, tool execution and correlated tool results.
extern crate alloc;

mod admission;
mod context;
mod journal;
pub use context::{summary as event_summary, values_json};
pub mod cli;
#[cfg(test)]
mod tests;

use alloc::{boxed::Box, collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, EndState, State, WaitCondition};
use iface_context::{ContextView, Contexts, Part, SegmentKind};
use iface_environment::{Environments, Implementor, Target, ToolExecution};
use iface_harness::{Continuation, Harness, Input, Reply, Step};
use iface_kernel::{CallContext, CallError, CallOutcome, Value};
use iface_model::{Chunk, ModelIo, Request, SubmitOptions, Tool};
use iface_object::{ObjectId, Objects};
use journal::{Invocation, Offered, Phase, Turn};

pub const EMPTY_MODEL_REPLY: &str = "The model did not return any content that can be displayed.";
/// Stable failure code for observers deciding whether another agent may take over.
pub const MODEL_OUTCOME_UNKNOWN: &str = "model.outcome_unknown";
pub const MODEL_REQUEST_REJECTED: &str = "model.request_rejected";
pub const UNEXPECTED_TOOL_REPLY: &str = "This round requires a text decision, but the model returned a tool call.";

pub struct Services {
    pub activities: Arc<dyn Activities>,
    pub contexts: Arc<dyn Contexts>,
    pub model: Arc<dyn ModelIo>,
    pub environments: Arc<dyn Environments>,
}

pub struct Config {
    pub model: String,
    pub parameters: Vec<(String, Value)>,
    /// Maximum model requests in one turn, when the caller sets a round budget.
    pub max_rounds: Option<u64>,
    /// Consecutive failed model rounds, including tool batches with no successful call.
    pub max_consecutive_errors: u16,
    pub reply_to_sender: bool,
    /// Each wake reads the Agent's current context and writes its own transcript.
    pub fork_per_activity: bool,
    pub offer_tools: bool,
    /// Size of the worker window, excluding an oversized mandatory input or model call.
    pub history_bytes: Option<usize>,
}
impl Config {
    pub fn new(model: String) -> Self {
        Self {
            model,
            parameters: vec![],
            max_rounds: Some(16),
            max_consecutive_errors: 3,
            reply_to_sender: false,
            fork_per_activity: false,
            offer_tools: true,
            history_bytes: None,
        }
    }
}

pub enum Notice<'a> {
    Request {
        round: u64,
        id: &'a ObjectId,
        tools: &'a [Tool],
    },
    Call {
        id: &'a str,
        name: &'a str,
        arguments: &'a Result<Vec<Value>, String>,
    },
    Result {
        id: &'a str,
        name: &'a str,
        success: bool,
        values: &'a [Value],
        text: &'a str,
    },
    Finished(&'a str),
    Failed(&'a str),
}
pub trait Observer: Send + Sync {
    /// Render an admitted wake for the transcript. Applications can include
    /// typed references from the validated origin alongside its user-visible text.
    fn wake_parts(&self, _source: &ObjectId, summary: String) -> Vec<Part> {
        vec![Part::Text(summary)]
    }

    /// The activity's turn changed during this step.
    fn dirty_step(&self, _activity: &ObjectId) {}

    /// The activity's publicly readable snapshot has just been replaced.
    fn snapshot_published(&self, _activity: &ObjectId) {}

    /// Select or order the history for a request on the same writable context.
    fn prepare_view(&self, _source: &ObjectId, _view: &mut ContextView) -> Result<(), String> {
        Ok(())
    }

    /// Recheck a wake after its preceding context writer finishes. A queued
    /// notification may refer to a delegation that has since terminated.
    fn accepts_wake(&self, _caller: &CallContext, _source: &ObjectId) -> Result<bool, String> {
        Ok(true)
    }

    /// Validate the event that started this turn, even after a context wait.
    fn accepts_event(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        _event: &iface_event::Event,
    ) -> Result<bool, String> {
        self.accepts_wake(caller, source)
    }

    /// A synchronous environment call has returned on its executing carrier.
    /// Resuming the waiting Harness can occur after other activities run.
    fn returned(&self, _source: &ObjectId, _name: &str) {}

    /// Choose the destination for this wake's progress and reply. Child
    /// activities can continue an existing conversation after its first wake.
    fn origin(
        &self,
        _caller: &CallContext,
        event: &iface_event::Event,
    ) -> Result<ObjectId, String> {
        Ok(event.source.clone())
    }

    /// Related wakes arriving while tools are running can enter the next
    /// request once every result has been paired with its assistant call.
    fn followups(
        &self,
        _caller: &CallContext,
        _origin: &ObjectId,
    ) -> Result<Vec<iface_event::Event>, String> {
        Ok(Vec::new())
    }

    /// Acknowledge the peeked prefix only after submitting the transcript.
    fn acknowledge_followups(&self, _caller: &CallContext, _events: &[iface_event::Event]) {}

    /// Complete delivery-specific effects before recording the tool reply.
    fn complete_tool(
        &self,
        _caller: &CallContext,
        _source: &ObjectId,
        _kernel: Option<&str>,
        result: Result<Vec<Value>, CallError>,
    ) -> Result<Vec<Value>, CallError> {
        result
    }

    /// An unfinished delivery can continue on the same turn and round budget.
    fn missing_delivery(&self, _source: &ObjectId) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn observe(
        &self,
        caller: &CallContext,
        source: &ObjectId,
        notice: Notice<'_>,
    ) -> Result<(), String>;
}

pub struct ModelHarness {
    services: Services,
    config: Config,
    observer: Arc<dyn Observer>,
    dispatch: Option<Arc<dyn ToolDispatch>>,
    objects: Option<Arc<dyn Objects>>,
}

/// Execute an environment invocation on a fresh carrier with the submitting
/// activity's identity. Completion arrives through its ordinary reply mailbox.
pub type ToolOperation = Box<dyn FnOnce() -> Result<CallOutcome, CallError> + Send>;
pub trait ToolDispatch: Send + Sync {
    fn submit(
        &self,
        activity: &ObjectId,
        operation: ToolOperation,
    ) -> Result<CallOutcome, CallError>;
}

fn failure(e: impl core::fmt::Debug) -> String {
    format!("{e:?}")
}
fn model_failure(error: &iface_model::ModelError) -> String {
    match error {
        iface_model::ModelError::OutcomeUnknown => MODEL_OUTCOME_UNKNOWN.into(),
        iface_model::ModelError::RequestRejected { .. } => MODEL_REQUEST_REJECTED.into(),
        other => failure(other),
    }
}
fn step(continuation: Continuation) -> Step {
    Step {
        calls: Vec::new(),
        continuation,
    }
}
fn wait_tool(request: &ObjectId) -> Step {
    let on = if request.kind == "activity" {
        WaitCondition::Activity(request.clone())
    } else {
        WaitCondition::InterfaceReply(request.clone())
    };
    step(Continuation::Wait(on))
}

impl ModelHarness {
    pub fn new(services: Services, config: Config, observer: Arc<dyn Observer>) -> Self {
        Self {
            services,
            config,
            observer,
            dispatch: None,
            objects: None,
        }
    }
    pub fn with_dispatch(mut self, dispatch: Arc<dyn ToolDispatch>) -> Self {
        self.dispatch = Some(dispatch);
        self
    }
    pub fn with_objects(mut self, objects: Arc<dyn Objects>) -> Self {
        self.objects = Some(objects);
        self
    }

    fn slot(&self, activity: &ObjectId) -> Result<Arc<journal::SavedTurn>, String> {
        let activities = &self.services.activities;
        let slot = activities
            .attachment(activity)
            .and_then(|attachment| attachment.downcast::<iface_harness::TurnSlot>().ok())
            .ok_or("model wake requires a TurnSlot")?;
        slot.state(|| {
            Arc::new(journal::SavedTurn::new(
                Arc::as_ptr(activities) as *const () as usize,
                activity.clone(),
                Arc::downgrade(&self.services.model),
            ))
        })
        .ok_or_else(|| "incompatible wake attachment".into())
    }
}

struct RunningTurn<'a> {
    harness: &'a ModelHarness,
    slot: Arc<journal::SavedTurn>,
}
impl core::ops::Deref for RunningTurn<'_> {
    type Target = ModelHarness;
    fn deref(&self) -> &Self::Target {
        self.harness
    }
}
impl RunningTurn<'_> {
    fn edit_context(&self, edit: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let Some(objects) = &self.objects else {
            return edit();
        };
        let mut edit = Some(edit);
        let mut result = Ok(());
        objects
            .try_batch_changes(&mut || {
                result = edit.take().expect("one context edit")();
            })
            .map_err(failure)?;
        result
    }

    fn request(
        &self,
        input: &Input,
        t: &mut Turn,
        transcript: impl FnOnce() -> Result<(), String>,
    ) -> Result<Step, String> {
        if self.config.max_rounds.is_some_and(|limit| t.round >= limit) {
            return Err("model round limit".into());
        }
        t.round = t
            .round
            .checked_add(1)
            .ok_or("model round counter exhausted")?;
        let mut tools = Vec::new();
        t.offered.clear();
        let bindings = if self.config.offer_tools {
            self.services
                .environments
                .interface_bindings(&input.environment)
                .map_err(failure)?
        } else {
            Vec::new()
        };
        for info in bindings {
            let b = info.binding;
            let Target::Interface(i) = b.target else {
                continue;
            };
            let kernel = match i.implementor {
                Implementor::Kernel { name } => Some(name),
                _ => None,
            };
            t.offered.insert(
                b.name.clone(),
                Offered {
                    slot: b.slot,
                    kernel,
                },
            );
            let (description, parameter_descriptions) = info
                .doc
                .map(|d| (d.description, d.parameters))
                .unwrap_or_default();
            tools.push(Tool {
                name: b.name,
                description,
                parameter_descriptions,
                signature: i.signature,
            });
        }
        // Publish the complete transcript edit before submitting its view.
        agent_base::timing::mark(
            "turn.prompt_commit_begin",
            input.caller.activity.random as u64,
            t.round,
        );
        self.edit_context(transcript)?;
        agent_base::timing::mark(
            "turn.prompt_commit_end",
            input.caller.activity.random as u64,
            t.round,
        );
        let (mut view, snapshot) = context::window_view(
            self.services.contexts.as_ref(),
            &input.context,
            self.config.history_bytes,
        )?;
        self.observer.prepare_view(&t.source, &mut view)?;
        let id = self
            .services
            .model
            .submit_turn(
                Request {
                    caller: input.caller.clone(),
                    context: view,
                    model: self.config.model.clone(),
                    parameters: self.config.parameters.clone(),
                    tools: tools.clone(),
                },
                SubmitOptions { sources: vec![Arc::new(snapshot)], interval: None },
            )
            .map_err(|e| model_failure(&e))?;
        t.phase = Phase::Model(id.clone());
        let result = self.observer.observe(
            &input.caller,
            &t.source,
            Notice::Request {
                round: t.round,
                id: &id,
                tools: &tools,
            },
        );
        if let Err(error) = result {
            let _ = self.services.model.cancel(&id);
            return Err(error);
        }
        Ok(step(Continuation::Wait(WaitCondition::Model(id))))
    }

    fn invoke(
        &self,
        input: &Input,
        t: &Turn,
        invocation: &Invocation,
    ) -> Result<CallOutcome, CallError> {
        let arguments = invocation.args.clone().map_err(CallError::Failed)?;
        let offered = t
            .offered
            .get(&invocation.name)
            .ok_or(CallError::UnknownInterface)?;
        let b = self
            .services
            .environments
            .resolve(&input.environment, offered.slot)
            .map_err(|_| CallError::UnknownInterface)?;
        let Target::Interface(i) = b.target else {
            return Err(CallError::UnknownInterface);
        };
        if b.name != invocation.name {
            return Err(CallError::UnknownInterface);
        }
        let carrier = match (i.implementor, &offered.kernel) {
            (Implementor::Kernel { name }, Some(pinned)) if &name == pinned => {
                self.dispatch.as_ref().filter(|_| {
                    self.services.environments.tool_execution(&name) == ToolExecution::Carrier
                })
            }
            (Implementor::Kernel { .. }, _) | (_, Some(_)) => {
                return Err(CallError::UnknownInterface);
            }
            (Implementor::Device(_), None) => self.dispatch.as_ref(),
            (Implementor::Agent(_) | Implementor::Stream { .. }, None) => None,
        };
        let slot = offered.slot;
        if let Some(carrier) = carrier {
            let environments = self.services.environments.clone();
            let observer = self.observer.clone();
            let (caller, view) = (input.caller.clone(), input.environment.clone());
            let (source, name) = (t.source.clone(), invocation.name.clone());
            return carrier.submit(
                &input.caller.activity,
                Box::new(move || {
                    let result = environments.invoke(&caller, &view, slot, arguments);
                    if matches!(&result, Ok(CallOutcome::Returned(_))) {
                        observer.returned(&source, &name);
                    }
                    result
                }),
            );
        }
        // A mechanism runs on the caller. A mechanism that starts a child
        // returns the child's own request for the ordinary interface wait.
        let result =
            self.services
                .environments
                .invoke(&input.caller, &input.environment, slot, arguments);
        if matches!(&result, Ok(CallOutcome::Returned(_))) {
            self.observer.returned(&t.source, &invocation.name);
        }
        result
    }

    fn result(
        &self,
        input: &Input,
        t: &mut Turn,
        result: Result<CallOutcome, CallError>,
    ) -> Result<Option<Step>, String> {
        let result = match result {
            Ok(CallOutcome::Pending(request)) => self
                .services
                .environments
                .take_reply_result(&input.caller.activity, &request)
                .map(|r| r.map(CallOutcome::Returned))
                .unwrap_or(Ok(CallOutcome::Pending(request))),
            other => other,
        };
        let call = t.calls.front().ok_or("missing outstanding tool call")?;
        let returned = match result {
            Ok(CallOutcome::Pending(request)) => {
                t.phase = Phase::Interface(request.clone());
                return Ok(Some(wait_tool(&request)));
            }
            Ok(CallOutcome::Returned(values)) => Ok(values),
            Err(error) => Err(error),
        };
        let kernel = t
            .offered
            .get(&call.name)
            .and_then(|offered| offered.kernel.as_deref());
        let returned = self
            .observer
            .complete_tool(&input.caller, &t.source, kernel, returned);
        let (success, text, values) = match returned {
            Ok(values) => {
                let text = kernel
                    .and_then(|name| cli::structured(name, &values))
                    .unwrap_or_else(|| context::result_text(&values));
                (true, text, values)
            }
            Err(e) => (false, format!("tool error: {e:?}"), Vec::new()),
        };
        self.edit_context(|| {
            context::tool_result(
                self.services.contexts.as_ref(),
                &input.context,
                &call.id,
                &text,
            )
        })?;
        self.observer.observe(
            &input.caller,
            &t.source,
            Notice::Result {
                id: &call.id,
                name: &call.name,
                success,
                values: &values,
                text: &text,
            },
        )?;
        t.calls.pop_front();
        t.tool_batch_succeeded |= success;
        // The model can correct a failed lookup only after seeing the results
        // of its whole batch. Pending interface calls resume the same batch.
        if t.calls.is_empty() {
            if t.tool_batch_succeeded {
                t.failures = 0;
            } else {
                t.failures = t.failures.saturating_add(1);
                if t.failures >= self.config.max_consecutive_errors {
                    return Err("consecutive tool failure limit".into());
                }
            }
        }
        Ok(None)
    }

    fn tools(&self, input: &Input, t: &mut Turn) -> Result<Step, String> {
        while let Some(call) = t.calls.front() {
            self.observer.observe(
                &input.caller,
                &t.source,
                Notice::Call {
                    id: &call.id,
                    name: &call.name,
                    arguments: &call.args,
                },
            )?;
            let result = self.invoke(input, t, call);
            if let Some(wait) = self.result(input, t, result)? {
                return Ok(wait);
            }
        }
        let source = t.source.clone();
        let mut followups = Vec::new();
        let next = self.request(input, t, || {
            followups = self.observer.followups(&input.caller, &source)?;
            if followups.is_empty() {
                self.services
                    .contexts
                    .seal(&input.context, SegmentKind::Model)
                    .map(|_| ())
                    .map_err(failure)
            } else {
                context::wake(self.services.contexts.as_ref(), &input.context, &followups)
            }
        })?;
        self.observer
            .acknowledge_followups(&input.caller, &followups);
        Ok(next)
    }

    fn model_reply(
        &self,
        input: &Input,
        t: &mut Turn,
        chunks: &[Chunk],
    ) -> Result<Step, String> {
        let Some(Chunk::Finished(end)) = chunks.last() else {
            return Err("incomplete model reply".into());
        };
        end.reason.check().map_err(failure)?;
        let mut text = String::new();
        for chunk in &chunks[..chunks.len() - 1] {
            match chunk {
                Chunk::Text(s) => text.push_str(s),
                Chunk::Tool { id, call } => t.calls.push_back(Invocation {
                    id: id.clone(),
                    name: call.name.clone(),
                    args: Ok(call.arguments.clone()),
                }),
                Chunk::InvalidTool { id, name, .. } => t.calls.push_back(Invocation {
                    id: id.clone(),
                    name: name.clone(),
                    args: Err("unknown tool or invalid named arguments".into()),
                }),
                Chunk::Finished(_) => return Err("multiple terminal model chunks".into()),
            }
        }
        if !t.calls.is_empty() {
            if !self.config.offer_tools {
                return Err(UNEXPECTED_TOOL_REPLY.into());
            }
            t.tool_batch_succeeded = false;
            return self.tools(input, t);
        }
        if text.trim().is_empty() {
            return Err(EMPTY_MODEL_REPLY.into());
        }
        if let Some(reason) = self.observer.missing_delivery(&t.source)? {
            return self.request(input, t, || {
                context::wake_text(self.services.contexts.as_ref(), &input.context, reason)
            });
        }
        if self.config.reply_to_sender {
            let env = self.services.environments.as_ref();
            let slot = env
                .find(&input.environment, iface_kernel::AGENT_SEND)
                .map_err(failure)?;
            env.invoke(
                &input.caller,
                &input.environment,
                slot,
                vec![Value::Object(t.source.clone()), Value::Text(text.clone())],
            )
            .map_err(failure)?;
        }
        self.observer
            .observe(&input.caller, &t.source, Notice::Finished(&text))?;
        t.phase = Phase::Complete;
        t.offered.clear();
        Ok(step(Continuation::Finished))
    }

    fn advance(&self, input: &Input, t: &mut Turn) -> Result<Step, String> {
        match &t.phase {
            Phase::Queued => {
                let mut accepted = Vec::new();
                let mut next = t.next_wake;
                enum Admission {
                    Ready,
                    Waiting(ObjectId),
                    Finished,
                }
                let admission =
                    admission::with(&input.context, || -> Result<Admission, String> {
                        if let Some(owner) = self.slot.writer(&input.context)
                            && !Arc::ptr_eq(&owner, &self.slot)
                        {
                            // Admission reserves the identity before the first
                            // step has published a snapshot.
                            if owner.stepping.load(core::sync::atomic::Ordering::Acquire) {
                                return Ok(Admission::Waiting(owner.activity.clone()));
                            }
                            match self.services.activities.get_shared(&owner.activity) {
                                Ok(a) if !matches!(a.state, State::Ended(_)) => {
                                    return Ok(Admission::Waiting(owner.activity.clone()));
                                }
                                Ok(_) | Err(iface_activity::ActivityError::Unknown) => {}
                                Err(error) => return Err(failure(error)),
                            }
                            owner.retire_ended_writer(&input.context);
                        }
                        for (source, event) in &t.wakes[next..] {
                            if *source != t.source {
                                break;
                            }
                            next += 1;
                            if self.observer.accepts_event(&input.caller, source, event)? {
                                accepted.push(event);
                            }
                        }
                        if accepted.is_empty() {
                            return Ok(Admission::Finished);
                        }
                        self.slot.claim(&input.context);
                        Ok(Admission::Ready)
                    })?;
                t.next_wake = next;
                if matches!(admission, Admission::Finished) {
                    t.phase = Phase::Complete;
                    return Ok(step(Continuation::Finished));
                }
                if let Admission::Waiting(writer) = admission {
                    return Ok(step(Continuation::Wait(WaitCondition::Activity(writer))));
                }
                let text = accepted
                    .into_iter()
                    .map(context::summary)
                    .collect::<Vec<_>>()
                    .join("\n");
                if t.next_wake == t.wakes.len() {
                    t.wakes = Arc::from([]);
                    t.next_wake = 0;
                }
                let parts = self.observer.wake_parts(&t.source, text);
                self.request(input, t, || {
                    context::wake_parts(self.services.contexts.as_ref(), &input.context, parts)
                })
            }
            Phase::Model(id) => {
                let Some(result) = self.services.model.take_result(&input.caller, id) else {
                    return Ok(step(Continuation::Wait(WaitCondition::Model(id.clone()))));
                };
                agent_base::timing::mark(
                    "turn.model_taken",
                    id.random as u64,
                    t.source.random as u64,
                );
                if matches!(&result, Err(iface_model::ModelError::OutputLimit))
                    || matches!(&result, Ok(chunks) if matches!(chunks.last(),
                        Some(Chunk::Finished(end)) if end.reason == iface_model::FinishReason::Length))
                {
                    t.failures = t.failures.saturating_add(1);
                    if t.failures < self.config.max_consecutive_errors {
                        return self.request(input, t, || {
                            context::wake_text(
                                self.services.contexts.as_ref(),
                                &input.context,
                                "The previous model response reached its output limit.".into(),
                            )
                        });
                    }
                }
                self.model_reply(input, t, result.as_ref().map_err(model_failure)?)
            }
            Phase::Interface(id) => {
                let reply = self
                    .services
                    .environments
                    .take_reply_result(&input.caller.activity, id)
                    .map(|r| r.map(CallOutcome::Returned))
                    .or_else(|| {
                        input.results.iter().find_map(|r| match r {
                    Reply::Interface { request, result }
                        if request == id
                            && !matches!(result, Ok(CallOutcome::Pending(same)) if same == id) =>
                    {
                        Some(result.clone())
                    }
                    Reply::Child { activity, result } if activity == id => Some(match result {
                        EndState::Completed(value) => Ok(CallOutcome::Returned(
                            value.clone().into_iter().map(Value::Object).collect(),
                        )),
                        other => Err(CallError::Failed(failure(other))),
                    }),
                    _ => None,
                })
                    });
                let Some(result) = reply else {
                    return Ok(wait_tool(id));
                };
                if let Some(wait) = self.result(input, t, result)? {
                    return Ok(wait);
                }
                self.tools(input, t)
            }
            Phase::Failed(s) => Err(s.clone()),
            Phase::Complete => Ok(step(Continuation::Finished)),
        }
    }

    fn run(&self, input: &mut Input) -> Result<Step, String> {
        agent_base::timing::mark("turn.step", input.caller.activity.random as u64, 0);
        let before = self.slot.load();
        let mut t = match before.as_deref() {
            Some(saved) => {
                let t = saved.clone();
                if let Some(parent) = &t.parent_context {
                    if parent != &input.context {
                        return Err("wake parent context changed".into());
                    }
                    input.context = t.context.clone();
                }
                if t.activity != input.caller.activity
                    || t.agent != input.caller.agent
                    || t.context != input.context
                    || t.environment != input.environment
                {
                    return Err("wake identity changed".into());
                }
                if let Phase::Failed(reason) = &t.phase {
                    return Err(reason.clone());
                }
                t
            }
            None => {
                let wakes = core::mem::take(&mut input.events)
                    .into_iter()
                    .map(|event| Ok((self.observer.origin(&input.caller, &event)?, event)))
                    .collect::<Result<Vec<_>, String>>()?;
                let source = wakes
                    .first()
                    .ok_or("wake has no event or saved turn")?
                    .0
                    .clone();
                let parent_context = if self.config.fork_per_activity {
                    let objects = self
                        .objects
                        .as_ref()
                        .ok_or("fork requires object service")?;
                    let fork = self
                        .services
                        .contexts
                        .fork(&input.context)
                        .map_err(failure)?;
                    self.slot.own_fork(objects, &fork);
                    Some(core::mem::replace(&mut input.context, fork))
                } else {
                    None
                };
                Turn {
                    parent_context,
                    context: input.context.clone(),
                    agent: input.caller.agent.clone(),
                    activity: input.caller.activity.clone(),
                    environment: input.environment.clone(),
                    source,
                    round: 0,
                    failures: 0,
                    tool_batch_succeeded: false,
                    offered: BTreeMap::new(),
                    calls: Default::default(),
                    wakes: wakes.into(),
                    next_wake: 0,
                    phase: Phase::Queued,
                }
            }
        };
        let result = loop {
            let result = self.advance(input, &mut t);
            if !matches!(
                &result,
                Ok(Step {
                    continuation: Continuation::Finished,
                    ..
                })
            ) {
                break result;
            }
            let Some((source, _)) = t.wakes.get(t.next_wake) else {
                break result;
            };
            self.slot.release(&input.context);
            t.source = source.clone();
            t.round = 0;
            t.failures = 0;
            t.phase = Phase::Queued;
        };
        let publish = |turn: Turn| {
            if before.as_deref() != Some(&turn) {
                self.observer.dirty_step(&turn.activity);
                self.slot.save(turn, self.observer.as_ref());
            }
        };
        if let Err(reason) = &result {
            t.phase = Phase::Failed(reason.clone());
            let source = t.source.clone();
            // Finish publishing this failure in its original order before
            // the next writer can admit a notification for the same input.
            admission::with(&input.context, || {
                publish(t);
                self.observer
                    .observe(&input.caller, &source, Notice::Failed(reason))
            })?;
        } else {
            publish(t);
        }
        result
    }
}

impl Harness for ModelHarness {
    fn supports_event_batch(&self) -> bool {
        true
    }

    fn step(&self, mut input: Input) -> Result<Step, String> {
        use core::sync::atomic::Ordering;
        if let Ok(activity) = self.services.activities.get_shared(&input.caller.activity)
            && let State::Ended(end) = &activity.state
        {
            return match end {
                EndState::Completed(_) => Ok(step(Continuation::Finished)),
                EndState::Failed(reason) => Err(reason.clone()),
                EndState::Cancelled => Err("wake activity was cancelled".into()),
            };
        }
        let slot = self.slot(&input.caller.activity)?;
        if slot.stepping.swap(true, Ordering::Acquire) {
            return Err("activity is already stepping".into());
        }
        let running = RunningTurn {
            harness: self,
            slot,
        };
        let result = running.run(&mut input);
        let terminal = result
            .as_ref()
            .is_ok_and(|step| matches!(step.continuation, Continuation::Finished))
            || running
                .slot
                .load()
                .is_none_or(|turn| matches!(turn.phase, Phase::Complete | Phase::Failed(_)));
        let cleanup = if terminal {
            running.slot.release_fork()
        } else {
            Ok(())
        };
        running.slot.stepping.store(false, Ordering::Release);
        cleanup?;
        result
    }
}

#[cfg(feature = "observations")]
pub use journal::journal_usage;
