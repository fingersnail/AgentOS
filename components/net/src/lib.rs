#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(all(not(target_os = "none"), any(test, feature = "host")))]
extern crate std;

pub mod client;
#[cfg(all(not(target_os = "none"), any(test, feature = "host")))]
pub mod host;
pub mod http;
pub mod server;
pub mod websocket;

#[cfg(target_os = "none")]
mod install;
#[cfg(target_os = "none")]
pub use install::install;

#[cfg(test)]
mod tests;
