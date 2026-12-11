#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;

mod cli_session;
mod development;
mod gateway;
mod measurement;
#[cfg(feature = "scenarios")]
mod trace;
#[cfg(all(feature = "scenarios", target_os = "none"))]
mod capacity;
#[cfg(all(feature = "m8", target_os = "none"))]
mod model_stages;
#[cfg(all(feature = "m8", target_os = "none"))]
mod m8_harness;
#[cfg(all(feature = "m8", target_os = "none"))]
mod m8_replay;

mod driven;
#[cfg(any(test, feature = "scenarios", feature = "acceptance"))]
mod model_scenarios;
#[cfg(any(test, feature = "acceptance"))]
mod review;
#[cfg(any(test, feature = "scenarios"))]
mod display_binding;
#[cfg(any(test, feature = "scenarios"))]
mod echo;
#[cfg(all(target_os = "none", feature = "scenarios"))]
mod model_load;

pub fn install(r: &mut Registry) {
    r.scenario("harness-cli", cli_session::run);
    r.scenario("m4-demo", gateway::run);
    r.provide(web_agent_assembly::ObserveGateway(gateway::open));
    #[cfg(any(test, feature = "scenarios"))]
    r.scenario("worker-file-check", cli_session::worker_file_check);
    #[cfg(any(test, feature = "scenarios", feature = "acceptance"))]
    model_scenarios::install(r);
    #[cfg(feature = "scenarios")]
    r.scenario("bench-q1-trace", trace::run);
    #[cfg(all(feature = "scenarios", target_os = "none"))]
    r.scenario("tool-carrier-capacity", capacity::run);
    #[cfg(all(feature = "m8", target_os = "none"))]
    {
        web_agent_m8::install(r);
        r.scenario("m8-gateway128", gateway::run);
        r.scenario("m8-harness-tool", m8_harness::run);
        r.scenario("m8-peer-replay", m8_replay::run);
    }
    #[cfg(any(test, feature = "acceptance"))]
    {
        r.scenario("review-19", review::catalog);
        r.scenario("review-16", review::retry);
    }
    #[cfg(any(test, feature = "scenarios"))]
    {
        r.scenario("web-echo", echo::run);
        r.scenario("web-display-binding", display_binding::run);
        r.scenario("web-model", echo::model);
    }
    #[cfg(feature = "scenarios")]
    r.scenario("harness-model", driven::scenario);
}

pub fn configure(r: &mut Registry) {
    r.provide(web_agent_assembly::ConfigureWeb(setup));
}

fn setup(r: &mut Registry) -> web_agent_assembly::ModelOptions {
    #[cfg(any(test, feature = "acceptance", feature = "scenarios"))]
    development::prepare_environment(r);
    let mut options = web_agent_assembly::ModelOptions::default();
    #[cfg(any(test, feature = "acceptance", feature = "m8"))]
    {
        options.fallback_endpoint = development::endpoint();
    }
    #[cfg(any(feature = "scenarios", all(feature = "m8", target_os = "none")))]
    let mode = r.get::<alloc::sync::Arc<dyn iface_platform::BootConfig>>()
        .and_then(|cfg| cfg.get("MODEL_OBSERVER")).map(alloc::string::String::from);
    #[cfg(feature = "scenarios")]
    if mode.as_deref() == Some("publication") {
        use alloc::sync::Arc;
        let publications = Arc::new(trace::ModelPublications::new());
        r.provide(publications.clone());
        options.timing = Some(trace::model_mark);
        options.publication = Some(Arc::new(move |event| publications.record(event)));
    }
    #[cfg(all(feature = "m8", target_os = "none"))]
    if model_stages::install(r) {
        options.timing = Some(model_stages::mark);
        options.profile_calls = true;
    } else if mode.as_deref() == Some("append") {
        options.timing = Some(web_agent_m8::append_mark);
        options.profile_calls = true;
    } else if mode.as_deref() == Some("tool") {
        options.timing = Some(m8_harness::mark);
    }
    options
}

fn err(error: impl core::fmt::Debug) -> alloc::string::String {
    alloc::format!("{error:?}")
}

fn run_next(r: &Registry) {
    r.require::<web_agent_assembly::Dispatch>()
        .finish()
        .expect("dispatch ready activities");
}
