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

pub fn worker_workspaces(r: &Registry) -> Arc<dyn PrivateWorkspaces> {
    Arc::new(team::WorkerFiles(Arc::clone(r.require())))
}

fn err(error: impl core::fmt::Debug) -> alloc::string::String {
    alloc::format!("{error:?}")
}
