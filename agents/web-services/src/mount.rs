use crate::err;
use agent_assembly::Registry;
use alloc::{
    string::String,
    sync::Arc,
    vec::Vec,
};
use iface_context::{Contexts, Part, SegmentKind};
use iface_environment::Environments;
use iface_harness::{Harness, HarnessHost};
use iface_object::{ObjectId, ObjectVersion};
use iface_program::{Entry, Program, Programs};

pub(super) fn builtin_program(r: &Registry, entry: &str) -> Result<ObjectVersion, String> {
    r.require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin(entry.into()),
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        })
        .map_err(err)
}

#[derive(Clone)]
pub struct MountedAgent {
    pub owner: ObjectId,
    pub program: ObjectVersion,
    pub context: ObjectId,
    pub environment: ObjectId,
}

impl MountedAgent {
    pub fn attach(
        r: &Registry,
        entry: &str,
        harness: Arc<dyn Harness>,
        instruction: impl FnOnce(&ObjectId) -> String,
    ) -> Result<Self, String> {
        let host = r.require::<Arc<dyn HarnessHost>>();
        let environment = r.require::<Arc<dyn Environments>>().create().map_err(err)?;
        let contexts = r.require::<Arc<dyn Contexts>>();
        let context = contexts.create(SegmentKind::System).map_err(err)?;
        contexts
            .append(&context, Part::Text(instruction(&environment)))
            .map_err(err)?;
        contexts.seal(&context, SegmentKind::User).map_err(err)?;
        let program = builtin_program(r, entry)?;
        host.register(&program, harness)?;
        let owner = host.create(program.clone(), context.clone(), environment.clone())?;
        Ok(Self {
            owner,
            program,
            context,
            environment,
        })
    }
}
