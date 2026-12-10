//! Build a data-only dispatch table from pinned, already sealed translations.
use crate::{KernelPublisher, Published};
use agent_base::native::{ImageRange, RegisterFrame};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    arch::global_asm,
    mem::{offset_of, size_of},
    sync::atomic::AtomicU64,
};
use iface_stream::{ExecuteError, NativePublisher, View};
use stream::{NativeFrame, NativeImage, NativeStop, VerifiedFragment, direct::*};

global_asm!(include_str!("direct.S"), options(att_syntax));
unsafe extern "C" {
    fn stream_direct_transfer();
    fn stream_direct_transfer_timed();
    fn stream_paged_transfer();
    fn stream_paged_transfer_timed();
}

pub(super) fn publish(
    image: Arc<NativeImage>,
    proof: &VerifiedFragment,
) -> Result<(Arc<Executor>, PublishedCode), ExecuteError> {
    let code = Arc::new(KernelPublisher.publish(image, proof)?);
    Ok((code.clone(), code))
}

pub(super) fn publish_batch(
    images: &[(Arc<NativeImage>, &VerifiedFragment)],
    observer: PublicationObserver<'_>,
) -> Result<Vec<Publication>, ExecuteError> {
    Ok(KernelPublisher::batch(images, observer)?
        .into_iter()
        .map(|code| {
            let code = Arc::new(code);
            (code.clone() as Arc<Executor>, code as PublishedCode)
        })
        .collect())
}

#[repr(C)]
struct Node {
    entry: usize,
    first_slot: usize,
    slots: usize,
    id: usize,
    flow: usize,
    approved: usize,
    env: usize,
    env_epoch: u64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Slot {
    target: u32,
    reason: u32,
    continuation: usize,
    arguments: [u8; 8],
    results: [u8; 8],
}

#[repr(C)]
struct Dispatch {
    transfer: usize,
    nodes: usize,
    slots: usize,
    trace: usize,
    _reserved: usize, // Stable offsets used by translated direct-entry stubs.
    views: usize,
    restart: usize,
    clocks: usize,
}

const _: () = {
    assert!(offset_of!(Dispatch, views) == 40 && offset_of!(Dispatch, restart) == 48);
    assert!(offset_of!(Dispatch, clocks) == 56);
    assert!(size_of::<Node>() == 64 && offset_of!(Node, flow) == 32);
    assert!(size_of::<Slot>() == 32 && offset_of!(Slot, results) == 24);
    assert!(size_of::<Transfer>() == 32 && offset_of!(Trace, steps) == 24);
    assert!(offset_of!(Trace, calls) == 1048 && size_of::<SavedCall>() == 216);
    assert!(offset_of!(SavedCall, scratch) == 192 && offset_of!(SavedCall, begin) == 208);
    assert!(TRANSFERS == 32 && CALL_DEPTH == 8);
};

struct Program {
    code: Arc<Published>,
    views: Vec<View>,
    // Native nodes borrow both counters until this graph is dropped.
    _guards: [iface_stream::BoundaryRevision; 2],
    _approved: Option<Arc<AtomicU64>>,
}

use smallvec::SmallVec;

struct Table {
    nodes: SmallVec<[Node; 4]>,
    slots: SmallVec<[Slot; 4]>,
    ranges: SmallVec<[ImageRange; 4]>,
    programs: SmallVec<[Program; 4]>,
    initial_views: SmallVec<[usize; 4]>,
    clocks: Vec<[u64; 4]>,
}

fn offsets(registers: [Option<u8>; 8]) -> Option<[u8; 8]> {
    let mut offsets = [192; 8];
    for (offset, reg) in offsets.iter_mut().zip(registers) {
        if let Some(reg) = reg {
            if reg >= 8 {
                return None;
            }
            *offset = reg * 8;
        }
    }
    Some(offsets)
}

pub(super) fn prepare(blocks: Vec<Block>, routes: &[Route]) -> Option<Box<dyn Graph>> {
    let mut nodes: SmallVec<[Node; 4]> = SmallVec::with_capacity(blocks.len());
    let mut programs: SmallVec<[Program; 4]> = SmallVec::with_capacity(blocks.len());
    let mut ranges: SmallVec<[ImageRange; 4]> = SmallVec::with_capacity(blocks.len());

    for (id, block) in blocks.into_iter().enumerate() {
        let code = block.code.downcast::<Published>().ok()?;
        code.checked_entry(0, &block.views).ok()?;
        let (flow, flow_epoch) = block.flow.native_operand();
        let (env, env_epoch) = block.environment.native_operand();
        // A fixed singleton normally starts at zero. For a nonzero fixed
        // generation keep an immutable expected word for the node's lifetime.
        static ZERO: AtomicU64 = AtomicU64::new(0);
        let approved = block.approved.or_else(|| {
            (flow_epoch != 0).then(|| Arc::new(AtomicU64::new(flow_epoch)))
        });
        nodes.push(Node {
            entry: code.code.address_at(code.image.direct_body(0)?)?,
            first_slot: 0,
            slots: 0,
            id,
            flow: flow.expose_provenance(),
            approved: approved.as_deref().unwrap_or(&ZERO).as_ptr().expose_provenance(),
            env: env.expose_provenance(),
            env_epoch,
        });
        ranges.push(code.code.range());
        programs.push(Program {
            code,
            views: block.views,
            _guards: [block.flow, block.environment],
            _approved: approved,
        });
    }
    for r in routes {
        let node = nodes.get_mut(r.source)?;
        node.slots = node.slots.max(r.pc as usize + 1);
    }
    let mut count = 0usize;
    for node in &mut nodes {
        node.first_slot = count;
        count = count.checked_add(node.slots)?;
    }
    if count > 8192 {
        return None;
    }
    let mut slots: SmallVec<[Slot; 4]> = SmallVec::from_elem(Slot::default(), count);
    let mut clocks = Vec::new();
    for r in routes {
        nodes.get(r.target)?;
        let slot = &mut slots[nodes[r.source].first_slot + r.pc as usize];
        slot.target = u32::try_from(r.target).ok()?;
        if !matches!(r.kind, RouteKind::Edge) {
            let source = &programs[r.source].code;
            slot.continuation = source
                .code
                .address_at(source.image.direct_body(r.pc.checked_add(1)?)?)?;
        }
        match r.kind {
            RouteKind::Edge => slot.reason = 10,
            RouteKind::Call(call) => {
                slot.reason = 3;
                slot.arguments = offsets(call.arguments)?;
                slot.results = offsets(call.results)?;
            }
            RouteKind::Word { operation: NativeWord::MonotonicClock(clock), result } => {
                if result >= 8 || r.target != r.source {
                    return None;
                }
                slot.reason = 14;
                slot.target = u32::try_from(clocks.len()).ok()?;
                slot.results[0] = result * 8;
                let hz = clock.frequency_hz();
                let multiplier = iface_platform::TscClock::multiplier_for(hz);
                clocks.push([clock.epoch_tsc(), hz.get(), multiplier, 0]);
            }
        }
    }
    // A nonzero sentinel admits a memoryless body without preparing any views.
    let initial_views = if programs.iter().any(|program| !program.views.is_empty()) {
        programs.iter()
            .map(|program| usize::from(program.views.is_empty()))
            .collect()
    } else {
        SmallVec::new()
    };
    Some(Box::new(Table {
        nodes,
        slots,
        ranges,
        programs,
        initial_views,
        clocks,
    }))
}

impl Graph for Table {
    fn enter(
        &self,
        node: usize,
        pc: u32,
        frame: &mut NativeFrame,
        regions: &[RegionPages],
        trace: &mut Trace,
        timestamps: bool,
    ) -> Result<NativeStop, ExecuteError> {
        trace.current = node;
        trace.count = 0;
        trace.depth = 0;
        let mut pc = pc;
        let mut views = self.initial_views.clone();
        // The caller and callee commonly each need one or two local views.
        // Their storage stays at fixed addresses even if the owners below move.
        let mut local = (!self.initial_views.is_empty())
            .then(|| [[iface_stream::pages::NativeView::default(); 4]; 2]);
        let mut local_slots = local.iter_mut().flatten();
        let mut descriptors: SmallVec<[iface_stream::pages::PinnedReadViews<'_>; 2]> = SmallVec::new();
        let mut tables = None;
        let transfer = match (views.is_empty(), timestamps) {
            (true, false) => stream_direct_transfer,
            (true, true) => stream_direct_transfer_timed,
            (false, false) => stream_paged_transfer,
            (false, true) => stream_paged_transfer_timed,
        } as unsafe extern "C" fn();
        let mut dispatch = Dispatch {
            transfer: transfer as usize,
            nodes: self.nodes.as_ptr().expose_provenance(),
            slots: self.slots.as_ptr().expose_provenance(),
            trace: core::ptr::from_mut(trace).expose_provenance(),
            _reserved: 0,
            views: 0,
            restart: core::ptr::from_mut(&mut trace.restart).expose_provenance(),
            clocks: self.clocks.as_ptr().expose_provenance(),
        };
        let mut cpu = RegisterFrame {
            words: frame.words,
            vectors: frame.vectors,
        };
        let result = loop {
            let program = self.programs.get(trace.current).ok_or(ExecuteError::InvalidEntry)?;
            let offset = program.code.image.direct_body(pc).ok_or(ExecuteError::InvalidEntry)?;
            if !views.is_empty() && views[trace.current] == 0 {
                let tables = tables.get_or_insert_with(|| iface_stream::pages::ReadPageTables::new(regions));
                let scratch = if program.views.len() <= 2 {
                    local_slots.next().map(|space| space.as_mut_slice())
                } else {
                    None
                };
                match tables.descriptors_in(&program.views, program.code.image.constant_pages(), scratch) {
                    Ok(node_views) => {
                        views[trace.current] = node_views.as_ptr().expose_provenance();
                        descriptors.push(node_views);
                    }
                    // Replay already committed transfers before re-admitting this node.
                    Err(_) if trace.count != 0 => break Ok(NativeStop::TransferBatch.encode()),
                    Err(err) => return Err(err),
                }
            }
            dispatch.views = views.as_ptr().expose_provenance();
            // Checked descriptors borrow pinned read-only pages. The dispatcher
            // spills before jumping to a body whose descriptors are missing.
            // All code, frames, guards and descriptors outlive each native entry.
            let stop = unsafe {
                program.code.code.enter_verified_group(
                    offset, &mut cpu, (&raw mut dispatch).cast(), &self.ranges,
                )
            };
            match stop {
                // Only an edge or call can reach an unprepared node. A return or
                // word-call continuation always targets a previously entered body.
                Ok(u64::MAX) => pc = 0,
                Err(ExecuteError::Busy) if trace.count != 0 => break Ok(NativeStop::TransferBatch.encode()),
                other => break other,
            }
        };
        frame.words = cpu.words;
        frame.vectors = cpu.vectors;
        NativeStop::decode(result?).ok_or(ExecuteError::InvalidStop)
    }
}
