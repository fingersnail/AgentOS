#![no_std]
#![feature(allocator_api)]
#![forbid(unsafe_code)]

//! Named bindings for program fragments and Linux file views.

extern crate alloc;

mod cache;
mod component;
mod install;
pub use install::install;
mod notification;
mod provider;
mod region;
mod snapshot;
mod table;
mod tools;

pub use component::{EnvironmentComponent, EnvironmentServices, EnvironmentState};
pub use notification::{BINDING_CHANGED, ENVIRONMENT_MISSING};
pub use provider::ENVIRONMENT_KIND;
pub use region::{TRIAL_REGION_KIND, read_region, write_region};
use table::{BindingChange, BindingSnapshot, BindingTable};

#[cfg(test)]
mod tests;
