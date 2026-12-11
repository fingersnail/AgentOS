#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

#[cfg(target_os = "none")]
mod append;
#[cfg(target_os = "none")]
pub mod devices;
#[cfg(target_os = "none")]
pub use append::mark as append_mark;

#[cfg(target_os = "none")]
mod caller;
#[cfg(target_os = "none")]
mod linux;
#[cfg(target_os = "none")]
mod model;
#[cfg(target_os = "none")]
mod network;
#[cfg(target_os = "none")]
use caller::caller;
#[cfg(target_os = "none")]
pub mod samples;

#[cfg(target_os = "none")]
pub fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-append-output", append::run);
    r.scenario("m8-model-chunk", model::chunks);
    r.scenario("m8-idle-connections", network::idle_connections);
    r.scenario("m8-getpid", linux::getpid);
    r.scenario("m8-fork", linux::fork);
    r.scenario("m8-file-read", linux::file_read);
}
