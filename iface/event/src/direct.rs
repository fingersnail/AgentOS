//! Synchronous Agent message entries installed by a trusted service.
use crate::Event;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use iface_kernel::{CallContext, CallError, Value};
use iface_object::ObjectId;

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectFallback {
    Unregistered,
    Placement,
    Busy,
    Queued,
    Missing,
    WouldWait,
    Observed,
}

pub const DIRECT_REASONS: [DirectFallback; 7] = [
    DirectFallback::Unregistered,
    DirectFallback::Placement,
    DirectFallback::Busy,
    DirectFallback::Queued,
    DirectFallback::Missing,
    DirectFallback::WouldWait,
    DirectFallback::Observed,
];

pub type DirectResult = Result<Vec<Value>, CallError>;
pub struct DirectCompletion {
    pub result: DirectResult,
    /// Keep the recipient reserved until the caller has finished its original request.
    pub permit: crate::WakePermit,
}

pub type PreparedCall = Box<dyn FnOnce() -> DirectResult + Send>;

/// Preparation may decline, including on missing pages or contended resources.
/// It must have no externally visible effects. A prepared leaf owns everything
/// it needs and can run to completion without parking. Its result is terminal.
pub trait SynchronousEntry: Send + Sync {
    fn prepare(
        &self,
        callee: &CallContext,
        environment: &ObjectId,
        event: &Arc<Event>,
    ) -> Result<PreparedCall, DirectFallback>;
}

pub trait DirectAgentCalls: Send + Sync {
    /// An explicit binding belongs to this particular Agent and environment.
    fn bind(
        &self,
        owner: &ObjectId,
        environment: &ObjectId,
        entry: Arc<dyn SynchronousEntry>,
    ) -> Result<(), DirectFallback>;
    fn place(&self, owner: &ObjectId, cpu: Option<u32>) -> Result<(), DirectFallback>;
    fn try_call(
        &self,
        caller: &CallContext,
        owner: &ObjectId,
        event: &Arc<Event>,
        first: &mut dyn FnMut() -> bool,
    ) -> Option<DirectCompletion>;
    fn counts(&self) -> (u64, [u64; DIRECT_REASONS.len()]);
}
