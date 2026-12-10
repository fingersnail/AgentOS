#![no_std]
#![forbid(unsafe_code)]

//! Browser-facing HTTP resources and conversation messages. Network framing
//! and the decision about which display to select belong to their providers.

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod gateway;
pub mod http;
pub mod protocol;
pub mod records;
mod uploads;
use iface_display::gateway::wire;

#[cfg(test)]
mod tests;
