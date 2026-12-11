//! Each invocation runs as an activity of the owner of the pinned display.
use crate::err;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use iface_activity::{
    Activities, Activity, EndState, EntryExecutor, ExecutorCategory, ExecutorClass, ReleaseWhen,
    ResumeState, Start, WaitCondition,
};
use iface_display::DisplayVersions;
use iface_display::gateway::{BrowserReply, CommandResult, PendingReply, ReplyCompletion};
use iface_http::ReadyWake;
use iface_environment::{Environments, Slot};
use iface_kernel::{Call, CallContext, CallOutcome, Value};
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::Locked;

#[derive(Default)]
struct ReplyState {
    result: Option<CommandResult>,
    waiter: Option<ReadyWake>,
}

struct Completion(ThreadLock<ReplyState>);

impl ReplyCompletion for Completion {
    fn complete(&self, result: CommandResult) {
        let wake = self.0.with(|state| {
            state.result = Some(result);
            state.waiter.take()
        });
        if let Some(wake) = wake {
            wake();
        }
    }

    fn take(&self) -> Option<CommandResult> {
        self.0.with(|state| state.result.take())
    }

    fn notify_ready(&self, wake: ReadyWake) {
        let ready = self.0.with(|state| {
            if state.result.is_some() {
                Some(wake)
            } else {
                state.waiter = Some(wake);
                None
            }
        });
        if let Some(wake) = ready {
            wake();
        }
    }
}

/// Producers and the socket register against the same one-shot completion.
/// Run the wake outside the lock so it may immediately collect the result.
pub fn pending_reply() -> PendingReply {
    Arc::new(Completion(ThreadLock::new(ReplyState::default())))
}

struct Command {
    revision: ObjectVersion,
    slot: Slot,
    arguments: Vec<Value>,
    values: ThreadLock<Vec<Value>>,
    reply: PendingReply,
}

pub struct Calls {
    displays: Arc<dyn DisplayVersions>,
    env: Arc<dyn Environments>,
    activities: Arc<dyn Activities>,
    program: ObjectVersion,
    queued: ThreadLock<BTreeMap<ObjectId, Arc<Command>>>,
}

impl Calls {
    pub fn mount(r: &Registry) -> Arc<Self> {
        let calls = Arc::new(Self {
            displays: Arc::clone(r.require()),
            env: Arc::clone(r.require()),
            activities: Arc::clone(r.require()),
            program: super::mount::builtin_program(r, "web.display.call")
                .expect("mount display call program"),
            queued: ThreadLock::new(BTreeMap::new()),
        });
        // Only this registered revision consumes pinned browser invocations.
        let category = ExecutorCategory("web.display.call");
        calls
            .activities
            .register_category(
                ExecutorClass {
                    category,
                    precedence: 0,
                    entry: |_, _| false,
                    continuation: |_| false,
                },
                Arc::new(Executor(Arc::downgrade(&calls))),
            )
            .expect("display call executor");
        calls
            .activities
            .bind_program_category(&calls.program, category)
            .expect("display program revision");
        calls
    }

    pub fn submit(&self, revision: ObjectVersion, call: Call) -> Result<BrowserReply, String> {
        let display = self.displays.read_version(&revision).map_err(err)?;
        let slot = self
            .env
            .find(&display.environment, &call.name)
            .map_err(err)?;
        let reservation = self
            .activities
            .reserve_creation(Start {
                agent: display.owner,
                environment: display.environment,
                program: self.program.clone(),
                input: Some(revision.id.clone()),
                cause: None,
                parent: None,
                resume: ResumeState::System {
                    step: 0,
                    saved: Vec::new(),
                },
            })
            .map_err(err)?;
        let cmd = Arc::new(Command {
            revision,
            slot,
            arguments: call.arguments,
            values: ThreadLock::new(Vec::new()),
            reply: pending_reply(),
        });
        // A cancellation can reach the terminal callback as soon as the root is visible.
        let id = reservation.id().clone();
        self.queued.with(|q| q.insert(id.clone(), cmd.clone()));
        if let Err(error) = self.activities.publish_reserved(reservation, Vec::new(), None) {
            self.queued.with(|q| q.remove(&id));
            return Err(err(error));
        }
        self.activities.delegate_to_executor(&id);
        Ok(BrowserReply::Pending(cmd.reply.clone()))
    }

    fn advance(&self, activity: &Activity, cmd: &Command) -> Result<Option<Vec<Value>>, String> {
        let ResumeState::System { step, saved } = &activity.resume else {
            return Err("invalid display call continuation".into());
        };
        let request = if *step == 0 {
            let caller = CallContext {
                agent: activity.start.agent.clone(),
                activity: activity.id.clone(),
            };
            match self
                .env
                .invoke_with_resume(
                    &caller,
                    &activity.start.environment,
                    cmd.slot,
                    cmd.arguments.clone(),
                    activity.resume.clone(),
                )
                .map_err(err)?
            {
                CallOutcome::Returned(values) => return Ok(Some(values)),
                // The environment has installed a binding wait. Its continuation
                // retries this same slot and arguments, including after a racing fill.
                CallOutcome::Pending(id) if id == activity.id => return Ok(None),
                CallOutcome::Pending(request) => request,
            }
        } else {
            serde_json::from_slice(saved).map_err(err)?
        };
        if let Some(reply) = self.env.take_reply_result(&activity.id, &request) {
            return reply.map(Some).map_err(err);
        }
        let wait = WaitCondition::InterfaceReply(request.clone());
        self.activities
            .wait(
                &activity.id,
                ResumeState::System {
                    step: 1,
                    saved: serde_json::to_vec(&request).map_err(err)?,
                },
                wait.clone(),
            )
            .map_err(err)?;
        if self.env.reply_ready(&activity.id, &request) {
            self.activities.signal(&wait);
        }
        Ok(None)
    }

    fn execute(&self, activity: &Activity) -> Result<(), String> {
        let cmd = self
            .queued
            .with(|q| q.get(&activity.id).cloned())
            .ok_or("missing display call")?;
        let end = match self.advance(activity, &cmd) {
            Ok(None) => return Ok(()),
            Ok(Some(values)) => {
                cmd.values.with(|v| *v = values);
                EndState::Completed(None)
            }
            Err(e) => EndState::Failed(format!("display {:?}: {e}", cmd.revision)),
        };
        self.activities.finish(&activity.id, end).map_err(err)
    }
}

struct Executor(Weak<Calls>);
impl EntryExecutor for Executor {
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        self.0
            .upgrade()
            .ok_or("display service closed")?
            .execute(activity)
    }
    fn terminated(&self, activity: &Activity, end: &EndState) {
        if let Some(calls) = self.0.upgrade()
            && let Some(cmd) = calls.queued.with(|q| q.remove(&activity.id))
        {
            cmd.reply.complete(match end {
                EndState::Completed(_) => Ok(cmd.values.with(core::mem::take)),
                EndState::Failed(reason) => Err(reason.clone()),
                EndState::Cancelled => Err("display call cancelled".into()),
            });
            let _ = calls.activities.release(&activity.id, ReleaseWhen::Now);
        }
    }
}
