#![forbid(unsafe_code)]
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
agent_base::kernel_entry!(run);

#[cfg(target_os = "none")]
fn run(scenario: &str) -> ! {
    let mut registry = agent_assembly::Registry::default();
    #[cfg(any(feature = "diagnostics", feature = "m8", feature = "acceptance", feature = "turn-profile"))]
    runtime_scenarios::configure(&mut registry);
    agent_web_probes::configure(&mut registry);
    #[cfg(feature = "linux-scenarios")]
    linux_guest_probes::configure(&mut registry);
    #[cfg(feature = "diagnostics")]
    agent_test_probes::configure(&mut registry);
    #[cfg(any(feature = "acceptance", feature = "diagnostics"))]
    stream_scenarios::configure(&mut registry);
    registry.provide(alloc::string::String::from(scenario));
    agent_kernel::run_with(scenario, registry, install, agent_test_probes::run_scenario)
}

#[cfg(target_os = "none")]
fn install(registry: &mut agent_assembly::Registry) {
    base_scenarios::install(registry);
    #[cfg(any(feature = "diagnostics", feature = "m8", feature = "acceptance", feature = "turn-profile"))]
    runtime_scenarios::install(registry);
    #[cfg(any(feature = "acceptance", feature = "diagnostics", feature = "m8"))]
    stream_scenarios::install(registry);
    agent_test_probes::install(registry);
}

#[cfg(target_os = "none")]
fn random(bytes: &mut [u8]) -> Result<(), getrandom::Error> {
    use agent_base::{entropy::HardwareEntropy, platform::Entropy};
    HardwareEntropy
        .fill(bytes)
        .map_err(|_| getrandom::Error::UNSUPPORTED)
}

#[cfg(target_os = "none")]
getrandom::register_custom_getrandom!(random);

#[cfg(not(target_os = "none"))]
fn main() {}
