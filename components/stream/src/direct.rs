//! The assembly adapter pins verified RX images and turns logical routes into
//! native addresses. The stream service only handles block and instruction IDs.
use crate::{NativeFrame, NativeImage, NativeStop, VerifiedFragment};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::any::Any;
use iface_environment::BoundaryRevision;
pub use iface_environment::NativeWord;
pub use iface_object::RegionPages;
use iface_stream::View;
use iface_stream::{ExecuteError, NativeExecutor};

pub type Executor = dyn NativeExecutor<Frame = NativeFrame, Stop = NativeStop>;
pub type PublishedCode = Arc<dyn Any + Send + Sync>;

pub type Publication = (Arc<Executor>, PublishedCode);

/// Ordered boundaries in a single uncached batch, observed on the publishing CPU.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum PublicationStage {
    Translating,
    Translated,
    Allocating,
    Writable,
    Copied,
    Sealed,
    Published,
}

pub type PublicationObserver<'a> = Option<&'a mut dyn FnMut(PublicationStage)>;
pub type BatchPublisher = fn(
    &[(Arc<NativeImage>, &VerifiedFragment)],
    PublicationObserver<'_>,
) -> Result<Vec<Publication>, ExecuteError>;

#[derive(Clone, Copy)]
pub struct Backend {
    pub publish: fn(Arc<NativeImage>, &VerifiedFragment) -> Result<Publication, ExecuteError>,
    pub publish_batch: BatchPublisher,
    pub prepare: fn(Vec<Block>, &[Route]) -> Option<Box<dyn Graph>>,
}

pub struct Block {
    pub code: PublishedCode,
    pub views: Vec<View>,
    pub flow: BoundaryRevision,
    /// Mutable routes refresh this approval after checking their own sources.
    pub approved: Option<Arc<core::sync::atomic::AtomicU64>>,
    pub environment: BoundaryRevision,
}

pub struct Route {
    pub source: usize,
    pub pc: u32,
    pub target: usize,
    pub kind: RouteKind,
}

#[derive(Clone, Copy)]
pub enum RouteKind {
    Edge,
    Call(Registers),
    Word { operation: NativeWord, result: u8 },
}

#[derive(Clone, Copy)]
pub struct Registers {
    pub arguments: [Option<u8>; 8],
    pub results: [Option<u8>; 8],
}

pub trait Graph: Send + Sync {
    fn enter(
        &self,
        node: usize,
        pc: u32,
        frame: &mut NativeFrame,
        regions: &[RegionPages],
        trace: &mut Trace,
        timestamps: bool,
    ) -> Result<NativeStop, ExecuteError>;
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Transfer {
    pub source: u32,
    pub target: u32,
    pub stop: u64,
    pub begin: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct SavedCall {
    pub frame: NativeFrame,
    // Unused argument/result lanes read zero or discard a write here.
    pub scratch: u64,
    pub caller: u32,
    pub pc: u32,
    pub begin: u64,
}

pub const TRANSFERS: usize = 32;
pub const CALL_DEPTH: usize = 8;

#[derive(Default)]
#[repr(C)]
pub struct Trace {
    pub count: usize,
    pub depth: usize,
    pub current: usize,
    pub steps: [Transfer; TRANSFERS],
    pub calls: [SavedCall; CALL_DEPTH],
    pub restart: NativeFrame,
}

impl NativeImage {
    /// Offset after the entry stub, for verified continuations in a pinned group.
    pub fn direct_body(&self, pc: u32) -> Option<usize> {
        if !self.direct || self.entry_offset(pc).is_none() {
            return None;
        }
        if self.view_count == 0 {
            self.source.as_ref()?.starts.get(pc as usize).copied()
        } else {
            let i = self
                .group_entries
                .binary_search_by_key(&pc, |entry| entry.0)
                .ok()?;
            Some(self.group_entries[i].1)
        }
    }
}
