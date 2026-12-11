mod atomic;
mod deleted;
pub use atomic::RetiredPublication;
#[cfg(not(target_os = "none"))]
pub use atomic::retry_publication_on_host;
use atomic::AtomicProgress;

use crate::{
    BindingState, MemoryView, NativeFrame, NativeStop, Offset, Op,
    VerifiedFragment,
};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use iface_activity::ResumeState;
use iface_environment::{
    Access, Binding, Environments, PinRequest, RegionPins, Slot, Target, WrittenPages,
};
use iface_kernel::Value;
use iface_object::{ContentHash, ObjectId, ObjectVersion};
use iface_stream::{ExecuteError, Exit, NativeExecutor, StreamError, View};

/// Pointers never survive a carrier invocation. A suspended fragment retains
/// its named binding snapshot. Only previously open slots are refreshed.
#[derive(Clone)]
pub struct BindingFrame {
    bindings: Vec<Binding>,
    deleted: Vec<(Slot, ObjectId)>,
    name_states: Vec<BindingState>,
    interface_indices: Vec<Option<usize>>,
    objects: Vec<PinRequest>,
    views: Vec<View>,
    stores: BTreeMap<u32, StoreSite>,
    pub(crate) shared_atomics: bool,
    builtins: BTreeMap<usize, iface_environment::PreparedBuiltin>,
    // A resumed caller can run through its next call or exit without touching a region.
    unpinned_entries: Vec<bool>,
    open_views: Vec<View>,
}

#[derive(Clone)]
struct StoreSite {
    buffer: usize,
    base: usize,
    offset: Offset,
    width: usize,
}

impl StoreSite {
    fn start(&self, frame: &NativeFrame) -> Option<usize> {
        // Constant views already start at the proved subrange.
        let relative = match self.offset {
            Offset::Constant(_) => 0,
            Offset::Register(r) => usize::try_from(frame.words[r.index()]).ok()?,
        };
        self.base.checked_add(relative)
    }
}

#[derive(Debug)]
pub(crate) enum BuiltinStop {
    Other,
    Complete,
    Pending(ObjectId, u64),
}

#[cfg(target_os = "none")]
use agent_base::native::measure_builtin;
#[cfg(not(target_os = "none"))]
fn measure_builtin<R>(call: impl FnOnce() -> R) -> R {
    call()
}

#[derive(Clone, Copy)]
pub(crate) enum EntryEvent {
    Enter,
    Primary(u64),
    Mixed(u64),
}

impl BindingFrame {
    pub fn load(
        proof: &VerifiedFragment,
        env: &dyn Environments,
        id: &ObjectId,
    ) -> Result<Self, StreamError> {
        if proof.names().is_empty() {
            return Self::new(proof, Vec::new());
        }
        let mut names = proof.names().iter().map(|n| (n.name.as_str(), n.expected.kind()));
        let bindings = env.load_fragment_bindings(id, proof.hash(), &mut names).map_err(fault)?;
        Self::new(proof, bindings).map(|frame| frame.prepare_builtins(env))
    }

    pub fn new(proof: &VerifiedFragment, bindings: Vec<Binding>) -> Result<Self, StreamError> {
        // Suspended callers retain the lowered views and name states. The
        // object-relative windows used to build those views can then be dropped.
        let execution = proof
            .execution_bindings(&bindings)
            .map_err(|e| StreamError::Fault(e.to_string()))?;
        // Canonical request order also gives every compatible fragment the
        // same page indices, independent of its instruction and slot order.
        let mut indices = BTreeMap::new();
        for view in &execution.views {
            if let MemoryView::Bound { region, .. } = view {
                indices.insert(&region.object, 0);
            }
        }
        let mut objects: Vec<_> = indices
            .iter_mut()
            .enumerate()
            .map(|(i, (&object, index))| {
                *index = i;
                PinRequest {
                    object: object.clone(),
                    write: false,
                }
            })
            .collect();
        let mut views = Vec::with_capacity(execution.views.len());
        let mut stores = BTreeMap::new();
        for (site, view) in proof.memory().iter().zip(&execution.views) {
            views.push(match view {
                MemoryView::Open => View::Open,
                MemoryView::OutOfBounds => View::Bounds,
                MemoryView::Bound { region, .. } => {
                    let buffer = indices[&region.object];
                    objects[buffer].write |= site.write;
                    let base = usize::try_from(region.offset).map_err(fault)?;
                    if site.write {
                        stores.insert(
                            site.pc,
                            StoreSite {
                                buffer,
                                base,
                                offset: site.offset,
                                width: site.width.into(),
                            },
                        );
                    }
                    View::Region {
                        buffer,
                        offset: base,
                        length: usize::try_from(region.length).map_err(fault)?,
                    }
                }
            });
        }
        let mixed = !objects.is_empty()
            && proof
                .instructions()
                .iter()
                .any(|i| matches!(i.op, Op::Call { .. }));
        let (unpinned_entries, open_views) = if mixed {
            let mut unpinned = alloc::vec![false; proof.instructions().len()];
            // Backward and cyclic jumps conservatively use the usual pin path.
            for (pc, ins) in proof.instructions().iter().enumerate().rev() {
                let next = unpinned.get(pc + 1).copied().unwrap_or(false);
                unpinned[pc] = match ins.op {
                    Op::Memory { .. } => false,
                    Op::Jump { condition, target } => {
                        unpinned[target as usize] && (condition.is_none() || next)
                    }
                    Op::Exit(_) | Op::CallEdge { .. } | Op::Return | Op::Call { .. } => true,
                    Op::Immediate(..) | Op::Word(..) | Op::WordImmediate(..) | Op::Lea(..) | Op::Vector(..) => next,
                };
            }
            (unpinned, alloc::vec![View::Open; views.len()])
        } else {
            (Vec::new(), Vec::new())
        };
        let mut interface_indices = Vec::new();
        for (name, state) in execution.names.iter().enumerate() {
            if let BindingState::Interface(slot) = state {
                interface_indices.resize(name + 1, None);
                interface_indices[name] = bindings.iter().position(|binding| binding.slot == *slot);
            }
        }
        Ok(Self {
            bindings,
            deleted: Vec::new(),
            name_states: execution.names,
            interface_indices,
            objects,
            views,
            stores,
            shared_atomics: proof.memory().iter().any(|site| site.atomic),
            builtins: BTreeMap::new(),
            unpinned_entries,
            open_views,
        })
    }

    pub(crate) fn target_ids(&self) -> impl Iterator<Item = &ObjectId> {
        use iface_environment::Implementor;
        self.bindings.iter().flat_map(|binding| match &binding.target {
            Target::Open(_) => [None, None],
            Target::Region(region) => [Some(&region.object), None],
            Target::Interface(interface) => match &interface.implementor {
                Implementor::Stream { flow, environment, .. } => [Some(flow), Some(environment)],
                Implementor::Agent(id) | Implementor::Device(id) => [Some(id), None],
                Implementor::Kernel { .. } => [None, None],
            },
        }).flatten()
    }

    /// Keep stored targets reachable while this activity owns the view. Reads
    /// and writes still use live page admission, independently of these GC pins.
    pub(crate) fn retain_targets(&self, store: &dyn iface_object::ObjectStore, held: &mut TargetPins)
        -> Result<(), StreamError>
    {
        let mut additional = smallvec::SmallVec::<[iface_object::VersionHandle; 1]>::new();
        for id in self.target_ids() {
            if held.iter().flat_map(|pins| pins.iter()).chain(&additional)
                .any(|pin| pin.revision().id == *id) { continue; }
            let version = match store.latest_version(id) {
                Ok(version) => version,
                // Volatile providers have no historical versions in this store.
                Err(iface_object::ObjectError::NotFound | iface_object::ObjectError::UnknownType
                    | iface_object::ObjectError::Unsupported) => continue,
                Err(error) => return Err(fault(error)),
            };
            let revision = iface_object::ObjectVersion { id: id.clone(), version };
            additional.push(store.retain_version(&revision).map_err(fault)?);
        }
        if !additional.is_empty() {
            if let Some(previous) = held {
                additional.extend(previous.iter().cloned());
            }
            *held = Some(match additional.into_inner() {
                Ok(single) => Arc::from(single),
                Err(multiple) => Arc::from(multiple.into_vec()),
            });
        }
        Ok(())
    }

    pub fn fill(&self, proof: &VerifiedFragment, binding: Binding) -> Result<Self, StreamError> {
        let mut bindings = self.bindings.clone();
        let existing = bindings
            .iter_mut()
            .find(|b| b.slot == binding.slot)
            .ok_or(StreamError::UnknownObject)?;
        if existing.name != binding.name || !matches!(existing.target, Target::Open(_)) {
            return Err(StreamError::Conflict);
        }
        *existing = binding;
        let mut frame = Self::new(proof, bindings)?;
        frame.deleted.clone_from(&self.deleted);
        Ok(frame)
    }

    pub(crate) fn prepare_builtins(mut self, env: &dyn Environments) -> Self {
        for i in 0..self.interface_indices.len() {
            if let Some(interface) = self.interface(i)
                && let Some(handler) = env.prepare_builtin(interface)
            {
                self.builtins.insert(i, handler);
            }
        }
        self
    }

    pub(crate) fn native_word(&self, name: usize) -> Option<iface_environment::NativeWord> {
        self.builtins.get(&name)?.words.as_ref()?.native_word()
    }

    pub(crate) fn builtin_name(&self, slot: usize) -> Option<&str> {
        self.builtins.get(&slot).map(|builtin| builtin.name.as_str())
    }

    pub(crate) fn call_builtin(
        &self,
        proof: &VerifiedFragment,
        pc: u32,
        cursor: &mut Cursor,
        caller: &iface_kernel::CallContext,
        now: impl FnOnce() -> u64,
    ) -> Result<BuiltinStop, StreamError> {
        if self.builtins.is_empty() {
            return Ok(BuiltinStop::Other);
        }
        let call = proof.interface_call(pc).map_err(fault)?;
        let Some(builtin) = self.builtins.get(&call.name) else {
            return Ok(BuiltinStop::Other);
        };
        cursor.pc = pc;
        measure_builtin(|| {
            if let Some(handler) = &builtin.words
                && call.fits_words()
            {
                call.invoke_words(
                    handler.as_ref(),
                    &caller.agent,
                    &caller.activity,
                    &mut cursor.frame,
                )
                .map_err(fault)?;
                cursor.pc += 1;
                return Ok(BuiltinStop::Complete);
            }

            let since = now();
            let request = iface_kernel::Call {
                name: builtin.name.clone(),
                arguments: call.arguments(&cursor.frame),
            };
            match builtin.handler.invoke(caller, request).map_err(fault)? {
                iface_kernel::CallOutcome::Pending(request) => {
                    Ok(BuiltinStop::Pending(request, since))
                }
                iface_kernel::CallOutcome::Returned(values) => {
                    cursor.pc = call.complete(&mut cursor.frame, &values).map_err(|_| {
                        fault(iface_kernel::CallError::Failed(
                            "interface return type differs from signature".into(),
                        ))
                    })?;
                    Ok(BuiltinStop::Complete)
                }
            }
        })
    }

    pub fn objects(&self) -> &[PinRequest] {
        &self.objects
    }
    pub fn views(&self) -> &[View] {
        &self.views
    }

    pub(crate) fn interface(&self, name: usize) -> Option<&iface_environment::Interface> {
        let index = (*self.interface_indices.get(name)?)?;
        match &self.bindings[index].target {
            Target::Interface(interface) => Some(interface),
            _ => None,
        }
    }

    pub fn binding(&self, slot: Slot) -> Result<&Binding, StreamError> {
        self.bindings
            .iter()
            .find(|b| b.slot == slot)
            .ok_or(StreamError::UnknownObject)
    }

    fn store_address(&self, pc: u32, frame: &NativeFrame) -> Option<(u32, usize)> {
        Some((pc, self.stores.get(&pc)?.start(frame)?))
    }

    fn written_site(
        &self, pc: u32, frame: &NativeFrame, address: Option<(u32, usize)>,
        written: &mut [WrittenPages],
    ) -> Result<u32, StreamError> {
        let store = self.stores.get(&pc).ok_or(StreamError::InvalidEdge)?;
        let saved = address.filter(|(site, _)| *site == pc).map(|(_, offset)| offset);
        let start = saved.or_else(|| store.start(frame)).ok_or(StreamError::InvalidEdge)?;
        let last = start.checked_add(store.width - 1).ok_or(StreamError::InvalidEdge)?;
        written[store.buffer].extend(start / iface_object::PAGE_SIZE..=last / iface_object::PAGE_SIZE);
        Ok(pc + 1)
    }

    pub(crate) fn enter_for(
        &self,
        program: &dyn NativeExecutor<Frame = NativeFrame, Stop = NativeStop>,
        source: Option<&crate::native::SourceMap>,
        mixed: Option<&crate::interpret::Interpreter>,
        env: &ObjectId,
        pins: &dyn RegionPins,
        holder: Option<&ObjectId>,
        cursor: &mut Cursor,
        measure: bool,
        atomic_observer: &mut Option<&mut dyn FnMut(bool)>,
        mut on_pin: impl FnMut(EntryEvent),
    ) -> Result<NativeStop, StreamError> {
        if source.is_some_and(|s| cursor.pc as usize >= s.starts.len()) {
            return Err(StreamError::InvalidEdge);
        }
        cursor.copied_bytes = 0;
        cursor.published_pages = 0;
        let enter = |entry: u32,
                     pc: &mut u32,
                     buffers: &mut [&mut [u8]],
                     frame: &mut NativeFrame,
                     views: &[View]| {
            program.enter(entry, frame, buffers, views)
                .map_err(|error| execution_error(error, source, pc))
        };
        let unpinned = !cursor.has_checkpoint()
            && self.unpinned_entries.get(cursor.pc as usize).copied() == Some(true);
        if self.objects.is_empty() || unpinned {
            let views = if unpinned {
                &self.open_views
            } else {
                &self.views
            };
            on_pin(EntryEvent::Enter);
            let result = enter(cursor.pc, &mut cursor.pc, &mut [], &mut cursor.frame, views);
            on_pin(EntryEvent::Primary(1));
            return result;
        }
        if self.shared_atomics {
            if mixed.is_none() && !program.supports_mixed() && !program.supports_atomic_words() {
                return Err(StreamError::Fault("executor does not support shared atomic access".into()));
            }
            return self.enter_atomic(program, source, mixed, env, pins, holder, cursor, atomic_observer, &mut on_pin);
        }
        if program.supports_pages()
            && let Some(stop) = self.enter_pages(
                program,
                source,
                env,
                pins,
                holder,
                cursor,
                measure,
                &mut on_pin,
            )?
        {
            return Ok(stop);
        }
        let mut stop = None;
        let mut frame = cursor.frame;
        let mut pc = cursor.pc;
        let mut next_checkpoint = None;
        let previous = cursor.checkpoint.as_deref();
        let (start_pc, start_frame) = previous.map_or((pc, frame), |s| (s.pc, s.frame));
        pins.with_fragment_pages(env, &self.objects, &mut |buffers, written, snapshot| {
            if measure {
                cursor.copied_bytes = buffers.iter().map(|b| b.len()).sum();
            }
            let current = previous.map(|_| snapshot());
            if let Some(saved) = previous {
                if current.as_ref() == Some(&saved.snapshot) {
                    if let Err(error) = saved.overlay(buffers, written) {
                        written.iter_mut().for_each(WrittenPages::clear);
                        stop = Some(Err(error));
                        return;
                    }
                } else {
                    // Another writer committed while this activity was off CPU.
                    // Replay just the unpublished part with its original registers.
                    pc = start_pc;
                    frame = start_frame;
                }
            }
            let mut saved_address = None;
            let mut entry = pc;
            let mut entries = 0;
            on_pin(EntryEvent::Enter);
            stop = Some(loop {
                entries += 1;
                match enter(entry, &mut pc, buffers, &mut frame, &self.views) {
                    Ok(NativeStop::WriteAddress(site)) => {
                        saved_address = self.store_address(site, &frame);
                        entry = crate::native::ADDRESS_ENTRY | site;
                    }
                    Ok(NativeStop::Written(site)) => {
                        match self.written_site(site, &frame, saved_address.take(), written) {
                            Ok(next) => {
                                pc = next;
                                entry = next;
                            }
                            Err(error) => break Err(error),
                        }
                    }
                    result => break result,
                }
            });
            on_pin(EntryEvent::Primary(entries));
            if matches!(stop, Some(Ok(NativeStop::Yield(_)))) && !self.stores.is_empty() {
                let saved = Checkpoint::capture(
                    start_pc,
                    start_frame,
                    current.unwrap_or_else(snapshot),
                    buffers,
                    written,
                );
                written.iter_mut().for_each(WrittenPages::clear);
                match saved {
                    Ok(checkpoint) => next_checkpoint = Some(Arc::new(checkpoint)),
                    Err(error) => stop = Some(Err(error)),
                }
            }
            if measure {
                cursor.published_pages = written.iter().map(WrittenPages::len).sum();
            }
        })
        .map_err(|e| {
            if stop.is_none() && e == iface_environment::EnvironmentError::Unknown {
                StreamError::UnknownObject
            } else if e == iface_environment::EnvironmentError::Busy {
                StreamError::Running
            } else {
                fault(e)
            }
        })?;
        cursor.checkpoint = next_checkpoint;
        cursor.frame = frame;
        cursor.pc = pc;
        stop.ok_or(StreamError::Conflict)?
    }

    fn enter_pages(
        &self,
        program: &dyn NativeExecutor<Frame = NativeFrame, Stop = NativeStop>,
        source: Option<&crate::native::SourceMap>,
        env: &ObjectId,
        pins: &dyn RegionPins,
        holder: Option<&ObjectId>,
        cursor: &mut Cursor,
        measure: bool,
        on_pin: &mut dyn FnMut(EntryEvent),
    ) -> Result<Option<NativeStop>, StreamError> {
        use iface_environment::{DirtyPages, PageAdmission};
        use iface_stream::pages::PagedInvocation;
        let (mut pc, mut frame) = (cursor.pc, cursor.frame);
        let (start_pc, start_frame) = cursor
            .page_checkpoint
            .as_ref()
            .map_or((pc, frame), |c| (c.pc, c.frame));
        let mut result = None;
        let mut paused = None;
        let mut ran = false;
        let admission =
            pins.with_region_pages(env, &self.objects, holder, &mut |views, revisions| {
                ran = true;
                let mut dirty = match cursor.page_checkpoint.take() {
                    Some(c) if c.revisions == revisions => Arc::unwrap_or_clone(c).dirty,
                    prior => {
                        if prior.is_some() {
                            pc = start_pc;
                            frame = start_frame;
                        }
                        alloc::vec![DirtyPages::new(); views.len()]
                    }
                };
                let mut entry = pc;
                let mut entries = 0;
                let mut copied = 0;
                on_pin(EntryEvent::Enter);
                result = Some((|| {
                    let mut pages =
                        PagedInvocation::new(views, &mut dirty, &self.views).map_err(fault)?;
                    loop {
                        entries += 1;
                        match program.enter_pages(entry, &mut frame, &mut pages) {
                            Ok(NativeStop::PrivatePage(site)) => {
                                let store =
                                    self.stores.get(&site).ok_or(StreamError::InvalidEdge)?;
                                let start = store.start(&frame).ok_or(StreamError::InvalidEdge)?;
                                let count = pages
                                    .prepare_write(store.buffer, start, store.width)
                                    .map_err(fault)?;
                                if count == 0 {
                                    return Err(StreamError::InvalidEdge);
                                }
                                copied += count;
                                entry = site;
                            }
                            Ok(stop) => return Ok(stop),
                            Err(error) => return Err(execution_error(error, source, &mut pc)),
                        }
                    }
                })());
                on_pin(EntryEvent::Primary(entries));
                cursor.copied_bytes = copied * iface_object::PAGE_SIZE;
                if matches!(result, Some(Ok(NativeStop::Yield(_)))) && !self.stores.is_empty() {
                    paused = Some(Arc::new(PageCheckpoint {
                        pc: start_pc,
                        frame: start_frame,
                        revisions: revisions.to_vec(),
                        dirty,
                    }));
                    Vec::new()
                } else {
                    if measure {
                        cursor.published_pages = dirty.iter().map(DirtyPages::len).sum();
                    }
                    dirty
                }
            });
        match admission {
            Ok(PageAdmission::Unsupported) => Ok(None),
            Ok(PageAdmission::Contended(pin)) => {
                cursor.contended = Some(pin);
                Err(StreamError::Running)
            }
            Ok(PageAdmission::Completed) => {
                cursor.page_checkpoint = paused;
                cursor.pc = pc;
                cursor.frame = frame;
                result.ok_or(StreamError::Conflict)?.map(Some)
            }
            Err(e) => {
                // Publication did not confirm. Retry from the last published frame.
                if ran {
                    cursor.pc = start_pc;
                    cursor.frame = start_frame;
                }
                if !ran && e == iface_environment::EnvironmentError::Unknown {
                    Err(StreamError::UnknownObject)
                } else { Err(fault(e)) }
            }
        }
    }

    pub(crate) fn slot(&self, name: usize) -> Result<Slot, StreamError> {
        match self.name_states.get(name) {
            Some(
                BindingState::Open(Some(slot))
                | BindingState::Interface(slot)
                | BindingState::Region { slot, .. },
            ) => Ok(*slot),
            _ => Err(StreamError::UnknownObject),
        }
    }
}

pub(crate) fn execution_error(
    error: ExecuteError, source: Option<&crate::native::SourceMap>, pc: &mut u32,
) -> StreamError {
    if error == ExecuteError::Busy {
        return StreamError::Running;
    }
    if let ExecuteError::Fault(hardware) = error
        && let Some(site) = source.and_then(|map| map.pc(hardware.offset))
    {
        *pc = site;
    }
    fault(error)
}

pub(crate) fn fault(error: impl core::fmt::Debug) -> StreamError {
    StreamError::Fault(format!("{error:?}"))
}

/// A scheduling pause owns only ordinary bytes. Reacquiring the pins also
/// rechecks the committed inputs before any saved store is used.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Checkpoint {
    pc: u32,
    frame: NativeFrame,
    snapshot: Vec<ObjectVersion>,
    pages: Vec<SavedPage>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SavedPage {
    buffer: usize,
    number: usize,
    bytes: Box<[u8]>,
}

impl Checkpoint {
    fn capture(
        pc: u32,
        frame: NativeFrame,
        snapshot: Vec<ObjectVersion>,
        buffers: &[&mut [u8]],
        written: &[WrittenPages],
    ) -> Result<Self, StreamError> {
        let mut pages = Vec::new();
        for (buffer, marks) in written.iter().enumerate() {
            for &number in marks {
                let body = &buffers[buffer];
                let bytes = &body[Self::range(number, body.len())?];
                pages.push(SavedPage {
                    buffer,
                    number,
                    bytes: bytes.into(),
                });
            }
        }
        Ok(Self {
            pc,
            frame,
            snapshot,
            pages,
        })
    }

    fn overlay(
        &self,
        buffers: &mut [&mut [u8]],
        written: &mut [WrittenPages],
    ) -> Result<(), StreamError> {
        for page in &self.pages {
            let body = buffers.get_mut(page.buffer).ok_or(StreamError::Conflict)?;
            let range = Self::range(page.number, body.len())?;
            if range.len() != page.bytes.len() {
                return Err(StreamError::Conflict);
            }
            body[range].copy_from_slice(&page.bytes);
            written[page.buffer].insert(page.number);
        }
        Ok(())
    }

    fn range(number: usize, len: usize) -> Result<core::ops::Range<usize>, StreamError> {
        let start = number
            .checked_mul(iface_object::PAGE_SIZE)
            .filter(|&start| start < len)
            .ok_or(StreamError::Conflict)?;
        Ok(start..start.saturating_add(iface_object::PAGE_SIZE).min(len))
    }
}

#[derive(Clone)]
struct PageCheckpoint {
    pc: u32,
    frame: NativeFrame,
    revisions: Vec<iface_object::ObjectVersion>,
    dirty: Vec<iface_environment::DirtyPages>,
}

impl core::fmt::Debug for PageCheckpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageCheckpoint")
            .field("pc", &self.pc)
            .field("revisions", &self.revisions)
            .finish_non_exhaustive()
    }
}

impl PartialEq for PageCheckpoint {
    fn eq(&self, other: &Self) -> bool {
        use core::sync::atomic::Ordering::Relaxed;
        self.pc == other.pc
            && self.frame == other.frame
            && self.revisions == other.revisions
            && self.dirty.len() == other.dirty.len()
            && self.dirty.iter().zip(&other.dirty).all(|(a, b)| {
                a.len() == b.len()
                    && a.iter().zip(b).all(|((i, p), (j, q))| {
                        i == j
                            && (Arc::ptr_eq(p, q)
                                || p.0
                                    .iter()
                                    .zip(&q.0)
                                    .all(|(x, y)| x.load(Relaxed) == y.load(Relaxed)))
                    })
            })
    }
}
impl Eq for PageCheckpoint {}

pub(crate) type TargetPins = Option<Arc<[iface_object::VersionHandle]>>;

/// The stack and the saved registers belong to one activity, even when several
/// activities share both the program and the environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub fragment: ContentHash,
    pub pc: u32,
    pub frame: NativeFrame,
    pub stack: Vec<Exit>,
    // Frames saved in outer stream environments before entering this cursor.
    pub(crate) caller_depth: usize,
    pub(crate) target_pins: TargetPins,
    checkpoint: Option<Arc<Checkpoint>>,
    page_checkpoint: Option<Arc<PageCheckpoint>>,
    atomic: Option<AtomicProgress>,
    shared_writes: crate::mixed::SharedWrites,
    pub(crate) contended: Option<iface_object::BytePin>,
    pub(crate) published_pages: usize,
    pub(crate) copied_bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopAction {
    Edge(Exit),
    Checkpoint,
    Access { slot: Slot, detail: Access },
    Fault(String),
}

impl Cursor {
    pub fn new(fragment: ContentHash) -> Self {
        Self {
            fragment,
            pc: 0,
            frame: NativeFrame::default(),
            stack: Vec::new(),
            caller_depth: 0,
            target_pins: None,
            checkpoint: None,
            page_checkpoint: None,
            atomic: None,
            shared_writes: Default::default(),
            contended: None,
            published_pages: 0,
            copied_bytes: 0,
        }
    }

    pub(crate) fn call_depth(&self) -> usize {
        self.caller_depth + self.stack.len()
    }

    pub(crate) fn has_checkpoint(&self) -> bool {
        self.checkpoint.is_some() || self.page_checkpoint.is_some() || self.atomic.is_some()
    }

    pub(crate) fn save_clean_pages(
        &mut self,
        pc: u32,
        frame: NativeFrame,
        revisions: Vec<iface_object::ObjectVersion>,
    ) {
        let dirty = alloc::vec![iface_environment::DirtyPages::new(); revisions.len()];
        self.page_checkpoint = Some(Arc::new(PageCheckpoint {
            pc,
            frame,
            revisions,
            dirty,
        }));
    }

    pub fn resume(&self) -> ResumeState {
        ResumeState::Stream {
            fragment: self.fragment,
            instruction: self.pc,
            frame: self.frame.boundary(),
        }
    }

    pub fn enter_fragment(&mut self, fragment: ContentHash) {
        self.fragment = fragment;
        self.pc = 0;
        self.target_pins = None;
    }

    pub fn stopped(
        &mut self,
        proof: &VerifiedFragment,
        bindings: &BindingFrame,
        stop: NativeStop,
    ) -> Result<StopAction, StreamError> {
        if self.fragment != proof.hash() {
            return Err(StreamError::Conflict);
        }
        let pc = match stop {
            NativeStop::TransferBatch
            | NativeStop::WordReturned(_)
            | NativeStop::PrivatePage(_)
            | NativeStop::WriteAddress(_)
            | NativeStop::Written(_) => return Err(StreamError::InvalidEdge),
            NativeStop::Exit(_) => {
                return proof
                    .transfer(stop, &mut self.stack)
                    .map(StopAction::Edge)
                    .map_err(fault);
            }
            NativeStop::ExitAt(pc)
            | NativeStop::CallEdge(pc)
            | NativeStop::Return(pc)
            | NativeStop::Interface(pc)
            | NativeStop::Yield(pc)
            | NativeStop::OpenRegion(pc)
            | NativeStop::Bounds(pc)
            | NativeStop::DivideByZero(pc)
            | NativeStop::Unaligned(pc) => pc,
        };
        let instruction = proof
            .instructions()
            .get(pc as usize)
            .ok_or(StreamError::InvalidEdge)?;
        self.pc = pc;
        Ok(match stop {
            NativeStop::ExitAt(_) | NativeStop::CallEdge(_) | NativeStop::Return(_) => {
                match proof.transfer_from(stop, &mut self.stack, self.caller_depth) {
                    Ok(edge) => StopAction::Edge(edge),
                    Err(e) if e.reason == crate::STACK_OVERFLOW => StopAction::Fault(e.reason),
                    Err(e) => StopAction::Fault(e.to_string()),
                }
            }
            NativeStop::Yield(_) => StopAction::Checkpoint,
            NativeStop::Interface(_) => {
                let call = proof.interface_call(pc).map_err(fault)?;
                StopAction::Access {
                    slot: bindings.slot(call.name)?,
                    detail: Access::Call(call.arguments(&self.frame)),
                }
            }
            NativeStop::OpenRegion(_) => {
                let Op::Memory { site, .. } = instruction.op else {
                    return Err(StreamError::InvalidEdge);
                };
                let access = &proof.memory()[site];
                let slot = bindings.slot(access.name)?;
                if let Some((_, target)) = bindings.deleted.iter().find(|(s, _)| *s == slot) {
                    return Ok(StopAction::Fault(format!("target deleted: {target} at pc {pc}")));
                }
                let offset = match access.offset {
                    Offset::Constant(n) => n,
                    Offset::Register(r) => self.frame.words[r.index()],
                };
                StopAction::Access {
                    slot: bindings.slot(access.name)?,
                    detail: Access::Memory {
                        offset,
                        length: u64::from(access.width),
                        write: access.write,
                    },
                }
            }
            NativeStop::Bounds(_) => {
                StopAction::Fault(format!("Line {} region access out of bounds", instruction.line))
            }
            NativeStop::DivideByZero(_) => {
                StopAction::Fault(format!("Line {} integer division by zero", instruction.line))
            }
            NativeStop::Unaligned(_) => {
                StopAction::Fault(format!("The atomic address on line {} is misaligned", instruction.line))
            }
            NativeStop::Exit(_)
            | NativeStop::TransferBatch
            | NativeStop::WordReturned(_)
            | NativeStop::PrivatePage(_)
            | NativeStop::Written(_)
            | NativeStop::WriteAddress(_) => {
                unreachable!()
            }
        })
    }

    pub fn reply(&mut self, proof: &VerifiedFragment, values: &[Value]) -> Result<(), StreamError> {
        if self.fragment != proof.hash() {
            return Err(StreamError::Conflict);
        }
        self.pc = proof
            .interface_call(self.pc)
            .map_err(fault)?
            .complete(&mut self.frame, values)
            .map_err(fault)?;
        Ok(())
    }
}
