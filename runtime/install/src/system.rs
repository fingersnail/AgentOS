//! Boot assembly and text-model I/O shared by Rust system Harnesses.
use agent_assembly::Registry;
use agent_runtime::Runtime;
use alloc::boxed::Box;
use alloc::{format, string::String, sync::Arc, vec};
use iface_activity::{Activities, WaitCondition};
use iface_context::{Contexts, Part, Segment, SegmentKind};
use iface_harness::{Continuation, Harness, Step};
use iface_kernel::CallContext;
use iface_model::{ModelIo, Request};
use iface_object::{ObjectId, Objects};
use iface_platform::Clock;
use iface_system_agent::SystemServices;
pub use iface_system_agent::{error, step};
mod bindings;
pub(crate) use bindings::{BoundSystem, install};

/// Rebind the registered program revision after boot; its Agent owns a durable identity.
pub fn mount(r: &Registry, name: &str, harness: Arc<dyn Harness>) -> Result<ObjectId, String> {
    crate::executors::bind_catalog(r);
    r.require::<SystemServices>().host.mount(name, harness)
}

/// One private output context per request. Other writers can keep extending the
/// input context while a model streams or retries.
pub struct TextModel {
    model: String,
    contexts: Arc<dyn Contexts>,
    objects: Arc<dyn Objects>,
    io: Arc<dyn ModelIo>,
    activities: Arc<dyn Activities>,
    clock: Arc<dyn Clock>,
}
pub struct TextJob {
    service: Arc<TextModel>,
    caller: CallContext,
    scratch: ObjectId,
    request: Option<ObjectId>,
    deadline: u64,
    terminal: Option<Result<(), String>>,
    cancelled: bool,
}
impl TextModel {
    pub fn new(r: &Registry, model: &str) -> Option<Arc<Self>> {
        Some(
            r.require::<Arc<bindings::BoundSystem>>()
                .text_model(r.get::<Arc<dyn ModelIo>>()?.clone(), model),
        )
    }

    pub fn submit(
        self: &Arc<Self>,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<TextJob, String> {
        let scratch = self.contexts.create(SegmentKind::System).map_err(error)?;
        self.submit_in(scratch, caller, instructions, input, timeout_ns)
    }

    /// Takes ownership of the private, empty system context, including on failure.
    pub fn submit_in(
        self: &Arc<Self>,
        scratch: ObjectId,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<TextJob, String> {
        let mut job = TextJob {
            service: self.clone(),
            caller: caller.clone(),
            deadline: self.clock.now_ns().saturating_add(timeout_ns),
            terminal: None,
            scratch,
            request: None,
            cancelled: false,
        };
        let id = &job.scratch;
        self.contexts
            .append(id, Part::Text(instructions.into()))
            .map_err(error)?;
        self.contexts.seal(id, SegmentKind::User).map_err(error)?;
        self.contexts.append(id, Part::Text(input)).map_err(error)?;
        self.contexts.seal(id, SegmentKind::Model).map_err(error)?;
        job.request = Some(
            self.io
                .submit(Request {
                    caller: caller.clone(),
                    context: self.contexts.view(id, &[0, 1]).map_err(error)?,
                    model: self.model.clone(),
                    parameters: vec![],
                    tools: vec![],
                })
                .map_err(error)?,
        );
        self.activities
            .set_wait_deadline(
                &WaitCondition::Model(job.request.clone().expect("submitted model request")),
                Some(job.deadline),
            )
            .map_err(error)?;
        Ok(job)
    }
}
impl TextJob {
    pub fn wait(&self) -> Step {
        step(Continuation::Wait(WaitCondition::Model(
            self.request.clone().expect("live model request"),
        )))
    }

    pub fn poll(&mut self) -> Result<Option<String>, String> {
        let id = self.request.as_ref().expect("live model request");
        if self.terminal.is_none() {
            self.terminal = self
                .service
                .io
                .take_result(&self.caller, id)
                .map(|outcome| {
                    outcome
                        .map(|_| ())
                        .map_err(|e| format!("model failed {e:?}"))
                });
            if self.terminal.is_none() && self.service.clock.now_ns() >= self.deadline {
                let _ = self.service.io.cancel(id);
                self.cancelled = true;
                self.terminal = Some(Err("model timeout".into()));
            }
        }
        let Some(status) = self.terminal.clone() else {
            return Ok(None);
        };
        status?;
        let view = self
            .service
            .contexts
            .view(&self.scratch, &[2])
            .map_err(error)?;
        let [Segment::Open(body)] = view.segments.as_slice() else {
            return Err("missing model output".into());
        };
        let mut output = String::new();
        for part in &body.parts {
            let Part::Text(text) = part else {
                return Err("expected model text".into());
            };
            output.push_str(text);
        }
        Ok(Some(output))
    }
}
impl Drop for TextJob {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            let _ = self
                .service
                .activities
                .set_wait_deadline(&WaitCondition::Model(request.clone()), None);
            if !self.cancelled && !matches!(self.terminal, Some(Ok(()))) {
                let _ = self.service.io.cancel(&request);
            }
            let _ = self.service.io.take_result(&self.caller, &request);
        }
        let _ = self.service.objects.delete(&self.scratch);
    }
}

/// Drive one boot-scene iteration through the normal wake and dispatch paths.
pub fn tick(r: &Registry) {
    r.require::<SystemServices>().host.tick();
}

impl iface_system_agent::TextModel for TextModel {
    fn submit(
        self: Arc<Self>,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<Box<dyn iface_system_agent::TextJob>, String> {
        Ok(Box::new(TextModel::submit(
            &self,
            caller,
            instructions,
            input,
            timeout_ns,
        )?))
    }
    fn submit_in(
        self: Arc<Self>,
        scratch: ObjectId,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<Box<dyn iface_system_agent::TextJob>, String> {
        Ok(Box::new(TextModel::submit_in(
            &self,
            scratch,
            caller,
            instructions,
            input,
            timeout_ns,
        )?))
    }
}
impl iface_system_agent::TextJob for TextJob {
    fn wait(&self) -> Step {
        TextJob::wait(self)
    }
    fn poll(&mut self) -> Result<Option<String>, String> {
        TextJob::poll(self)
    }
}
