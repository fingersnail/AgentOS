#![no_std]
#![forbid(unsafe_code)]

//! Volatile object versions and the single-boot swap allocator. Object rows
//! are never mounted from a device; a device is consulted only by `SwapArea`.

extern crate alloc;

mod memory;
pub mod paging;
mod row;
mod swap_area;

pub use memory::{MemoryState, MemoryStore};
pub use swap_area::{Allocator as SwapAllocator, SwapArea};
use swap_area::{BlockSwap, SwapBlock};

#[cfg(test)]
mod memory_tests;
