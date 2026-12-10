#![no_std]
#![feature(allocator_api)]

//! Layer zero. Components can substitute the platform traits on the host.
pub use iface_platform as platform;

// Kernel trap dispatch runs with the interrupted SIMD state live. Explicit
// SIMD routines have their own guarded entries and are never IRQ top halves.
#[cfg(all(
    target_os = "none",
    any(
        target_feature = "sse",
        target_feature = "sse2",
        target_feature = "avx"
    )
))]
compile_error!("hard IRQ dispatch requires the integer-only x86_64-unknown-none ABI");

extern crate alloc;
#[cfg(target_os = "none")]
pub mod apic;
#[cfg(any(target_os = "none",test))]
mod acpi;
#[cfg(target_os = "none")]
pub mod block_trace;
#[cfg(all(test, not(target_os = "none")))]
#[path = "carriers/queue.rs"]
mod carrier_queue;
#[cfg(all(test, not(target_os = "none")))]
#[path = "carriers/registration.rs"]
mod carrier_registration;
#[cfg(target_os = "none")]
pub mod carriers;
#[cfg(target_os = "none")]
pub mod cpu_measure;
#[cfg(target_os = "none")]
pub mod crypto;
#[cfg(any(target_os = "none", test))]
pub mod domain;
#[cfg(target_arch = "x86_64")]
pub mod entropy;
#[cfg(target_os = "none")]
mod ioapic;
#[cfg(target_os = "none")]
mod kvm_clock;
#[cfg(target_os = "none")]
mod kvm_wait;
pub mod sha256;
#[cfg(target_os = "none")]
pub mod smp;
#[cfg(target_os = "none")]
pub mod virtio;
#[cfg(any(target_os = "none",test))]
mod pci;
#[cfg(any(target_os="none",test))]
pub mod storage;
#[cfg(any(target_os="none",test))]
pub mod intel_net;
#[cfg(any(target_os = "none", test))]
mod virtio_ring;
#[cfg(target_os = "none")]
pub mod wake;

#[cfg(target_os = "none")]
mod boot;
#[cfg(any(target_os = "none", test))]
mod firmware;
#[cfg(any(target_os="none",test))]
mod frequency;
#[cfg(target_os = "none")]
mod handoff;
#[cfg(any(target_os = "none", test))]
mod boot_config;
#[cfg(any(target_os = "none", test))]
mod boot_files;
#[cfg(any(target_os = "none", test))]
mod frames;
#[cfg(target_os = "none")]
mod fw_cfg;
#[cfg(any(target_os = "none", test))]
mod heap;
#[cfg(all(test, not(target_os = "none")))]
#[path = "memory/hot_slots.rs"]
mod hot_slots;
#[cfg(target_os = "none")]
mod heap_profile;
#[cfg(all(target_os = "none", feature = "workload-trace"))]
mod heap_traffic;
#[cfg(all(target_os = "none", feature = "workload-trace"))]
mod mem_calls;
#[cfg(all(target_os = "none", feature = "workload-trace"))]
mod wake_trace;
#[cfg(all(target_os = "none", feature = "workload-trace"))]
pub use wake_trace::{
    record_activity_queue, record_executor_binding, record_executor_yield, record_scheduler_steal,
};
#[cfg(not(all(target_os = "none", feature = "workload-trace")))]
#[inline]
pub fn record_executor_binding(_: u128) {}
#[cfg(not(all(target_os = "none", feature = "workload-trace")))]
#[inline]
pub fn record_executor_yield(_: u128) {}
#[cfg(all(target_os = "none", not(feature = "workload-trace")))]
#[inline]
pub fn record_scheduler_steal(_: u64, _: u32, _: &str) {}
#[cfg(target_os = "none")]
pub mod machine;
#[cfg(all(target_arch = "x86_64", any(target_os = "none", test)))]
mod memops;
#[cfg(target_os = "none")]
pub mod memory;
#[cfg(target_os = "none")]
pub mod native;
#[cfg(any(test, all(target_os = "none", feature = "profiling")))]
#[path = "profile/lock_sites.rs"]
mod lock_sites;
#[cfg(target_os = "none")]
pub mod profile;
#[cfg(any(target_os = "none", test))]
mod rtc;
#[cfg(any(target_os = "none", test))]
mod switches;
pub mod sync;
pub mod timing;
#[cfg(target_os = "none")]
pub mod traps;

#[cfg(target_os = "none")]
pub mod install;

#[cfg(all(target_os = "none", feature = "diagnostics"))]
pub mod diagnostics;
