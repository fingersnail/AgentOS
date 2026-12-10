mod shared;
pub(crate) use shared::PendingWords;
use crate::{
    Condition, Gpr, MemoryOp, MemorySite, NativeFrame, NativeStop, Offset, Op, VectorOp,
    VerifiedFragment, WordOp, Xmm,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use iface_stream::{ExecuteError, NativeExecutor, View};
use crate::ir::EffectiveAddress;

use core::sync::atomic::{AtomicU8, Ordering};

#[cfg(target_os = "none")]
pub(crate) use agent_base::native::with_interpreter_checkpoint;

#[cfg(all(test, not(target_os = "none")))]
std::thread_local! {
    pub(crate) static HOST_CHECKPOINT: AtomicU8 = const { AtomicU8::new(0) };
}

#[cfg(not(target_os = "none"))]
pub(crate) fn with_interpreter_checkpoint<R>(run: impl FnOnce(&AtomicU8) -> R) -> Result<R, ExecuteError> {
    #[cfg(test)]
    return Ok(HOST_CHECKPOINT.with(run));
    #[cfg(not(test))]
    Ok(run(&AtomicU8::new(0)))
}

/// The verifier, binding snapshots, pin admission and continuation handling are
/// shared with native execution. Only the instruction implementation changes.
pub(crate) struct Interpreter {
    proof: Arc<VerifiedFragment>,
    ops: Box<[Decoded]>,
}

// Each verified PC keeps its own entry, including the interior of a fused
// sequence. Continuations and jumps therefore use the original ISA addresses.
#[derive(Clone, Copy)]
enum Decoded {
    Immediate(Gpr, u64),
    Word(WordOp, Gpr, WordValue),
    Lea(Gpr, EffectiveAddress),
    CompareBranch(Gpr, Gpr, Condition, u32),
    SetCompareBranch(Gpr, u64, Gpr, Gpr, Condition, u32),
    Vector(VectorOp, Xmm, Xmm),
    Memory(MemoryOp, usize),
    Jump(Option<Condition>, u32),
    Exit,
    CallEdge,
    Return,
    Interface,
}

#[derive(Clone, Copy)]
enum WordValue {
    Register(Gpr),
    Immediate(u64),
}

impl Interpreter {
    pub(crate) fn new(proof: Arc<VerifiedFragment>) -> Self {
        let source = proof.instructions();
        let mut ops = Vec::with_capacity(source.len());
        for (pc, ins) in source.iter().enumerate() {
            let jump = |at| match source.get(at).map(|i: &crate::Instruction| &i.op) {
                Some(Op::Jump {
                    condition: Some(c),
                    target,
                }) => Some((*c, *target)),
                _ => None,
            };
            let op = match ins.op {
                Op::Immediate(r, n) => match (source.get(pc + 1).map(|i| &i.op), jump(pc + 2)) {
                    (Some(Op::Word(WordOp::Compare, a, b)), Some((c, target))) => {
                        Decoded::SetCompareBranch(r, n, *a, *b, c, target)
                    }
                    _ => Decoded::Immediate(r, n),
                },
                Op::Word(WordOp::Compare, a, b) if jump(pc + 1).is_some() => {
                    let (c, target) = jump(pc + 1).unwrap();
                    Decoded::CompareBranch(a, b, c, target)
                }
                Op::Word(op, d, s) => Decoded::Word(op, d, WordValue::Register(s)),
                Op::WordImmediate(op, d, n) => Decoded::Word(op, d, WordValue::Immediate(n)),
                Op::Lea(d, address) => Decoded::Lea(d, address),
                Op::Vector(op, d, s) => Decoded::Vector(op, d, s),
                Op::Memory { op, site } => Decoded::Memory(op, site),
                Op::Jump { condition, target } => Decoded::Jump(condition, target),
                Op::Exit(_) => Decoded::Exit,
                Op::CallEdge { .. } => Decoded::CallEdge,
                Op::Return => Decoded::Return,
                Op::Call { .. } => Decoded::Interface,
            };
            ops.push(op);
        }
        Self {
            proof,
            ops: ops.into_boxed_slice(),
        }
    }
}

fn branch(condition: Condition, (a, b): (u64, u64)) -> bool {
    match condition {
        Condition::Equal => a == b,
        Condition::NotEqual => a != b,
        Condition::Below => a < b,
        Condition::AboveEqual => a >= b,
        Condition::Less => (a as i64) < b as i64,
        Condition::GreaterEqual => (a as i64) >= b as i64,
    }
}

fn lane(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("64-bit lane"))
}

fn vector(op: VectorOp, dst: &mut [u8; 16], src: [u8; 16]) {
    match op {
        VectorOp::Move => *dst = src,
        VectorOp::Xor => {
            for (a, b) in dst.iter_mut().zip(src) {
                *a ^= b;
            }
        }
        VectorOp::AddLanes => {
            for (a, b) in dst.chunks_exact_mut(8).zip(src.chunks_exact(8)) {
                a.copy_from_slice(&lane(a).wrapping_add(lane(b)).to_le_bytes());
            }
        }
        VectorOp::AddScalar | VectorOp::SubScalar | VectorOp::MulScalar | VectorOp::DivScalar => {
            let (a, b) = (
                f64::from_bits(lane(&dst[..8])),
                f64::from_bits(lane(&src[..8])),
            );
            let result = match op {
                VectorOp::AddScalar => a + b,
                VectorOp::SubScalar => a - b,
                VectorOp::MulScalar => a * b,
                VectorOp::DivScalar => a / b,
                _ => unreachable!(),
            };
            dst[..8].copy_from_slice(&result.to_bits().to_le_bytes());
        }
    }
}

fn memory(
    op: MemoryOp,
    site: &MemorySite,
    view: View,
    f: &mut NativeFrame,
    buffers: &mut [&mut [u8]],
) -> Result<Option<NativeStop>, ExecuteError> {
    let pc = site.pc;
    let (index, base, len) = match view {
        View::Open => return Ok(Some(NativeStop::OpenRegion(pc))),
        View::Bounds => return Ok(Some(NativeStop::Bounds(pc))),
        View::Region {
            buffer,
            offset,
            length,
        } => (buffer, offset, length),
    };
    let data = buffers.get_mut(index).ok_or(ExecuteError::InvalidView)?;
    let end = base.checked_add(len).ok_or(ExecuteError::InvalidView)?;
    let region = data.get_mut(base..end).ok_or(ExecuteError::InvalidView)?;
    let offset = match site.offset {
        Offset::Constant(_) => 0, // Constant views already point at the verified subrange.
        Offset::Register(r) => f.words[r.index()],
    };
    let bytes = usize::try_from(offset)
        .ok()
        .and_then(|start| region.get_mut(start..))
        .and_then(|tail| tail.get_mut(..usize::from(site.width)));
    let Some(bytes) = bytes else {
        return Ok(Some(NativeStop::Bounds(pc)));
    };
    if op.atomic() && bytes.as_ptr().addr() & 7 != 0 {
        return Ok(Some(NativeStop::Unaligned(pc)));
    }
    let wrote = update_bytes(op, f, bytes);
    Ok(wrote.then_some(NativeStop::Written(pc)))
}

fn update_bytes(op: MemoryOp, f: &mut NativeFrame, bytes: &mut [u8]) -> bool {
    match op {
        MemoryOp::LoadByte(r) => f.words[r.index()] = u64::from(bytes[0]),
        MemoryOp::StoreByte(r) => bytes[0] = f.words[r.index()] as u8,
        MemoryOp::Load(r) => f.words[r.index()] = lane(bytes),
        MemoryOp::Store(r) => bytes.copy_from_slice(&f.words[r.index()].to_le_bytes()),
        MemoryOp::LoadScalar(x) => {
            f.vectors[x.index()] = [0; 16];
            f.vectors[x.index()][..8].copy_from_slice(bytes);
        }
        MemoryOp::StoreScalar(x) => bytes.copy_from_slice(&f.vectors[x.index()][..8]),
        MemoryOp::LoadVector(x) => f.vectors[x.index()].copy_from_slice(bytes),
        MemoryOp::StoreVector(x) => bytes.copy_from_slice(&f.vectors[x.index()]),
        MemoryOp::AtomicAdd(r) | MemoryOp::AtomicSwap(r) => {
            // The object service holds an exclusive lease for the full read/modify/write.
            let old = lane(bytes);
            let value = f.words[r.index()];
            let next = if matches!(op, MemoryOp::AtomicAdd(_)) {
                old.wrapping_add(value)
            } else {
                value
            };
            bytes.copy_from_slice(&next.to_le_bytes());
            f.words[r.index()] = old;
        }
        MemoryOp::AtomicCompareExchange { expected, replacement } => {
            let old = lane(bytes);
            if old == f.words[expected.index()] {
                bytes.copy_from_slice(&f.words[replacement.index()].to_le_bytes());
            } else {
                f.words[expected.index()] = old;
                return false;
            }
            f.words[expected.index()] = old;
        }
    }
    op.writes()
}

impl NativeExecutor for Interpreter {
    type Frame = NativeFrame;
    type Stop = NativeStop;

    fn supports_atomic_words(&self) -> bool {
        self.proof.memory().iter().all(|s| s.atomic)
    }

    fn enter_atomic_words(
        &self, pc: u32, frame: &mut NativeFrame,
        buffers: &[&[core::sync::atomic::AtomicU64]], views: &[View],
    ) -> Result<NativeStop, ExecuteError> {
        if !self.supports_atomic_words() {
            return Err(ExecuteError::InvalidView);
        }
        self.execute(pc, frame, views, None, |op, site, view, frame| {
            use core::sync::atomic::Ordering::SeqCst;
            let (buffer, base, length) = match view {
                View::Open => return Ok(Some(NativeStop::OpenRegion(site.pc))),
                View::Bounds => return Ok(Some(NativeStop::Bounds(site.pc))),
                View::Region { buffer, offset, length } => (buffer, offset, length),
            };
            let words = *buffers.get(buffer).ok_or(ExecuteError::InvalidView)?;
            if base.checked_add(length).is_none_or(|end| end > core::mem::size_of_val(words)) {
                return Err(ExecuteError::InvalidView);
            }
            let offset = match site.offset {
                Offset::Constant(_) => 0,
                Offset::Register(r) => frame.words[r.index()] as usize,
            };
            if offset.checked_add(8).is_none_or(|end| end > length) {
                return Ok(Some(NativeStop::Bounds(site.pc)));
            }
            let start = base + offset;
            if !start.is_multiple_of(8) {
                return Ok(Some(NativeStop::Unaligned(site.pc)));
            }
            let word = &words[start / 8];
            let wrote = match op {
                MemoryOp::AtomicAdd(r) => {
                    frame.words[r.index()] = word.fetch_add(frame.words[r.index()], SeqCst);
                    true
                }
                MemoryOp::AtomicSwap(r) => {
                    frame.words[r.index()] = word.swap(frame.words[r.index()], SeqCst);
                    true
                }
                MemoryOp::AtomicCompareExchange { expected, replacement } => {
                    let old = word.compare_exchange(
                        frame.words[expected.index()], frame.words[replacement.index()], SeqCst, SeqCst,
                    );
                    frame.words[expected.index()] = *old.as_ref().unwrap_or_else(|old| old);
                    old.is_ok()
                }
                _ => return Err(ExecuteError::InvalidView),
            };
            Ok(wrote.then_some(NativeStop::Written(site.pc)))
        })
    }

    fn enter(
        &self, pc: u32, f: &mut NativeFrame,
        buffers: &mut [&mut [u8]], views: &[View],
    ) -> Result<NativeStop, ExecuteError> {
        self.execute(pc, f, views, None, |op, site, view, frame| memory(op, site, view, frame, buffers))
    }
}

impl Interpreter {
    fn execute(
        &self, mut pc: u32, f: &mut NativeFrame, views: &[View], checkpoint: Option<&AtomicU8>,
        mut access: impl FnMut(MemoryOp, &MemorySite, View, &mut NativeFrame) -> Result<Option<NativeStop>, ExecuteError>,
    ) -> Result<NativeStop, ExecuteError> {
        let mut comparison = (0, 0);
        let mut address_saved = pc & crate::native::ADDRESS_ENTRY != 0;
        pc &= !crate::native::ADDRESS_ENTRY;
        let mut instructions = 0u64;
        let after_store = pc
            .checked_sub(1)
            .and_then(|prev| self.ops.get(prev as usize))
            .is_some_and(|ins| matches!(ins, Decoded::Memory(op, _) if op.writes()));
        loop {
            let op = *self
                .ops
                .get(pc as usize)
                .ok_or(ExecuteError::InvalidEntry)?;
            instructions += 1;
            let jump = match op {
                Decoded::SetCompareBranch(r, n, a, b, c, target) => {
                    f.words[r.index()] = n;
                    comparison = (f.words[a.index()], f.words[b.index()]);
                    pc += 2;
                    instructions += 2;
                    Some((branch(c, comparison), target))
                }
                Decoded::CompareBranch(a, b, c, target) => {
                    comparison = (f.words[a.index()], f.words[b.index()]);
                    pc += 1;
                    instructions += 1;
                    Some((branch(c, comparison), target))
                }
                Decoded::Jump(condition, target) => {
                    Some((condition.is_none_or(|c| branch(c, comparison)), target))
                }
                _ => None,
            };
            if let Some((taken, target)) = jump {
                if taken {
                    // The standalone reference executor also runs on hosts without a
                    // scheduler. Mixed entries borrow the native scheduling flag.
                    if target <= pc && checkpoint.map_or(after_store || instructions >= 8192, |flag| {
                        cfg!(all(target_os = "none", feature = "force-checkpoints"))
                            || flag.load(Ordering::Acquire) != 0
                    }) {
                        return Ok(NativeStop::Yield(target));
                    }
                    pc = target;
                } else {
                    pc += 1;
                }
                continue;
            }
            match op {
                Decoded::Immediate(r, n) => f.words[r.index()] = n,
                Decoded::Word(op, d, s) => {
                    let a = f.words[d.index()];
                    let b = match s {
                        WordValue::Register(r) => f.words[r.index()],
                        WordValue::Immediate(n) => n,
                    };
                    f.words[d.index()] = match op {
                        WordOp::Move => b,
                        WordOp::Add => a.wrapping_add(b),
                        WordOp::Sub => a.wrapping_sub(b),
                        WordOp::Mul => a.wrapping_mul(b),
                        WordOp::And => a & b,
                        WordOp::Or => a | b,
                        WordOp::Xor => a ^ b,
                        WordOp::ShiftLeft => a.wrapping_shl(b as u32),
                        WordOp::ShiftRight => a.wrapping_shr(b as u32),
                        WordOp::ShiftArithmetic => (a as i64).wrapping_shr(b as u32) as u64,
                        WordOp::Test => {
                            comparison = (a & b, 0);
                            a
                        }
                        WordOp::Div => match a.checked_div(b) {
                            Some(n) => n,
                            None => return Ok(NativeStop::DivideByZero(pc)),
                        },
                        WordOp::Compare => {
                            comparison = (a, b);
                            a
                        }
                    };
                }
                Decoded::Lea(d, address) => {
                    let index = address.index.map_or(0, |(r, scale)| {
                        f.words[r.index()].wrapping_mul(u64::from(scale))
                    });
                    f.words[d.index()] = f.words[address.base.index()].wrapping_add(index)
                        .wrapping_add_signed(i64::from(address.displacement));
                }
                Decoded::Vector(op, d, s) => {
                    let src = f.vectors[s.index()];
                    vector(op, &mut f.vectors[d.index()], src);
                }
                Decoded::Memory(op, site) => {
                    let memory_site = &self.proof.memory()[site];
                    if op.exchanges_offset(memory_site.offset)
                        && !core::mem::take(&mut address_saved)
                    {
                        return Ok(NativeStop::WriteAddress(pc));
                    }
                    let view = *views.get(site).ok_or(ExecuteError::InvalidView)?;
                    if let Some(stop) = access(op, memory_site, view, f)? {
                        return Ok(stop);
                    }
                }
                Decoded::Jump(..) | Decoded::CompareBranch(..) | Decoded::SetCompareBranch(..) => {
                    unreachable!()
                }
                Decoded::Exit => return Ok(NativeStop::ExitAt(pc)),
                Decoded::CallEdge => return Ok(NativeStop::CallEdge(pc)),
                Decoded::Return => return Ok(NativeStop::Return(pc)),
                Decoded::Interface => return Ok(NativeStop::Interface(pc)),
            }
            pc += 1;
        }
    }
}
