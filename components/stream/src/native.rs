use crate::{
    ir::*,
    verify::{binding_state, index_bindings},
};
use alloc::{format, sync::Arc, vec::Vec};
use iface_environment::{Binding, Region, Slot, Target, ValueType};
use iface_kernel::Value;
use iface_object::ContentHash;
use iface_stream::Exit;

pub use iface_stream::RegisterFrame as NativeFrame;

/// Result returned in RAX. Only Exit carries an edge number; other payloads are PCs.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum NativeStop {
    Exit(u32),
    CallEdge(u32),
    Return(u32),
    Interface(u32),
    Yield(u32),
    OpenRegion(u32),
    Bounds(u32),
    DivideByZero(u32),
    Unaligned(u32),
    /// Internal to a tracked pin transaction, after the store at this PC.
    Written(u32),
    /// Retry the store at this PC after admitting its private pages.
    PrivatePage(u32),
    /// Save an address register before an atomic exchange overwrites it.
    WriteAddress(u32),
    /// Tracked runtime images preserve the source PC when branches share an exit.
    ExitAt(u32),
    /// A group filled its transfer log after committing the destination cursor.
    TransferBatch,
    /// Internal transfer record. Its payload is the caller's continuation PC.
    WordReturned(u32),
}

// The high bit resumes an exchange after saving its original address.
pub(crate) const ADDRESS_ENTRY: u32 = 1 << 31;

impl NativeStop {
    pub fn encode(self) -> u64 {
        let (reason, payload) = match self {
            Self::Exit(n) => (0, n),
            Self::CallEdge(n) => (1, n),
            Self::Return(n) => (2, n),
            Self::Interface(n) => (3, n),
            Self::Yield(n) => (4, n),
            Self::OpenRegion(n) => (5, n),
            Self::Bounds(n) => (6, n),
            Self::DivideByZero(n) => (7, n),
            Self::Unaligned(n) => (8, n),
            Self::Written(n) => (9, n),
            Self::ExitAt(n) => (10, n),
            Self::WriteAddress(n) => (11, n),
            Self::PrivatePage(n) => (12, n),
            Self::TransferBatch => (13, 0),
            Self::WordReturned(n) => (14, n),
        };
        (reason << 32) | u64::from(payload)
    }

    pub fn decode(word: u64) -> Option<Self> {
        let payload = word as u32;
        Some(match word >> 32 {
            0 => Self::Exit(payload),
            1 => Self::CallEdge(payload),
            2 => Self::Return(payload),
            3 => Self::Interface(payload),
            4 => Self::Yield(payload),
            5 => Self::OpenRegion(payload),
            6 => Self::Bounds(payload),
            7 => Self::DivideByZero(payload),
            8 => Self::Unaligned(payload),
            9 => Self::Written(payload),
            10 => Self::ExitAt(payload),
            11 => Self::WriteAddress(payload),
            12 => Self::PrivatePage(payload),
            13 if payload == 0 => Self::TransferBatch,
            14 => Self::WordReturned(payload),
            _ => return None,
        })
    }
}

#[derive(Debug)]
pub(crate) struct SourceMap {
    pub(crate) starts: Vec<usize>,
    pub(crate) end: usize,
    pub(crate) cold: Vec<(usize, usize, u32)>,
}

impl SourceMap {
    pub(crate) fn pc(&self, offset: usize) -> Option<u32> {
        if offset >= self.end {
            let i = self.cold.partition_point(|&(_, end, _)| end <= offset);
            return self.cold.get(i).and_then(|&(start, _, pc)| (start <= offset).then_some(pc));
        }
        self.starts
            .partition_point(|start| *start <= offset)
            .checked_sub(1)
            .map(|pc| pc as u32)
    }

}

#[derive(Debug)]
pub struct NativeImage {
    pub(crate) hash: ContentHash,
    pub(crate) bytes: Vec<u8>,
    pub(crate) entries: Vec<(u32, usize)>,
    pub(crate) view_count: usize,
    pub(crate) constant_pages: Arc<[iface_stream::pages::ConstantPage]>,
    pub(crate) link_exits: Vec<(u32, usize, NativeStop)>,
    pub(crate) linked: bool,
    pub(crate) direct: bool,
    pub(crate) group_entries: Vec<(u32, usize)>,
    pub(crate) source: Option<Arc<SourceMap>>,
}

impl NativeImage {
    pub fn hash(&self) -> ContentHash {
        self.hash
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn is_linked(&self) -> bool {
        self.linked
    }
    pub fn supports_pages(&self) -> bool {
        self.source.is_some()
    }
    pub fn view_count(&self) -> usize {
        self.view_count
    }
    pub fn constant_pages(&self) -> &Arc<[iface_stream::pages::ConstantPage]> {
        &self.constant_pages
    }
    /// Only published stubs reload the frame and establish the trusted registers.
    pub fn entry_offset(&self, pc: u32) -> Option<usize> {
        self.entries
            .binary_search_by_key(&pc, |entry| entry.0)
            .ok()
            .map(|i| self.entries[i].1)
    }
}

/// A pin request for layer zero. Region.offset is relative to the backing object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemoryView {
    Open,
    OutOfBounds,
    Bound { slot: Slot, region: Region },
}

/// Built afresh from each binding snapshot, separate from the cached code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecutionBindings {
    pub names: Vec<BindingState>,
    pub views: Vec<MemoryView>,
}

impl VerifiedFragment {
    pub(crate) fn execution_bindings(
        &self,
        bindings: &[Binding],
    ) -> Result<ExecutionBindings, Diagnostic> {
        // Environment snapshots normally arrive in verified name order.
        // A binding snapshot may contain sparse or unordered bindings.
        let ordered = self.names.len() == bindings.len()
            && self.names.iter().zip(bindings).all(|(n, b)| n.name == b.name);
        let index = if ordered { None } else { Some(index_bindings(bindings)?) };
        let at = |i: usize| match &index {
            Some(map) => map.get(self.names[i].name.as_str()).copied(),
            None => bindings.get(i),
        };
        let mut names = Vec::with_capacity(self.names.len());
        for (i, name) in self.names.iter().enumerate() {
            names.push(binding_state(name, at(i))?);
        }
        let mut views = Vec::with_capacity(self.memory.len());
        for site in &self.memory {
            let name = &self.names[site.name].name;
            let Some(Binding { slot, target: Target::Region(region), .. }) = at(site.name)
            else {
                views.push(MemoryView::Open);
                continue;
            };
            let line = self.code[site.pc as usize].line;
            region.offset.checked_add(region.length).ok_or_else(|| {
                Diagnostic::new(line, format!("Binding object range of area {name} exceeds u64"))
            })?;
            let mut range = region.clone();
            if let Offset::Constant(start) = site.offset {
                let width = u64::from(site.width);
                // Verification checked start + width for overflow. Rebinding can
                // shorten a region. Defer that fault until the site is reached.
                if start + width > range.length {
                    views.push(MemoryView::OutOfBounds);
                    continue;
                }
                range.offset += start;
                range.length = width;
            }
            views.push(MemoryView::Bound {
                slot: *slot,
                region: range,
            });
        }
        Ok(ExecutionBindings { names, views })
    }

    /// Resolve a boundary transfer exactly once. Keep the returned edge while
    /// waiting for code, so retrying an open edge never pushes or pops twice.
    pub(crate) fn transfer(&self, stop: NativeStop, stack: &mut Vec<Exit>) -> Result<Exit, Diagnostic> {
        self.transfer_from(stop, stack, 0)
    }

    pub(crate) fn transfer_from(
        &self,
        stop: NativeStop,
        stack: &mut Vec<Exit>,
        caller_depth: usize,
    ) -> Result<Exit, Diagnostic> {
        let number = match stop {
            NativeStop::Exit(n) if (n as usize) < self.exits.len() => n,
            NativeStop::ExitAt(pc) => {
                let instruction = self.at(pc)?;
                let Op::Exit(n) = instruction.op else {
                    return Err(Diagnostic::new(instruction.line, "The stop position must be exit"));
                };
                n
            }
            NativeStop::CallEdge(pc) => {
                let instruction = self.at(pc)?;
                let Op::CallEdge {
                    target,
                    continuation,
                } = instruction.op
                else {
                    return Err(Diagnostic::new(instruction.line, "The stop position must be call.edge"));
                };
                if caller_depth + stack.len() >= crate::MAX_CALL_DEPTH {
                    return Err(Diagnostic::new(instruction.line, crate::STACK_OVERFLOW));
                }
                stack.push(Exit {
                    fragment: self.hash,
                    number: continuation,
                });
                target
            }
            NativeStop::Return(pc) => {
                let instruction = self.at(pc)?;
                if instruction.op != Op::Return {
                    return Err(Diagnostic::new(instruction.line, "The stop position must be ret"));
                }
                return stack
                    .pop()
                    .ok_or_else(|| Diagnostic::new(instruction.line, "Stream call stack is empty at ret"));
            }
            _ => return Err(Diagnostic::new(1, "The stop reason or exit number cannot be used for edge transfer")),
        };
        Ok(Exit {
            fragment: self.hash,
            number,
        })
    }

    fn at(&self, pc: u32) -> Result<&Instruction, Diagnostic> {
        self.code
            .get(pc as usize)
            .ok_or_else(|| Diagnostic::new(1, format!("Invalid instruction number {pc}")))
    }

    pub(crate) fn interface_call(&self, pc: u32) -> Result<InterfaceCall<'_>, Diagnostic> {
        let instruction = self.at(pc)?;
        let Op::Call {
            name,
            arguments,
            results,
        } = &instruction.op
        else {
            return Err(Diagnostic::new(instruction.line, "The stop position must be a call interface"));
        };
        let Expected::Interface(types) = &self.names[*name].expected else {
            unreachable!("verified call")
        };
        Ok(InterfaceCall {
            name: *name,
            pc,
            line: instruction.line,
            types,
            arguments,
            results,
        })
    }
}

pub(crate) struct InterfaceCall<'a> {
    /// Index into ExecutionBindings.names for the active environment.
    pub name: usize,
    pc: u32,
    line: usize,
    types: &'a CallTypes,
    arguments: &'a [Gpr],
    results: &'a [Gpr],
}

impl InterfaceCall<'_> {
    pub(crate) fn fits_words(&self) -> bool {
        self.arguments.len() <= 8 && self.results.len() <= 8
    }

    pub(crate) fn invoke_words(
        &self,
        handler: &dyn iface_environment::WordBuiltin,
        agent: &iface_object::ObjectId,
        activity: &iface_object::ObjectId,
        frame: &mut NativeFrame,
    ) -> Result<(), iface_kernel::CallError> {
        let mut arguments = [0; 8];
        let mut results = [0; 8];
        for (word, register) in arguments.iter_mut().zip(self.arguments) {
            *word = frame.words[register.index()];
        }
        handler.invoke_words(
            agent,
            activity,
            &arguments[..self.arguments.len()],
            &mut results[..self.results.len()],
        )?;
        for (register, word) in self.results.iter().zip(results) {
            frame.words[register.index()] = word;
        }
        Ok(())
    }

    pub(crate) fn arguments(&self, frame: &NativeFrame) -> Vec<Value> {
        self.argument_values(frame).collect()
    }

    pub(crate) fn argument_values<'a>(
        &'a self,
        frame: &'a NativeFrame,
    ) -> impl ExactSizeIterator<Item = Value> + 'a {
        self.arguments
            .iter()
            .zip(&self.types.parameters)
            .map(|(r, ty)| {
                let word = frame.words[r.index()];
                match ty {
                    ValueType::U64 => Value::U64(word),
                    ValueType::I64 => Value::I64(word as i64),
                    _ => unreachable!("verified register type"),
                }
            })
    }

    /// Apply a completed reply atomically and give the dispatcher its resume PC.
    pub(crate) fn complete(&self, frame: &mut NativeFrame, values: &[Value]) -> Result<u32, Diagnostic> {
        if values.len() != self.results.len() {
            return Err(Diagnostic::new(self.line, "The number of results returned by the interface does not match the declaration"));
        }
        let mut words = frame.words;
        for ((r, ty), value) in self.results.iter().zip(&self.types.returns).zip(values) {
            words[r.index()] = match (ty, value) {
                (ValueType::U64, Value::U64(n)) => *n,
                (ValueType::I64, Value::I64(n)) => *n as u64,
                _ => return Err(Diagnostic::new(self.line, "The result type of the interface response does not match the declaration")),
            };
        }
        frame.words = words;
        Ok(self.pc + 1)
    }
}
