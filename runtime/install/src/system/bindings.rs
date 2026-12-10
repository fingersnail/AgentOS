use super::*;
use agent_base::sync::ThreadLock;
use agent_runtime::AgentSpec;
use core::any::Any;
use iface_activity::Activity;
use iface_measure::{Measurements, Record};
use iface_object::ObjectVersion;
use iface_platform::Locked;
use iface_program::{Entry, Program, Programs};
use iface_system_agent::{StateCell, StateFactory, SystemHost, TextModels, TraceSink};

pub(crate) struct BoundSystem {
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) environment: Arc<crate::BoundEnvironment>,
    pub(crate) programs: Arc<dyn Programs>,
    pub(crate) objects: Arc<dyn Objects>,
    pub(crate) contexts: Arc<dyn Contexts>,
    pub(crate) activities: Arc<dyn Activities>,
    pub(crate) clock: Arc<dyn Clock>,
    #[cfg(not(target_os = "none"))]
    pub(crate) periodic: Arc<crate::periodic::Periodic>,
    pub(crate) configured_model: Option<String>,
}

impl BoundSystem {
    fn create(&self, program: ObjectVersion) -> Result<ObjectId, String> {
        let context = self.contexts.create(SegmentKind::System).map_err(error)?;
        let environment = self
            .environment
            .0
            .with(|slot| slot.clone())
            .ok_or("environment service unavailable")?
            .create()
            .map_err(error)?;
        self.runtime
            .create(AgentSpec {
                program,
                context,
                environment,
                private: vec![],
            })
            .map_err(error)
    }
    pub(super) fn text_model(&self, io: Arc<dyn ModelIo>, fallback: &str) -> Arc<TextModel> {
        Arc::new(TextModel {
            model: self.configured_model.as_deref().unwrap_or(fallback).into(),
            contexts: self.contexts.clone(),
            objects: self.objects.clone(),
            io,
            activities: self.activities.clone(),
            clock: self.clock.clone(),
        })
    }
}
impl TextModels for BoundSystem {
    fn bind(
        &self,
        io: Arc<dyn ModelIo>,
        fallback_name: &str,
    ) -> Arc<dyn iface_system_agent::TextModel> {
        self.text_model(io, fallback_name)
    }
}
impl BoundSystem {
    fn mount_program(
        &self,
        name: &str,
        harness: Arc<dyn Harness>,
        inputs: iface_event::WakeInputs,
    ) -> Result<ObjectId, String> {
        let entry = Entry::Builtin(name.into());
        for rev in self.objects.list("program").map_err(error)? {
            if self.programs.read(&rev).map_err(error)?.entry == entry {
                self.runtime
                    .register_wake_inputs(&rev, harness.clone(), inputs)
                    .map_err(error)?;
                for agent in self.objects.list("agent").map_err(error)? {
                    if self.runtime.description(&agent.id).map_err(error)?.program == rev {
                        return Ok(agent.id);
                    }
                }
                return self.create(rev);
            }
        }
        let rev = self
            .programs
            .register(Program {
                entry,
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .map_err(error)?;
        self.runtime
            .register_wake_inputs(&rev, harness, inputs)
            .map_err(error)?;
        self.create(rev)
    }
}
impl SystemHost for BoundSystem {
    fn mount(&self, name: &str, harness: Arc<dyn Harness>) -> Result<ObjectId, String> {
        self.mount_program(name, harness, iface_event::WakeInputs::Single)
    }
    fn mount_batched(&self, name: &str, harness: Arc<dyn Harness>) -> Result<ObjectId, String> {
        self.mount_program(name, harness, iface_event::WakeInputs::Batch)
    }
    fn describe(&self, owner: &ObjectId) -> Result<(ObjectVersion, ObjectId), String> {
        let spec = self.runtime.description(owner).map_err(error)?;
        Ok((spec.program, spec.environment))
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        self.activities.execute(activity)
    }
    fn tick(&self) {
        #[cfg(not(target_os = "none"))]
        self.periodic.release(self.clock.now_ns());
        self.runtime.wake_one().expect("wake system Agent");
        if let Some(a) = self.activities.next(0) {
            self.execute(&a).expect("execute ready activity");
        }
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_now();
    }
}

struct Cells;
struct Cell(ThreadLock<Box<dyn Any + Send>>);
impl StateFactory for Cells {
    fn make(&self, value: Box<dyn Any + Send>) -> Box<dyn StateCell> {
        Box::new(Cell(ThreadLock::new(value)))
    }
}
impl StateCell for Cell {
    fn access(&self, visit: &mut dyn FnMut(&mut (dyn Any + Send))) {
        self.0.with(|value| visit(value.as_mut()));
    }
}

struct BoundTrace {
    clock: Arc<dyn Clock>,
    measurements: Option<Arc<dyn Measurements>>,
    cpu: fn() -> u32,
}
impl TraceSink for BoundTrace {
    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }
    fn record(&self, kind: &str, caller: &CallContext, object: &ObjectId, value: u64) {
        if let Some(sink) = &self.measurements {
            sink.record(Record {
                kind: iface_measure::names::register(kind),
                time_ns: self.clock.now_ns(),
                cpu: (self.cpu)(),
                object: Some(object.clone()),
                activity: Some(caller.activity.clone()),
                cause: None,
                value,
            });
        }
    }
}

pub(crate) fn install(
    r: &mut Registry,
    host: BoundSystem,
    measurements: Option<Arc<dyn Measurements>>,
    cpu: fn() -> u32,
) {
    let host = Arc::new(host);
    let trace = BoundTrace {
        clock: host.clock.clone(),
        measurements,
        cpu,
    };
    r.provide(SystemServices {
        host: host.clone(),
        models: host.clone(),
        trace: Arc::new(trace),
        states: Arc::new(Cells),
        cpus: crate::cpu_count(),
    });
    r.provide(host);
}
