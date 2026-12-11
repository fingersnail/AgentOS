#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod chat;
pub mod config;
mod assembly;
pub use assembly::{ModelOptions, install, manual_driver};
#[cfg(any(target_os = "none", test))]
mod poll_state;
#[cfg(target_os = "none")]
mod pump;
mod credential;
mod prompt;
pub mod provider;
pub mod scheduler;
pub mod sse;
mod usage;

#[cfg(test)]
mod tests;
