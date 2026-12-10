#![no_std]
#![forbid(unsafe_code)]

//! Verification and translation of immutable program-stream fragments.

extern crate alloc;
#[cfg(test)]
extern crate std;

mod catalog;
pub mod direct;
pub use catalog::STREAM_CALLS;
mod edges;
mod execution;
mod flow;
mod interpret;
pub mod mixed;
mod ir;
mod native;
mod operations;
mod parse;
mod runtime;
mod verify;
mod x86;

/// Outstanding call.edge and stream-interface frames allowed in a single activity.
pub const MAX_CALL_DEPTH: usize = 64;
const STACK_OVERFLOW: &str = "call stack overflow";

pub use edges::EdgeTable;
use execution::{BindingFrame, Cursor, StopAction};
pub use execution::RetiredPublication;
#[cfg(not(target_os = "none"))]
pub use execution::retry_publication_on_host;
pub use ir::*;
pub use native::*;
pub use runtime::sampling::{NativeEntryCost, PathSample, SamplingAudit, SamplingCost, SamplingMode, TransferProfile};
pub use runtime::{
    Publish,
    Submission, SubmissionEvent, TransferSample, ExecutionSample, Progress, StreamCallBackend, StreamRuntime, StreamServices,
    StreamState,
};
#[cfg(feature = "memory-profile")]
pub use x86::MemoryProbeImage;
/// Concrete service installed in the assembly registry and used by diagnostic probes.
pub type InstalledStreamRuntime = StreamRuntime<agent_base::sync::ThreadLock<StreamState>>;

pub use verify::{verify, verify_in_environment};
pub use x86::{MixedImage, TranslationError, translate};

/// The model sees the executable syntax and examples from the normative ISA.
pub fn isa_reference() -> &'static str {
    include_str!("../../../docs/isa.md")
        .split_once("\n<!-- end-stream-reference -->")
        .expect("model reference boundary in docs/isa.md")
        .0
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod native_tests;

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod runtime_tests;
