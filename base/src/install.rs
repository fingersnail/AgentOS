//! The platform bindings are available before the first mechanism installs.
use crate::{apic::LocalCpu, carriers, entropy::HardwareEntropy, machine};
use agent_assembly::Registry;
use alloc::sync::Arc;
use iface_platform::{BootConfig, BootFiles, Carriers, Clock, Entropy, Interrupts, UtcClock};
use iface_serial::SerialDevice;

/// Select the diagnostic console before any component acquires the serial device.
#[cfg(feature = "diagnostics")]
pub struct ConsoleFactory(pub fn(&dyn BootConfig) -> Arc<dyn SerialDevice>);

pub fn install(registry: &mut Registry) {
    crate::pci::scan();
    crate::storage::discover();
    iface_platform::user_memory::install(iface_platform::user_memory::UserHeap {
        available: crate::memory::user_memory_available,
        reserve: crate::memory::reserve_user_buffer,
    });
    registry.provide::<Arc<dyn iface_platform::MemoryAccounting>>(Arc::new(
        crate::memory::KernelMemory,
    ));
    registry.provide(iface_measure::AllocationMeter::new(
        &crate::memory::HEAP_OPERATIONS[..crate::smp::count() as usize],
    ));
    registry.provide::<Arc<dyn Clock>>(Arc::new(LocalCpu));
    registry.provide::<Arc<dyn UtcClock>>(Arc::new(crate::rtc::RtcUtc::capture()));
    let (config, files): (_, Arc<dyn BootFiles>) = if let Some(h) = crate::boot::efi() {
        (h.settings(), Arc::new(h))
    } else {
        let (config, files) = crate::fw_cfg::inputs();
        (config, Arc::new(files))
    };
    #[cfg(feature = "workload-trace")]
    if config.get("BASE_HEAP_TRACE") == Some("1") {
        registry.before_run(|_| crate::heap_traffic::start());
    }
    #[cfg(feature = "workload-trace")]
    if config.get("BASE_MEM_TRACE") == Some("1") {
        registry.before_run(|_| crate::mem_calls::start());
    }
    #[cfg(feature = "workload-trace")]
    if config.get("BASE_WAKE_TRACE") == Some("1") {
        if config.get("BASE_WAKE_STEAL") == Some("1") {
            registry.before_run(|_| crate::wake_trace::start_steal());
        }
        registry.before_run(|_| crate::wake_trace::start());
        if config.get("BASE_QUEUE_TRACE") == Some("1") {
            registry.before_run(|_| crate::wake_trace::start_queues());
        }
    }
    #[cfg(feature = "diagnostics")]
    if config.get("BLOCK_TIMELINE") == Some("1") {
        crate::block_trace::start();
    }
    crate::wake::configure(&config);
    let serial: Arc<dyn SerialDevice> = Arc::new(machine::Serial);
    #[cfg(feature = "diagnostics")]
    let serial = registry
        .get::<ConsoleFactory>()
        .map_or(serial, |factory| (factory.0)(&config));
    #[cfg(feature = "profiling")]
    if config.profile().is_some() {
        registry.before_run(crate::profile::begin);
    }
    crate::switches::install(registry, &config);
    registry.provide::<Arc<dyn BootConfig>>(Arc::new(config));
    registry.provide::<Arc<dyn BootFiles>>(files);
    registry.provide::<Arc<dyn Interrupts>>(Arc::new(LocalCpu));
    registry.provide::<Arc<dyn Carriers>>(Arc::new(LocalCpu));
    registry.provide::<Arc<dyn Entropy>>(Arc::new(HardwareEntropy));
    registry.provide::<Arc<dyn SerialDevice>>(serial);
    registry.provide::<fn() -> iface_platform::CpuId>(crate::smp::current);
    registry.provide(agent_assembly::RunUntilIdle(carriers::run_until_idle));
}
