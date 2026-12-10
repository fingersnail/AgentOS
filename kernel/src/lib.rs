#![no_std]
#![forbid(unsafe_code)]

#[cfg(target_os = "none")]
use agent_assembly::Registry;

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
pub fn run(scenario: &str) -> ! {
    run_with(scenario, Registry::default(), |_| {}, Registry::run)
}

/// Install the system and dispatch the entry selected by the boot image.
#[cfg(target_os = "none")]
pub fn run_with(
    scenario: &str,
    mut registry: Registry,
    install: fn(&mut Registry),
    dispatch: fn(&Registry, &str),
) -> ! {
    agent_base::install::install(&mut registry);
    registry.scenario("boot", |r| {
        let memory = r.require::<alloc::sync::Arc<dyn agent_base::platform::MemoryAccounting>>();
        let capacity = memory.capacity_bytes().expect("managed memory");
        agent_base::machine::print(format_args!("boot: managed_bytes={capacity}\nboot: ok\n"));
    });
    install_native::install(&mut registry);
    install_drivers::install(&mut registry);
    install_netstack::install(&mut registry);
    install_measure::install(&mut registry);
    agent_base::domain::install(&mut registry);
    install_tls::install(&mut registry);
    install_agent::install(&mut registry);
    install_environment::install(&mut registry);
    install_http::install(&mut registry);
    install_web_agents::install(&mut registry);
    install_stream::install(&mut registry);
    install_linux::install(&mut registry);
    install_organizer::install(&mut registry);
    install_matcher::install(&mut registry);
    install_scheduler::install(&mut registry);
    install(&mut registry);
    dispatch(&registry, scenario);
    agent_base::profile::finish("workload");
    agent_base::machine::exit(true)
}
