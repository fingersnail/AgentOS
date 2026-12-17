#![no_std]
#![forbid(unsafe_code)]
//! The conversation facade and its routing, worker and inspection agents.
extern crate alloc;

use agent_assembly::Registry;
use alloc::sync::Arc;
use iface_harness::PrivateWorkspaces;

pub mod handoff;
mod persist;
mod team;

pub use team::{
    GatewayInterest, GatewayIoObserver, GatewaySessionObserver, ObserveGateway, ObserveGatewayIo,
    mount_tools, serve_gateway,
};

fn has_toolbox(boot: &dyn iface_platform::BootFiles) -> bool {
    boot.get("linux-tools.json").is_some() || boot.get("linux-tools.pack").is_some()
}

pub fn worker_workspaces(r: &Registry) -> Arc<dyn PrivateWorkspaces> {
    let native = model_harness::cli::NATIVE_TOOLS
        && r.get::<Arc<dyn iface_platform::BootFiles>>()
            .is_some_and(|boot| !has_toolbox(boot.as_ref()));
    Arc::new(team::WorkerFiles(Arc::clone(r.require()), if native { 0o022 } else { 0 }))
}

fn err(error: impl core::fmt::Debug) -> alloc::string::String {
    alloc::format!("{error:?}")
}
