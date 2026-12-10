#![no_std]
#![forbid(unsafe_code)]
//! Service bindings shared by interactive agents and applications.
extern crate alloc;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{collections::VecDeque, sync::Arc};
use iface_environment::Environments;
use iface_event::Candidate;
pub use iface_event::CandidateSink;
use iface_model::ConfiguredModel;
pub use iface_model::MODEL_CONFIGURATION;
use iface_platform::Locked;
pub mod program;
mod dispatch;
mod display_calls;
mod host;
mod mount;

pub use dispatch::Dispatch;
pub use display_calls::{Calls as BrowserCalls, pending_reply};
pub use mount::MountedAgent;
#[cfg(any(target_os = "none", test))]
mod tool_carriers;

fn err(e: impl core::fmt::Debug) -> alloc::string::String {
    alloc::format!("{e:?}")
}

pub fn configured_model(r: &Registry) -> ConfiguredModel {
    r.get::<ConfiguredModel>()
        .cloned()
        .unwrap_or_else(|| Err(MODEL_CONFIGURATION.into()))
}

pub struct WebCandidates(ThreadLock<VecDeque<Candidate>>);
impl WebCandidates {
    pub fn pop(&self) -> Option<Candidate> {
        self.0.with(VecDeque::pop_front)
    }
}

pub fn install(
    r: &mut Registry,
    workspaces: fn(&Registry) -> Arc<dyn iface_harness::PrivateWorkspaces>,
    install_model: impl FnOnce(&mut Registry) -> ConfiguredModel,
    install_records: fn(&mut Registry),
) {
    let tool_carriers = Arc::clone(r.require::<Arc<dyn iface_platform::Carriers>>());
    #[cfg(target_os = "none")]
    let tool_carriers = tool_carriers::start(tool_carriers).expect("install tool dispatch");
    host::install(r, tool_carriers.clone());
    if r.get::<CandidateSink>().is_none() {
        let queue = Arc::new(WebCandidates(ThreadLock::new(VecDeque::new())));
        r.provide(queue.clone());
        r.provide::<CandidateSink>(Arc::new(move |batch| queue.0.with(|q| q.extend(batch))));
    }
    let model = install_model(r);
    r.provide(model);
    if r.get::<Arc<dyn Environments>>().is_none() {
        return;
    }
    install_records(r);
    r.provide(display_calls::Calls::mount(r));
    if let Some(catalog) = r.get::<Arc<dyn iface_environment::Builtins>>().cloned() {
        program::install(r);
        let config = r.get::<Arc<dyn iface_platform::BootConfig>>();
        let services = model_harness::cli::ShellServices {
            max_job_lifetime_ms: config.and_then(|config| config.get("CLI_MAX_JOB_LIFETIME_MS"))
                .map(|value| value.parse::<u64>().unwrap_or(0)),
            current_cpu: r.get::<fn() -> u32>().copied().unwrap_or(|| 0),
            monitor_program: mount::builtin_program(r, "cli.monitor")
                .expect("shell monitor program"),
            carriers: tool_carriers,
            workspaces: workspaces(r),
            activities: Arc::clone(r.require()),
            env: Arc::clone(r.require()),
            catalog,
            objects: Arc::clone(r.require()),
            store: Arc::clone(r.require()),
            clock: Arc::clone(r.require()),
            entropy: Arc::clone(r.require()),
            host: Arc::clone(r.require()),
        };
        let commands = model_harness::cli::CommandLine::install_with_path(
            services,
            config.and_then(|config| config.get("PATH")),
        )
        .expect("shell and file tools");
        r.provide(commands);
        // Linux can be installed after the web assembly. Resolve its file
        // view once all installers have published their interfaces.
        r.before_run(|r| {
            if let Some(files) = r.get::<Arc<dyn iface_harness::BoundFiles>>() {
                r.require::<Arc<model_harness::cli::CommandLine>>()
                    .bind_files(files.clone());
            }
        });
    }
    r.provide(dispatch::Dispatch::mount(r));
}

#[cfg(target_os = "none")]
pub use tool_carriers::start as start_tool_carriers;
