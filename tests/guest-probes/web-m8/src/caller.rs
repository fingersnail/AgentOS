use agent_assembly::Registry;
use alloc::{string::String, sync::Arc, vec};
use iface_activity::{Activities, ResumeState, Start};
use iface_context::{Contexts, SegmentKind};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::CallContext;
use iface_object::ObjectId;
use iface_program::{Entry, Program, Programs};

struct Controller;
impl Harness for Controller {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(Step {
            calls: vec![],
            continuation: Continuation::Finished,
        })
    }
}

pub(super) fn caller(r: &Registry, env: &ObjectId, kind: SegmentKind) -> (CallContext, ObjectId) {
    let context = r.require::<Arc<dyn Contexts>>().create(kind).unwrap();
    let host = r.require::<Arc<dyn HarnessHost>>();
    let program = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin("m8-controller".into()),
            interfaces: vec![],
            origin: None,
            previous: None,
        })
        .unwrap();
    host.register(&program, Arc::new(Controller)).unwrap();
    let agent = host
        .create(program.clone(), context.clone(), env.clone())
        .unwrap();
    let activities = r.require::<Arc<dyn Activities>>();
    let parent = activities
        .create(Start {
            agent: agent.clone(),
            program,
            environment: env.clone(),
            input: None,
            cause: None,
            parent: None,
            resume: ResumeState::System {
                step: 0,
                saved: vec![],
            },
        })
        .unwrap();
    let cpu = agent_base::smp::current();
    assert_eq!(activities.next(cpu).unwrap().id, parent);
    let caller = CallContext {
        agent,
        activity: parent,
    };
    (caller, context)
}
