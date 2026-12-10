#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
#[cfg(target_os = "none")]
mod block;
#[cfg(any(target_os = "none", test))]
mod block_requests;
#[cfg(target_os = "none")]
mod ethernet;
#[cfg(target_os="none")]
mod physical;
#[cfg(any(target_os = "none", test))]
mod read_ahead;

#[cfg(target_os = "none")]
pub fn install(registry: &mut agent_assembly::Registry) {
    ethernet::install(registry);
    block::install(registry);
    physical::install(registry);
}
