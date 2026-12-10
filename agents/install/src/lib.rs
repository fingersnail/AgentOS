#![no_std]
#![forbid(unsafe_code)]
//! Install the public program and web gateway entry points.

extern crate alloc;

use agent_assembly::Registry;
use alloc::{string::String, sync::Arc};
pub use agent_model::ModelOptions;
use iface_display::gateway::{GatewaySession, ProjectionDelivery};
use iface_object::ObjectId;

/// Optional boot-time provider configuration after the platform services are installed.
pub struct ConfigureWeb(pub fn(&mut Registry) -> ModelOptions);

pub use conversation_agents::{
    GatewayInterest, GatewayIoObserver, GatewaySessionObserver, ObserveGateway, ObserveGatewayIo,
    handoff, mount_tools,
};
pub use web_agent_services::{
    BrowserCalls, CandidateSink, Dispatch, MODEL_CONFIGURATION, MountedAgent, WebCandidates,
    configured_model, program,
};
#[cfg(target_os = "none")]
pub use web_agent_services::start_tool_carriers;

pub fn open_gateway(r: &Registry, chat: ObjectId) -> impl GatewaySession + ProjectionDelivery {
    webgw::gateway::Gateway::new(Arc::clone(r.require()), Arc::clone(r.require()), chat)
}

pub fn serve_gateway(r: &Registry) -> Result<(), String> {
    conversation_agents::serve_gateway(r, |chat| open_gateway(r, chat))
}

pub fn install(r: &mut Registry) {
    web_agent_services::install(
        r,
        conversation_agents::worker_workspaces,
        |r| {
            let configure = r.get::<ConfigureWeb>().map(|setup| setup.0);
            let options = configure.map(|setup| setup(r)).unwrap_or_default();
            agent_model::install(r, options)
        },
        webgw::records::install,
    );
    r.scenario("web-gateway", |r| serve_gateway(r).expect("web gateway"));
    r.scenario("run-program", program::run);
}
