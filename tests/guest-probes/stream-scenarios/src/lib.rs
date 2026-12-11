#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
use agent_assembly::Registry;

mod samples;
#[cfg(feature = "scenarios")]
mod scenarios;
#[cfg(all(feature = "scenarios", target_os = "none"))]
mod gateway_timing;

#[cfg(all(feature = "scenarios", target_os = "none"))]
pub fn configure(registry: &mut Registry) {
    use alloc::sync::Arc;
    use iface_platform::BootFiles;

    registry.provide(agent_stream_assembly::ExecutionObserver(|services| {
        services.require::<Arc<dyn BootFiles>>().get("session-spec")?;
        Some(scenarios::session::observe)
    }));
}

pub fn install(r: &mut Registry) {
    samples::install(r);
    #[cfg(feature = "scenarios")]
    install_scenarios(r);
}

#[cfg(feature = "scenarios")]
fn install_scenarios(r: &mut Registry) {
    r.scenario("stream-example", scenarios::example);
    r.scenario("stream-workloads", scenarios::workloads::run);
    #[cfg(target_os = "none")]
    r.scenario("terminal-gateway-timing", gateway_timing::run);
    #[cfg(target_os = "none")]
    {
        r.scenario("session-direct", scenarios::session::direct);
        r.scenario("session-gateway", scenarios::session::gateway);
    }
    r.scenario("stream-model-probe", scenarios::model_probe::run);
    // These workloads enter through the normal web gateway and worker tools.
    // Their named host drivers supply the public prompt and inspect its reply.
    for name in [
        "terminal-log-summary",
        "terminal-regex-log",
        "terminal-cancel-async-tasks",
        "terminal-processing-pipeline",
    ] {
        r.scenario(name, |r| r.run("m4-demo"));
    }
    r.scenario("bench-q3", scenarios::bench::q3);
    r.scenario("bench-q4", scenarios::bench::q4);
    r.scenario("stream-trial", scenarios::trial);
    r.scenario("stream-checkpoint", scenarios::checkpoint);
    r.scenario("stream-runtime", scenarios::runtime);
    r.scenario("stream-isa-extended", scenarios::extended_isa);
    r.scenario("review-03", scenarios::review::programs);
    r.scenario("review-09", scenarios::review::deleted);
    r.scenario("review-10", scenarios::review::calls);
    r.scenario("review-11", scenarios::review::tools);
    r.scenario("review-12", scenarios::review::checkpoint);
    r.scenario("stream-tools", scenarios::stream_tools);
}
