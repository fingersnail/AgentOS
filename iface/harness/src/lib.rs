#![no_std]
#![forbid(unsafe_code)]

//! One Harness activity across wake, calls and resumed results.

extern crate alloc;

use alloc::{string::String, sync::Arc, vec::Vec};
use core::any::Any;
use iface_activity::{Activity, EndState, WaitCondition};
use iface_event::{Cause, Event};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, Value};
use iface_object::{ObjectId, ObjectVersion};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reply {
    Interface {
        request: ObjectId,
        result: Result<CallOutcome, CallError>,
    },
    Model {
        request: ObjectId,
    },
    Child {
        activity: ObjectId,
        result: EndState,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Input {
    pub caller: CallContext,
    pub context: ObjectId,
    pub environment: ObjectId,
    pub events: Vec<Event>,
    pub results: Vec<Reply>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Continuation {
    Finished,
    Wait(WaitCondition),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    pub calls: Vec<Call>,
    pub continuation: Continuation,
}

pub trait Harness: Send + Sync {
    /// Opt in to receiving several pending wakes for the same owner in delivery
    /// order. Other harnesses receive a separate wake activity for each event.
    fn supports_event_batch(&self) -> bool {
        false
    }

    fn step(&self, input: Input) -> Result<Step, String>;
}

/// Attachment installed when a wake activity is created. Its Harness owns the
/// concrete turn state and its synchronization. Resumes share the same state
/// until the activity and its readers release it.
#[derive(Default)]
pub struct TurnSlot(spin::Once<Arc<dyn Any + Send + Sync>>);

impl TurnSlot {
    /// Initialize once with interrupts enabled. A different state type cannot
    /// replace the state chosen by the first step.
    pub fn state<T: Any + Send + Sync>(&self, init: impl FnOnce() -> Arc<T>) -> Option<Arc<T>> {
        self.0.call_once(|| init()).clone().downcast().ok()
    }
}

#[cfg(test)]
mod turn_slot_tests {
    use super::*;

    #[test]
    fn resumes_share_the_first_state_until_the_attachment_is_released() {
        let slot = TurnSlot::default();
        let first = slot.state(|| Arc::new(42u32)).unwrap();
        let next = slot.state::<u32>(|| unreachable!()).unwrap();
        assert!(Arc::ptr_eq(&first, &next));
        assert!(slot.state::<u8>(|| unreachable!()).is_none());
        let weak = Arc::downgrade(&first);
        drop((first, next, slot));
        assert!(weak.upgrade().is_none());
    }
}

/// Exit status of a Linux or built-in file command. The activity's completion
/// references stdout. Its creation-time attachment owns this single assignment.
pub type CommandStatus = spin::Once<CommandExit>;

pub struct CommandExit {
    pub code: i32,
    /// Optional SIGBUS mapping diagnostic, using the Linux protocol encoding.
    pub diagnostic: Option<Vec<u8>>,
}

/// A command on the calling activity’s bound Linux file view.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct FileCommand {
    pub path: String,
    pub operation: FileOperation,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum FileOperation {
    Read,
    Write(String),
    Edit { old: String, new: String },
    /// Binary content from a native workspace command. No UTF-8 conversion.
    WriteBytes(Vec<u8>),
    /// Only a newly created file receives these permissions. Replacement
    /// keeps the existing binding's mode, even if another writer won creation.
    WriteWithMode { bytes: Vec<u8>, create_mode: u16 },
    /// Admit the suffix against logical EOF under the file transfer lock.
    Append { bytes: Vec<u8>, create_mode: u16, max_len: u64 },
}

impl FileOperation {
    pub fn write_input(&self) -> Option<(&[u8], u16)> {
        match self {
            Self::Write(text) => Some((text.as_bytes(), 0o666)),
            Self::WriteBytes(bytes) => Some((bytes, 0o666)),
            Self::WriteWithMode { bytes, create_mode }
            | Self::Append { bytes, create_mode, .. } => Some((bytes, *create_mode & 0o777)),
            _ => None,
        }
    }
}

/// An immutable backing version, shared by all pages of a file result.
pub trait FileBytes: Send + Sync {
    fn revision(&self) -> &ObjectVersion;
    fn read(&self, offset: usize, dst: &mut [u8]) -> Result<(), CallError>;
}

#[derive(Clone)]
pub struct FileSlice {
    pub region: iface_environment::Region,
    pub length: usize,
    pub source: Arc<dyn FileBytes>,
}

pub enum FileResult {
    Read(FileSlice),
    Completed {
        code: i64,
        text: String,
    },
    Missing {
        path: String,
        slot: iface_environment::Slot,
    },
}

/// File tools and shell descriptors use the same view, permissions and EOF.
pub trait BoundFiles: Send + Sync {
    /// Fallback for an entry with no explicit permission metadata.
    /// None denotes a directory, including the root of the private view.
    fn default_mode(&self, region: Option<&iface_environment::Region>) -> u16 {
        if region.is_some() { 0o666 } else { 0o755 }
    }
    fn logical_size(&self, region: &iface_environment::Region) -> u64 {
        region.length
    }
    /// Initialize logical EOF before exposing a newly allocated file.
    /// Called under the binding table lock. Do not call the environment.
    fn initialize_empty(&self, region: &iface_environment::Region);
    fn execute(
        &self,
        caller: &CallContext,
        environment: &ObjectId,
        command: &FileCommand,
    ) -> Result<FileResult, CallError>;
    fn readable(
        &self,
        environment: &ObjectId,
        path: &str,
        original: &iface_environment::Region,
    ) -> Result<bool, CallError>;
}

/// Boot-time binding for the Linux file view. Readers share the installed provider.
pub type BoundFilesBinding = spin::Once<Arc<dyn BoundFiles>>;

/// Logical end of a file in a committed command-line view. Bindings of the
/// same backing slice share this value, including after a truncate to zero.
pub trait FileMetadata: Send + Sync {
    fn committed_len(&self, region: &iface_environment::Region) -> u64;
}

/// The delegation authority identifies an activity running in its assigned private file view.
pub trait PrivateWorkspaces: Send + Sync {
    fn owns_view(&self, start: &iface_activity::Start) -> Result<bool, CallError>;

    /// Independent file_write calls use the assignment's initial mask.
    /// Existing workspaces retain the unmasked file-tool convention.
    fn file_umask(&self) -> u16 {
        0
    }

    /// Explicit stream outputs for the worker shell. The caller must verify
    /// the named file still denotes the published revision before consuming it.
    fn shell_inputs(&self, _start: &iface_activity::Start) -> Result<Vec<ShellInput>, CallError> {
        Ok(Vec::new())
    }
}

pub struct ShellInput {
    pub name: String,
    pub path: String,
    pub version: ObjectVersion,
}

/// Services used to mount a Harness program and deliver activity-scoped input.
pub trait HarnessHost: Send + Sync {
    /// Hosts may group pending wakes when the Harness opts in via
    /// `supports_event_batch`. Single-event delivery works for every Harness.
    fn register(&self, program: &ObjectVersion, harness: Arc<dyn Harness>) -> Result<(), String>;
    fn create(
        &self,
        program: ObjectVersion,
        context: ObjectId,
        environment: ObjectId,
    ) -> Result<ObjectId, String>;
    fn send(
        &self,
        source: &ObjectId,
        recipient: &ObjectId,
        cause: Option<Cause>,
        content: Value,
    ) -> Result<ObjectId, String>;
    /// A pinned page may defer activation. The event stays queued and returns `Ok(None)` for retry.
    fn wake_one(&self) -> Result<Option<ObjectId>, String>;
    fn deliver_reply(&self, activity: &ObjectId, reply: Reply) -> Result<(), String>;
}

/// The caller already acquired this activity on the current carrier.
pub trait ActivityExecutor: Send + Sync {
    fn execute(&self, activity: &Activity) -> Result<(), String>;
}

mod file_output;
pub use file_output::publish_computed_file;
