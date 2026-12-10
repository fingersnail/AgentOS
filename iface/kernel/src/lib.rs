#![no_std]
#![forbid(unsafe_code)]

//! Caller attribution and named kernel interface dispatch.

extern crate alloc;

pub mod sync;

use alloc::{string::String, vec::Vec};
use iface_object::ObjectId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallContext {
    pub agent: ObjectId,
    pub activity: ObjectId,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub enum Value {
    Unit,
    Bool(bool),
    U64(u64),
    I64(i64),
    Text(String),
    Bytes(Vec<u8>),
    Object(ObjectId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    pub name: String,
    pub arguments: Vec<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CallError {
    UnknownInterface,
    InvalidArguments,
    Failed(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CallOutcome {
    Returned(Vec<Value>),
    Pending(ObjectId),
}

pub trait KernelInterface: Send + Sync {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError>;
}

pub const AGENT_CREATE: &str = "agent.create";
pub const AGENT_FORK: &str = "agent.fork";
pub const AGENT_DELETE: &str = "agent.delete";
pub const AGENT_SEND: &str = "agent.send";
