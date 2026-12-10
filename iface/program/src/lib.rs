#![no_std]
#![forbid(unsafe_code)]

//! Program versions, provenance and execution.

extern crate alloc;

use alloc::{string::String, vec::Vec};
use iface_kernel::CallContext;
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectVersion};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Entry {
    Builtin(String),
    Stream {
        flow: ObjectId,
        fragment: ContentHash,
    },
    Elf {
        image: ContentHash,
        entry: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin {
    pub agent: ObjectId,
    pub context: ObjectVersion,
    pub segment: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Program {
    pub entry: Entry,
    pub interfaces: Vec<String>,
    pub origin: Option<Origin>,
    pub previous: Option<ObjectVersion>,
}

pub trait Programs: Send + Sync {
    fn register(&self, program: Program) -> Result<ObjectVersion, ObjectError>;
    fn read(&self, revision: &ObjectVersion) -> Result<Program, ObjectError>;
    fn run(
        &self,
        caller: &CallContext,
        revision: &ObjectVersion,
        environment: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError>;
}

pub const PROTOCOL_VERSION: u16 = 0;

/// Run a dispatched Linux activity until it waits, exits or releases its carrier.
pub trait LinuxActivities: Send + Sync {
    fn run_slice(&self, activity: &ObjectId) -> Result<(), ObjectError>;
}
