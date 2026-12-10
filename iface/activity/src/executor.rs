//! Boot-time bindings for a program entry and each continuation of the resulting activity.
use crate::{Activity, ActivityAttachment, ResumeState, Start};
use alloc::string::String;
use iface_kernel::CallContext;
use iface_object::{ObjectError, ObjectId, ObjectVersion};
use iface_program::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExecutorCategory(pub &'static str);

/// Pure, bounded selectors used only at launch and creation. Higher precedence wins.
#[derive(Clone, Copy)]
pub struct ExecutorClass {
    pub category: ExecutorCategory,
    pub precedence: u16,
    pub entry: fn(&ObjectVersion, &Entry) -> bool,
    pub continuation: fn(&Start) -> bool,
}

impl ExecutorClass {
    pub const BUILTIN: Self = Self {
        category: ExecutorCategory("builtin"),
        precedence: 0,
        entry: |_, e| matches!(e, Entry::Builtin(_)),
        continuation: |s| matches!(s.resume, ResumeState::System { .. }),
    };
    // A mounted harness revision binds explicitly.
    pub const HARNESS: Self = Self {
        category: ExecutorCategory("harness"),
        precedence: 0,
        entry: |_, _| false,
        continuation: |_| false,
    };
    pub const STREAM: Self = Self {
        category: ExecutorCategory("stream"),
        precedence: 0,
        entry: |_, e| matches!(e, Entry::Stream { .. }),
        continuation: |s| matches!(s.resume, ResumeState::Stream { .. }),
    };
    pub const LINUX: Self = Self {
        category: ExecutorCategory("linux"),
        precedence: 0,
        entry: |_, e| matches!(e, Entry::Elf { .. }),
        continuation: |s| matches!(s.resume, ResumeState::Linux { .. }),
    };

}

/// What remains for the dispatcher after the executor has returned.
pub enum ExecutorStep {
    /// The executor handled its own transition.
    Committed,
    /// The complete continuation can be queued as the old carrier leaves.
    Yield(ResumeState),
}

pub trait EntryExecutor: Send + Sync {
    /// Continuations started only by a bound program use the default.
    fn launch(
        &self,
        _caller: &CallContext,
        _revision: &ObjectVersion,
        _entry: &Entry,
        _environment: &ObjectId,
        _input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// The carrier has acquired this activity with Activities::next.
    fn execute(&self, activity: &Activity) -> Result<(), String>;
    fn execute_step(&self, activity: &Activity) -> Result<ExecutorStep, String> {
        self.execute(activity).map(|()| ExecutorStep::Committed)
    }
    /// The dispatcher may borrow the primary attachment from the same row it
    /// entered for this running activity. The attachment can outlive a claim;
    /// its owner remains responsible for revocation at termination.
    fn execute_step_with_attachment(
        &self,
        activity: &Activity,
        _attachment: Option<&ActivityAttachment>,
    ) -> Result<ExecutorStep, String> {
        self.execute_step(activity)
    }
    /// Called once after the activity ends and its last execute call returns.
    fn terminated(&self, _activity: &Activity, _result: &crate::EndState) {}
}
