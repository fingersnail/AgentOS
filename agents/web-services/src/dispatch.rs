//! Activities submit their own carriers when their registered executor can run.
use crate::err;
use agent_assembly::{Registry, RunUntilIdle};
use alloc::{string::String, sync::Arc};

pub struct Dispatch {
    commands: Option<Arc<model_harness::cli::CommandLine>>,
    idle: RunUntilIdle,
}

impl Dispatch {
    pub fn mount(r: &Registry) -> Self {
        Self {
            commands: r.get::<Arc<model_harness::cli::CommandLine>>().cloned(),
            idle: *r.require(),
        }
    }
    pub fn finish(&self) -> Result<(), String> {
        (self.idle.0)();
        self.take_error()
    }
    pub fn take_error(&self) -> Result<(), String> {
        if let Some(commands) = &self.commands {
            commands.take_error().map_err(err)?;
        }
        Ok(())
    }
}
