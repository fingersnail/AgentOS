#![no_std]
#![forbid(unsafe_code)]

//! Immutable fragments, boundary edits, observation and trial execution.

extern crate alloc;

pub mod mixed;
pub mod pages;

use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_object::{ContentHash, ObjectId};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fragment {
    pub hash: ContentHash,
    pub text: String,
    pub exits: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Exit {
    pub fragment: ContentHash,
    pub number: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Fragment(ContentHash),
    Open,
    End,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    Append {
        edge: Exit,
        fragment: ContentHash,
    },
    Replace {
        edge: Exit,
        fragment: ContentHash,
    },
    Insert {
        edge: Exit,
        fragment: ContentHash,
        onward_exit: u32,
    },
    Redirect {
        edge: Exit,
        target: ContentHash,
    },
    Disconnect {
        edge: Exit,
        end: bool,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BoundaryFrame {
    pub registers: Vec<u64>,
    pub vectors: Vec<[u8; 16]>,
}

/// Register order shared by verified machine code, the hardware-fault path and
/// the stream runtime. Raw native entry accepts only this current layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RegisterFrame {
    pub words: [u64; 8],
    pub vectors: [[u8; 16]; 8],
}

const _: () = {
    assert!(core::mem::offset_of!(RegisterFrame, vectors) == 64);
    assert!(core::mem::size_of::<RegisterFrame>() == 192);
};

impl RegisterFrame {
    pub fn from_boundary(frame: &BoundaryFrame) -> Option<Self> {
        Some(Self {
            words: frame.registers.as_slice().try_into().ok()?,
            vectors: frame.vectors.as_slice().try_into().ok()?,
        })
    }

    pub fn boundary(&self) -> BoundaryFrame {
        BoundaryFrame { registers: self.words.into(), vectors: self.vectors.into() }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Boundary {
    pub activity: ObjectId,
    pub flow: ObjectId,
    pub edge: Exit,
    pub frame: BoundaryFrame,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodeMissing {
    pub flow: ObjectId,
    pub edge: Exit,
    pub activity: ObjectId,
    pub summary: Vec<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Capture {
    Register(u16),
    Vector(u16),
    Region {
        name: String,
        offset: u64,
        length: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    pub id: ObjectId,
    pub edge: Exit,
    pub fields: Vec<Capture>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Trial {
    pub flow: ObjectId,
    pub environment: ObjectId,
    pub activity: ObjectId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamError {
    InvalidFragment(String),
    InvalidEdge,
    UnknownObject,
    Running,
    Conflict,
    Fault(String),
}

/// Explicit lifetime for fragments submitted while assembling a flow without an Agent.
#[derive(Clone)]
pub struct SubmissionBatch(Arc<dyn core::any::Any + Send + Sync>);

impl SubmissionBatch {
    pub fn new(owner: Arc<dyn core::any::Any + Send + Sync>) -> Self { Self(owner) }
    pub fn owner<T: core::any::Any>(&self) -> Option<&T> { self.0.downcast_ref() }
}

pub trait ProgramStreams: Send + Sync {
    fn open_submission_batch(&self) -> Result<SubmissionBatch, StreamError>;
    fn submit_scoped(&self, batch: &SubmissionBatch, text: &str, environment: &ObjectId) -> Result<Fragment, StreamError>;
    fn submit_for_agent(&self, agent: &ObjectId, text: &str, environment: &ObjectId) -> Result<Fragment, StreamError>;
    /// Fresh final-frame slot for a raw stream Start. Pass it to
    /// Activities::create_with_attachment when constructing the activity.
    fn activity_attachment(&self) -> alloc::sync::Arc<dyn core::any::Any + Send + Sync>;
    /// Submit independent sources in input order. Verified names may already
    /// be declared when a later input fails, as with individual submissions.
    fn submit_batch(
        &self,
        batch: &SubmissionBatch,
        sources: &[&str],
        environment: &ObjectId,
    ) -> Result<Vec<Fragment>, StreamError> {
        sources
            .iter()
            .map(|source| self.submit_scoped(batch, source, environment))
            .collect()
    }
    fn create(&self, entry: ContentHash, environment: &ObjectId) -> Result<ObjectId, StreamError>;
    fn target(&self, flow: &ObjectId, edge: Exit) -> Result<Target, StreamError>;
    fn edit(&self, flow: &ObjectId, change: Edit) -> Result<(), StreamError>;
    fn advance_boundary(&self, boundary: Boundary) -> Result<Target, StreamError>;
    fn boundary(&self, activity: &ObjectId) -> Result<Boundary, StreamError>;
    fn write_frame(&self, activity: &ObjectId, frame: BoundaryFrame) -> Result<(), StreamError>;
    fn observe(&self, flow: &ObjectId, point: Observation) -> Result<(), StreamError>;
    fn unobserve(&self, flow: &ObjectId, point: &ObjectId) -> Result<(), StreamError>;
    fn fork_trial(&self, activity: &ObjectId) -> Result<Trial, StreamError>;
    fn commit_edits(&self, trial: &Trial, main: &ObjectId) -> Result<(), StreamError>;
    fn discard_trial(&self, trial: Trial) -> Result<(), StreamError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultKind {
    Divide,
    InvalidInstruction,
    Page,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HardwareFault {
    pub kind: FaultKind,
    pub offset: usize,
    pub error_code: u64,
    pub address: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecuteError {
    Empty,
    Exhausted,
    MismatchedImage,
    InvalidEntry,
    InvalidView,
    InvalidStop,
    Busy,
    Fault(HardwareFault),
}

/// Indices refer to disjoint, exclusively borrowed buffers for this invocation.
/// Multiple sites may refer to the same buffer or overlapping subranges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum View {
    Open,
    Bounds,
    Region {
        buffer: usize,
        offset: usize,
        length: usize,
    },
}

/// The image and proof types are selected by the translator. The final kernel
/// binds the publisher implementation and hands this trait to the stream runtime.
pub trait NativePublisher: Send + Sync {
    type Image;
    type Proof;
    type Program: NativeExecutor;
    fn publish(
        &self,
        image: Self::Image,
        proof: &Self::Proof,
    ) -> Result<Self::Program, ExecuteError>;
}

/// One verified direct transfer. TSC fields are populated only by the timing build.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct LinkStep {
    pub edge: u32,
    pub destination: u32,
    pub begin_tsc: u64,
    pub end_tsc: u64,
}

pub const LINK_LIMIT: usize = 32;

#[repr(C)]
pub struct LinkTrace {
    pub count: usize,
    pub steps: [LinkStep; LINK_LIMIT],
}

impl Default for LinkTrace {
    fn default() -> Self {
        Self {
            count: 0,
            steps: [LinkStep::default(); LINK_LIMIT],
        }
    }
}

/// A pinned, read-only observation of a binding table or flow generation.
#[derive(Clone)]
pub struct BoundaryRevision {
    generation: Arc<AtomicU64>,
    observed: u64,
}

impl BoundaryRevision {
    pub fn capture(generation: &Arc<AtomicU64>) -> Self {
        Self {
            generation: generation.clone(),
            observed: generation.load(Ordering::Acquire),
        }
    }

    pub fn current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.observed
    }

    pub fn same_snapshot(&self, other: &Self) -> bool {
        self.observed == other.observed && Arc::ptr_eq(&self.generation, &other.generation)
    }

    /// The sealed x86 entry compares this aligned word while it holds the handle.
    pub fn native_operand(&self) -> (*const u64, u64) {
        (self.generation.as_ptr().cast_const(), self.observed)
    }
}

pub trait NativeExecutor: Send + Sync {
    type Frame;
    type Stop;
    fn supports_links(&self) -> bool {
        false
    }
    fn enter_linked(
        &self,
        _entry: u32,
        _frame: &mut Self::Frame,
        _guards: [&BoundaryRevision; 2],
        _trace: &mut LinkTrace,
    ) -> Result<Self::Stop, ExecuteError> {
        Err(ExecuteError::InvalidEntry)
    }

    fn supports_pages(&self) -> bool {
        false
    }
    fn enter_pages(
        &self,
        _pc: u32,
        _frame: &mut Self::Frame,
        _pages: &mut pages::PagedInvocation<'_>,
    ) -> Result<Self::Stop, ExecuteError> {
        Err(ExecuteError::InvalidView)
    }
    fn mixed_image_bytes(&self) -> usize { 0 }

    /// Run verified ordinary and atomic sites over one scoped shared view.
    fn supports_mixed(&self) -> bool { false }
    fn enter_mixed(
        &self, _entry: u32, _frame: &mut Self::Frame, _access: &mut mixed::MixedAccess<'_, '_>,
    ) -> Result<Self::Stop, ExecuteError> {
        Err(ExecuteError::InvalidView)
    }
    /// Enter an image whose memory instructions all perform naturally aligned,
    /// sequentially consistent 64-bit atomic operations. The backing words
    /// may be pinned on several CPUs simultaneously. View offsets and lengths
    /// use bytes, as they do in the exclusive and paged entries.
    fn supports_atomic_words(&self) -> bool {
        false
    }
    fn enter_atomic_words(
        &self,
        _pc: u32,
        _frame: &mut Self::Frame,
        _buffers: &[&[core::sync::atomic::AtomicU64]],
        _views: &[View],
    ) -> Result<Self::Stop, ExecuteError> {
        Err(ExecuteError::InvalidView)
    }
    fn enter(
        &self,
        pc: u32,
        frame: &mut Self::Frame,
        buffers: &mut [&mut [u8]],
        views: &[View],
    ) -> Result<Self::Stop, ExecuteError>;
}
