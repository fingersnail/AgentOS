#![no_std]
#![forbid(unsafe_code)]
//! Runtime workloads and observers mounted by the external guest image.
extern crate alloc;

use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_services::{bind_environments, instrumentation, system};
use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};
use iface_activity::{Activities, Start};
use iface_block::BlockDevice;
use iface_context::Contexts;
use iface_event::{Event, Events};
use iface_kernel::Value;
use iface_object::{AgentPaging, ObjectError, ObjectId, Objects};
use iface_platform::{Clock, CpuId, Locked};
use iface_program::{Entry, Programs};
use iface_serial::SerialDevice;

#[cfg(any(test, feature = "scenarios"))]
mod agent_scenes;
#[cfg(any(test, feature = "scenarios"))]
mod bench_context;
#[cfg(any(test, feature = "scenarios"))]
pub mod bench_q2;
#[cfg(any(test, feature = "scenarios"))]
pub mod dispatch_smp;
#[cfg(any(test, feature = "scenarios"))]
mod echo;
#[cfg(any(test, feature = "acceptance"))]
mod review;
#[cfg(any(test, feature = "scenarios"))]
mod scenarios;
mod groups;
#[cfg(feature = "turn-profile")]
mod turn_profile;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "scenarios"))]
fn mechanism_enabled(r: &Registry, name: &str) -> bool {
    r.get::<Arc<dyn iface_platform::MechanismSwitches>>()
        .is_none_or(|switches| switches.enabled(name).expect("installed mechanism"))
}

fn cpu_count() -> u32 {
    #[cfg(target_os = "none")]
    return agent_base::smp::count();
    #[cfg(not(target_os = "none"))]
    return 1;
}

pub fn configure(registry: &mut Registry) {
    registry.provide(instrumentation::Configure(observe));
}

fn observe(registry: &mut Registry) {
    groups::install(registry);
    #[cfg(feature = "turn-profile")]
    {
        let cpu = registry.get::<fn() -> CpuId>().copied().unwrap_or(|| 0);
        if let Some(recorder) = turn_profile::install(registry, registry.require(), cpu, registry.require()) {
            registry.provide::<Arc<dyn iface_object::TurnProbe>>(recorder.clone());
            registry.provide::<Arc<dyn iface_object::CommitProbe>>(recorder);
        }
    }
    #[cfg(feature = "m8")]
    if registry.get::<Arc<dyn iface_platform::BootConfig>>().is_some_and(|cfg| runtime_metrics::sample_nonce(cfg.as_ref()).is_some()) {
        let cpu = registry.get::<fn() -> CpuId>().copied().unwrap_or(|| 0);
        let locks = Arc::new(runtime_metrics::EventLockCounts::new(cpu_count(), cpu));
        registry.provide(locks.clone());
        registry.provide(instrumentation::EventLockObserver(Arc::new(move || locks.acquired())));
        let traffic = Arc::new(runtime_metrics::StorageTraffic::default());
        #[cfg(target_os = "none")]
        if let Some(pages) = registry.get::<Arc<dyn iface_object::RegionPageAllocator>>() {
            registry.provide(instrumentation::ObservedPages(traffic.observe_pages(pages.clone())));
        }
        if let Some(device) = registry.get::<Arc<dyn BlockDevice>>() {
            registry.provide(instrumentation::ObservedDevice(traffic.observe(device.clone())));
        }
        if registry.get::<Arc<dyn iface_object::CommitProbe>>().is_none() {
            registry.provide::<Arc<dyn iface_object::CommitProbe>>(traffic.clone());
        }
        runtime_metrics::install_call_observer(registry);
        registry.provide(traffic);
    }
    #[cfg(all(target_os = "none", feature = "scenarios"))]
    {
        let carriers = registry.require::<Arc<dyn iface_platform::Carriers>>().clone();
        if let Some(submission) = bench_q2::parked::install(registry, &carriers) {
            registry.provide(submission);
        }
    }
}

pub fn install(registry: &mut Registry) {
    #[cfg(feature = "m8")]
    runtime_metrics::install(registry);
    #[cfg(any(test, feature = "scenarios"))]
    {
        registry.scenario("echo", scenarios::echo);
        registry.scenario("bench-context-scale", bench_context::run);
        registry.scenario("bench-q2", bench_q2::run);
        #[cfg(any(test, feature = "acceptance"))]
        {
            registry.scenario("review-04", review::programs::publishers);
            registry.scenario("review-05", review::subscriptions::lifecycle);
            registry.scenario("review-13", review::programs::actual_writes);
            registry.scenario("review-06", review::waiting_image);
        }
        registry.scenario("dispatch-smp", scenarios::dispatch_smp);
        registry.scenario("d55-activity-usage", scenarios::d55_activity_usage);
        registry.scenario("d55-swap-usage", scenarios::d55_swap_usage);
        registry.scenario("d57-heap-usage", scenarios::d57_heap_usage);
        registry.scenario("d57-store-usage", scenarios::d57_store_usage);
        registry.scenario("agent-wake-1000", agent_scenes::many);
    }
}
