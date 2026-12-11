#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(target_os = "none")]
mod block_io;
#[cfg(target_os = "none")]
mod cow;
#[cfg(target_os = "none")]
mod domain_fixture;
#[cfg(target_os = "none")]
mod floors;
#[cfg(target_os = "none")]
mod heap;
#[cfg(target_os = "none")]
mod invalidate;
#[cfg(target_os = "none")]
mod irq_locks;
#[cfg(target_os = "none")]
mod samples;
#[cfg(target_os = "none")]
mod scheduling;
#[cfg(target_os = "none")]
mod switch;
#[cfg(target_os = "none")]
mod virtio;

#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod fragment;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod carrier_scenario;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod domain;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod heap_bench;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod lock_bench;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod mem_bench;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod native;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod platform;
#[cfg(any(test, all(target_os = "none", feature = "diagnostics")))]
mod sha256_bench;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod wake_bench;

#[cfg(all(target_os = "none", feature = "diagnostics"))]
pub fn configure(r: &mut agent_assembly::Registry) {
    use agent_base::{install::ConsoleFactory, machine};
    use alloc::sync::Arc;
    r.provide(ConsoleFactory(|config| {
        if config.get("BENCH_CASE") == Some("q2-fanout") {
            Arc::new(wake_bench::WindowSerial)
        } else {
            Arc::new(machine::Serial)
        }
    }));
}

#[cfg(target_os = "none")]
pub fn install(registry: &mut agent_assembly::Registry) {
    registry.scenario("block-io-snapshot", block_io::run);
    registry.scenario("m8-cow", cow::run);
    floors::install(registry);
    scheduling::install(registry);
    switch::install(registry);
    virtio::install(registry);
    invalidate::install(registry);
    heap::install(registry);
    irq_locks::install(registry);
    #[cfg(feature = "diagnostics")]
    {
        registry.scenario("fragment", fragment::run);
        platform::install(registry);
        heap_bench::install(registry);
        mem_bench::install(registry);
        sha256_bench::install(registry);
        wake_bench::install(registry);
        lock_bench::install(registry);
        carrier_scenario::install(registry);
        domain::install(registry);
    }
}
