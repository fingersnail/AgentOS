//! A program controller sleeps on the terminal states of the program and its guard.
use super::{RunMode, err, invoke};
use crate::{Dispatch, mount::builtin_program};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_activity::{
    Activities, Activity, EndState, EntryExecutor, ExecutorCategory, ExecutorClass, ReleaseWhen,
    ResumeState, Start, State, WaitCondition,
};
use iface_environment::Builtins;
use iface_event::EventSource;
use iface_kernel::{Call, CallContext, Value};
use iface_object::{CompletionWait, ObjectId, ObjectVersion, Objects};
use iface_platform::{Clock, Locked};

type Output = (i64, Vec<u8>);
type ReadOutput =
    fn(&dyn Builtins, &dyn Objects, &CallContext, &ObjectId, &EndState) -> Result<Output, String>;

struct JobState {
    call: Option<Call>,
    child: Option<ObjectId>,
    guard: Option<ObjectId>,
    output: Option<Result<Output, String>>,
}

struct Job {
    state: ThreadLock<JobState>,
    mode: RunMode,
    read: ReadOutput,
    done: AtomicU64,
    waiter: Arc<dyn CompletionWait>,
}

struct Launcher {
    activities: Arc<dyn Activities>,
    builtins: Arc<dyn Builtins>,
    objects: Arc<dyn Objects>,
    clock: Arc<dyn Clock>,
    program: ObjectVersion,
    pending: ThreadLock<BTreeMap<ObjectId, Arc<Job>>>,
}

struct Executor(Weak<Launcher>);

pub(crate) fn install(r: &mut Registry) {
    let category = ExecutorCategory("program.controller");
    let launcher = Arc::new(Launcher {
        activities: Arc::clone(r.require()),
        builtins: Arc::clone(r.require()),
        objects: Arc::clone(r.require()),
        clock: Arc::clone(r.require()),
        program: builtin_program(r, category.0).expect("program controller revision"),
        pending: ThreadLock::new(BTreeMap::new()),
    });
    let class = ExecutorClass {
        category,
        precedence: 0,
        entry: |_, _| false,
        continuation: |_| false,
    };
    launcher
        .activities
        .register_category(class, Arc::new(Executor(Arc::downgrade(&launcher))))
        .expect("program controller executor");
    launcher
        .activities
        .bind_program_category(&launcher.program, category)
        .expect("bind program controller");
    r.provide(launcher);
}

pub(super) fn run(
    r: &Registry,
    owner: &ObjectId,
    parent: Option<&ObjectId>,
    environment: &ObjectId,
    call: Call,
    mode: RunMode,
    read: ReadOutput,
) -> Result<Output, String> {
    r.require::<Dispatch>().take_error()?;
    let launcher = r.require::<Arc<Launcher>>();
    let job = Arc::new(Job {
        state: ThreadLock::new(JobState {
            call: Some(call),
            child: None,
            guard: None,
            output: None,
        }),
        mode,
        read,
        done: AtomicU64::new(0),
        waiter: Arc::clone(r.require()),
    });
    let start = launcher.start(owner, environment, parent);
    // Install the completion destination before a carrier or cancelling parent can see the ID.
    let reservation = launcher.activities.reserve_creation(start).map_err(err)?;
    let id = reservation.id().clone();
    launcher
        .pending
        .with(|jobs| jobs.insert(id.clone(), job.clone()));
    if let Err(error) = launcher
        .activities
        .publish_reserved(reservation, vec![], None)
    {
        launcher.pending.with(|jobs| jobs.remove(&id));
        return Err(err(error));
    }
    launcher.activities.delegate_to_executor(&id);
    while job.done.load(Ordering::Acquire) == 0 {
        job.waiter.wait(&job.done, 0);
    }
    let _ = launcher.activities.release(&id, ReleaseWhen::Now);
    job.state
        .with(|state| state.output.take())
        .ok_or("missing program output")?
}

impl Launcher {
    fn start(&self, owner: &ObjectId, environment: &ObjectId, parent: Option<&ObjectId>) -> Start {
        Start {
            agent: owner.clone(),
            environment: environment.clone(),
            program: self.program.clone(),
            parent: parent.cloned(),
            input: None,
            cause: None,
            resume: ResumeState::System {
                step: 0,
                saved: Vec::new(),
            },
        }
    }

    fn advance(&self, parent: &Activity, job: &Job) -> Result<Option<Output>, String> {
        let caller = CallContext {
            agent: parent.start.agent.clone(),
            activity: parent.id.clone(),
        };
        let (call, child, guard) = job
            .state
            .with(|s| (s.call.take(), s.child.clone(), s.guard.clone()));
        let child = if let Some(call) = call {
            let values = invoke(self.builtins.as_ref(), &caller, &call.name, call.arguments)?;
            let [Value::Object(id)] = values.as_slice() else {
                return Err(format!("invalid {} response", call.name));
            };
            job.state.with(|s| s.child = Some(id.clone()));
            self.activities.delegate_to_executor(id);
            id.clone()
        } else {
            child.ok_or("missing program child")?
        };

        let activity = self.activities.get_shared(&child).map_err(err)?;
        if let State::Ended(end) = &activity.state {
            return (job.read)(
                self.builtins.as_ref(),
                self.objects.as_ref(),
                &caller,
                &child,
                end,
            )
            .map(Some);
        }
        let guard = if let Some(id) = guard {
            match &self.activities.get_shared(&id).map_err(err)?.state {
                State::Ended(EndState::Failed(reason)) => return Err(reason.clone()),
                State::Ended(EndState::Cancelled) => {
                    return Err("program guard was cancelled".into());
                }
                _ => {}
            }
            id
        } else {
            let guard = match job.mode {
                RunMode::Standalone => Guard::Binding(child.clone()),
                RunMode::Session { timeout_ns } => {
                    Guard::Deadline(self.clock.now_ns().saturating_add(timeout_ns))
                }
            };
            let start = self.start(&caller.agent, &parent.start.environment, Some(&parent.id));
            let id = self
                .activities
                .create_with_attachment(start, Arc::new(guard))
                .map_err(err)?;
            job.state.with(|s| s.guard = Some(id.clone()));
            self.activities.delegate_to_executor(&id);
            id
        };
        // wait_any checks both terminal states while installing the dependency edges.
        self.activities
            .wait_any(&parent.id, parent.resume.clone(), &[child, guard])
            .map_err(err)?;
        Ok(None)
    }
}

enum Guard {
    Binding(ObjectId),
    Deadline(u64),
}

impl Guard {
    fn check(&self, launcher: &Launcher, guard: &Activity) -> Result<Option<EndState>, String> {
        let activities = &launcher.activities;
        match self {
            Self::Deadline(at) => {
                if launcher.clock.now_ns() >= *at {
                    return Ok(Some(EndState::Failed("program timed out".into())));
                }
                activities
                    .wait(
                        &guard.id,
                        guard.resume.clone(),
                        WaitCondition::Timer { deadline_ns: *at },
                    )
                    .map_err(err)?;
            }
            Self::Binding(child) => {
                let state = activities.get_shared(child).map_err(err)?;
                match &state.state {
                    State::Waiting(WaitCondition::Binding { name, .. }) => {
                        return Ok(Some(EndState::Failed(format!(
                            "unbound program input: {name}"
                        ))));
                    }
                    State::Ended(_) => return Ok(Some(EndState::Completed(None))),
                    _ => {}
                }
                let source = EventSource {
                    kind: "activity.state".into(),
                    source: child.clone(),
                };
                let wait = activities
                    .wait_for_events(&guard.id, guard.resume.clone(), &[source])
                    .map_err(err)?;
                // A bind wait or exit may already have occurred before the exact-source subscription.
                if !activities.get_shared(child).is_ok_and(|a| {
                    !matches!(
                        a.state,
                        State::Waiting(WaitCondition::Binding { .. }) | State::Ended(_)
                    )
                }) {
                    activities.interrupt_wait(&guard.id, &wait);
                }
            }
        }
        Ok(None)
    }
}

impl EntryExecutor for Executor {
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        let launcher = self.0.upgrade().ok_or("program launcher closed")?;
        let job = launcher
            .pending
            .with(|jobs| jobs.get(&activity.id).cloned());
        let end = if let Some(job) = job {
            match launcher.advance(activity, &job) {
                Ok(None) => return Ok(()),
                Ok(Some(output)) => {
                    job.state.with(|s| s.output = Some(Ok(output)));
                    EndState::Completed(None)
                }
                Err(reason) => EndState::Failed(reason),
            }
        } else {
            let guard = launcher
                .activities
                .attachment(&activity.id)
                .and_then(|value| value.downcast::<Guard>().ok())
                .ok_or("missing program guard")?;
            match guard.check(&launcher, activity) {
                Ok(None) => return Ok(()),
                Ok(Some(end)) => end,
                Err(reason) => EndState::Failed(reason),
            }
        };
        launcher.activities.finish(&activity.id, end).map_err(err)
    }

    fn terminated(&self, activity: &Activity, end: &EndState) {
        let Some(launcher) = self.0.upgrade() else {
            return;
        };
        let Some(job) = launcher.pending.with(|jobs| jobs.remove(&activity.id)) else {
            return;
        };
        let (child, guard) = job.state.with(|s| {
            match end {
                EndState::Completed(_) => {}
                EndState::Failed(reason) => s.output = Some(Err(reason.clone())),
                EndState::Cancelled => {
                    s.output = Some(Err("program controller was cancelled".into()))
                }
            }
            (s.child.take(), s.guard.take())
        });
        if let Some(id) = guard {
            let _ = launcher.activities.cancel(&id);
            let _ = launcher.activities.release(&id, ReleaseWhen::Now);
        }
        if let Some(id) = child {
            if !matches!(end, EndState::Completed(_)) {
                let _ = launcher.activities.cancel(&id);
            }
            let _ = launcher.activities.release(&id, ReleaseWhen::Now);
        }
        job.done.store(1, Ordering::Release);
        job.waiter.notify_generation(&job.done);
    }
}
