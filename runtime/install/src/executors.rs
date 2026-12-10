use super::*;
use alloc::{string::String, sync::Weak, vec};
use iface_activity::{Activity, EndState, EntryExecutor, ExecutorClass, WaitCondition};
use iface_environment::{Builtins, Environments};
use iface_kernel::{Call, CallContext, CallOutcome};
use iface_object::{ObjectData, ObjectVersion, Objects, Reference, ReferenceKind};

type Run = dyn Fn(&Activity) -> Result<(), String> + Send + Sync;
struct Native {
    activities: Weak<dyn Activities>,
    objects: Weak<dyn Objects>,
    harness: Option<Weak<Runtime>>,
    run: Box<Run>,
}
impl EntryExecutor for Native {
    fn launch(
        &self,
        caller: &CallContext,
        program: &ObjectVersion,
        _: &Entry,
        environment: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        let pin = self
            .objects
            .upgrade()
            .ok_or(ObjectError::NotFound)?
            .retain_version(program)?;
        self.activities
            .upgrade()
            .ok_or(ObjectError::NotFound)?
            .create_with_attachment(
                Start {
                    agent: caller.agent.clone(),
                    program: program.clone(),
                    environment: environment.clone(),
                    input: input.cloned(),
                    parent: Some(caller.activity.clone()),
                    cause: None,
                    resume: ResumeState::System {
                        step: 0,
                        saved: vec![],
                    },
                },
                Arc::new(pin),
            )
            .map_err(|_| ObjectError::InvalidData)
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        (self.run)(activity)
    }
    fn terminated(&self, activity: &Activity, _: &EndState) {
        if let Some(runtime) = self.harness.as_ref().and_then(Weak::upgrade) {
            runtime.harness_terminated(activity);
        } else if activity.start.parent.is_some()
            && let Some(activities) = self.activities.upgrade()
        {
            let _ = activities.release(&activity.id, iface_activity::ReleaseWhen::WithParent);
        }
    }
}

pub(super) struct Catalog(ThreadLock<Option<Weak<dyn Builtins>>>);
pub(super) fn bind_catalog(r: &Registry) {
    if let Some(catalog) = r.get::<Arc<dyn Builtins>>() {
        r.require::<Arc<Catalog>>()
            .0
            .with(|bound| *bound = Some(Arc::downgrade(catalog)));
    }
}

struct Builtin {
    runtime: Weak<Runtime>,
    programs: Weak<dyn Programs>,
    objects: Weak<dyn Objects>,
    activities: Weak<dyn Activities>,
    catalog: Arc<Catalog>,
}
impl Builtin {
    fn result(&self, values: Vec<Value>) -> Result<Option<ObjectId>, String> {
        match values.as_slice() {
            [] => Ok(None),
            [Value::Object(id)] => Ok(Some(id.clone())),
            _ => {
                let references = values
                    .iter()
                    .filter_map(|value| match value {
                        Value::Object(id) => Some(Reference {
                            target: id.clone(),
                            kind: ReferenceKind::Ordinary,
                        }),
                        _ => None,
                    })
                    .collect();
                let bytes = serde_json::to_vec(&values).map_err(system::error)?;
                Ok(Some(
                    self.objects
                        .upgrade()
                        .ok_or("objects closed")?
                        .create("program-result", ObjectData { bytes, references })
                        .map_err(system::error)?
                        .id,
                ))
            }
        }
    }
    fn call(
        &self,
        a: &Activity,
        runtime: &Runtime,
        env: Option<&dyn Environments>,
    ) -> Result<CallOutcome, String> {
        let program = self
            .programs
            .upgrade()
            .ok_or("programs closed")?
            .read(&a.start.program)
            .map_err(system::error)?;
        let Entry::Builtin(name) = program.entry else {
            return Err("expected builtin entry".into());
        };
        let caller = CallContext {
            agent: a.start.agent.clone(),
            activity: a.id.clone(),
        };
        let arguments: Vec<_> = a.start.input.iter().cloned().map(Value::Object).collect();
        if let Some(catalog) = self.catalog.0.with(|s| s.as_ref()?.upgrade()) {
            return catalog
                .invoke(&caller, Call { name, arguments })
                .map_err(system::error);
        }
        if let Some(env) = env
            && let Ok(slot) = env.find(&a.start.environment, &name)
        {
            return env
                .invoke(&caller, &a.start.environment, slot, arguments)
                .map_err(system::error);
        }
        runtime
            .invoke(&caller, Call { name, arguments })
            .map_err(system::error)
    }
    fn advance(&self, a: &Activity, activities: &dyn Activities) -> Result<(), String> {
        let runtime = self.runtime.upgrade().ok_or("runtime closed")?;
        let env = runtime.environments();
        let ResumeState::System { step, saved } = &a.resume else {
            return Err("expected builtin continuation".into());
        };
        let result = if *step == 0 {
            self.call(a, &runtime, env.as_deref())?
        } else {
            let request = serde_json::from_slice(saved).map_err(system::error)?;
            match env.as_ref().and_then(|e| e.take_reply_result(&a.id, &request)) {
                Some(reply) => CallOutcome::Returned(reply.map_err(system::error)?),
                None => CallOutcome::Pending(request),
            }
        };
        match result {
            CallOutcome::Returned(values) => activities
                .finish(&a.id, EndState::Completed(self.result(values)?))
                .map_err(system::error),
            CallOutcome::Pending(request) => {
                let resume = ResumeState::System {
                    step: 1,
                    saved: serde_json::to_vec(&request).map_err(system::error)?,
                };
                let on = WaitCondition::InterfaceReply(request.clone());
                activities
                    .wait(&a.id, resume, on.clone())
                    .map_err(system::error)?;
                if env.is_some_and(|e| e.reply_ready(&a.id, &request)) {
                    activities.signal(&on);
                }
                Ok(())
            }
        }
    }
    fn execute(&self, a: &Activity) -> Result<(), String> {
        let activities = self.activities.upgrade().ok_or("activities closed")?;
        if let Err(e) = self.advance(a, &*activities) {
            activities
                .finish(&a.id, EndState::Failed(e))
                .map_err(system::error)?;
        }
        Ok(())
    }
}

pub(super) fn install(
    runtime: &Arc<Runtime>,
    activities: &Arc<dyn Activities>,
    programs: &Arc<dyn Programs>,
    objects: &Arc<dyn Objects>,
    builtins: Option<Weak<dyn Builtins>>,
) -> Arc<Catalog> {
    let weak = Arc::downgrade(activities);
    let weak_runtime = Arc::downgrade(runtime);
    let objects = Arc::downgrade(objects);
    let catalog = Arc::new(Catalog(ThreadLock::new(builtins)));
    let builtin = Builtin {
        runtime: weak_runtime.clone(),
        programs: Arc::downgrade(programs),
        objects: objects.clone(),
        activities: weak.clone(),
        catalog: catalog.clone(),
    };
    activities
        .register_category(
            ExecutorClass::BUILTIN,
            Arc::new(Native {
                activities: weak.clone(),
                objects: objects.clone(),
                harness: None,
                run: Box::new(move |a| builtin.execute(a)),
            }),
        )
        .expect("builtin executor");
    activities
        .register_category(
            ExecutorClass::HARNESS,
            Arc::new(Native {
                activities: weak,
                objects,
                harness: Some(weak_runtime.clone()),
                run: Box::new(move |a| {
                    weak_runtime
                        .upgrade()
                        .ok_or("runtime closed")?
                        .run_claimed(a)
                        .map_err(system::error)
                }),
            }),
        )
        .expect("Harness executor");
    catalog
}
