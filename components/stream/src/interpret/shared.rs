//! Ordinary stores in a fragment containing atomics are private across a yield.
//! An atomic operation observes preceding private bytes in its own word. A
//! successful RMW makes those bytes and its result visible in one operation.
use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::Ordering::SeqCst;
use iface_environment::WrittenPages;
use iface_object::{AtomicOperand, PAGE_SIZE};

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct Bytes {
    mask: u64,
    value: u64,
}

impl Bytes {
    fn merge(self, word: u64) -> u64 {
        word & !self.mask | self.value
    }

    fn set(&mut self, offset: usize, value: u8) {
        let shift = (offset % 8) * 8;
        let mask = 0xff << shift;
        self.mask |= mask;
        self.value = (self.value & !mask) | (u64::from(value) << shift);
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PendingWords(BTreeMap<(usize, usize), Bytes>);

impl PendingWords {
    pub(crate) fn finish(&mut self, operands: &[AtomicOperand<'_>], written: &mut [WrittenPages]) {
        for ((buffer, index), bytes) in core::mem::take(&mut self.0) {
            let word = &operands[buffer].writable().expect("verified store operand")[index];
            let _ = word.fetch_update(SeqCst, SeqCst, |old| Some(bytes.merge(old)));
            written[buffer].insert(index / (PAGE_SIZE / 8));
        }
    }
}

impl Interpreter {
    /// Mixed fragments use safe word loads and byte masks for unaligned and
    /// vector accesses. They never hand ordinary native instructions live words.
    pub(crate) fn enter_mixed(
        &self,
        pc: u32,
        frame: &mut NativeFrame,
        operands: &[AtomicOperand<'_>],
        views: &[View],
        pending: &mut PendingWords,
        flag: &AtomicU8,
    ) -> Result<NativeStop, ExecuteError> {
        self.execute(pc, frame, views, Some(flag), |op, site, view, frame| {
            let (buffer, base, length) = match view {
                View::Open => return Ok(Some(NativeStop::OpenRegion(site.pc))),
                View::Bounds => return Ok(Some(NativeStop::Bounds(site.pc))),
                View::Region {
                    buffer,
                    offset,
                    length,
                } => (buffer, offset, length),
            };
            let offset = match site.offset {
                Offset::Constant(_) => 0,
                Offset::Register(r) => frame.words[r.index()] as usize,
            };
            let width = usize::from(site.width);
            if offset.checked_add(width).is_none_or(|end| end > length) {
                return Ok(Some(NativeStop::Bounds(site.pc)));
            }
            let start = base.checked_add(offset).ok_or(ExecuteError::InvalidView)?;
            let operand = *operands.get(buffer).ok_or(ExecuteError::InvalidView)?;
            if op.atomic() {
                if !start.is_multiple_of(8) {
                    return Ok(Some(NativeStop::Unaligned(site.pc)));
                }
                let index = start / 8;
                let word = operand
                    .writable()
                    .and_then(|w| w.get(index))
                    .ok_or(ExecuteError::InvalidView)?;
                let mask = pending.0.get(&(buffer, index)).copied().unwrap_or_default();
                let mut previous = word.load(SeqCst);
                loop {
                    let mut value = mask.merge(previous).to_le_bytes();
                    let mut next = *frame;
                    if !update_bytes(op, &mut next, &mut value) {
                        *frame = next;
                        return Ok(None);
                    }
                    match word.compare_exchange(previous, u64::from_le_bytes(value), SeqCst, SeqCst)
                    {
                        Ok(_) => {
                            pending.0.remove(&(buffer, index));
                            *frame = next;
                            return Ok(Some(NativeStop::Written(site.pc)));
                        }
                        Err(now) => previous = now,
                    }
                }
            }
            let mut scratch = [0; 16];
            let bytes = &mut scratch[..width];
            if !op.writes() {
                // Load each intersecting word once, so an aligned word read
                // cannot tear across a concurrent atomic exchange.
                let mut n = 0;
                while n < width {
                    let pos = start + n;
                    let key = (buffer, pos / 8);
                    let value = operand.load(key.1).ok_or(ExecuteError::InvalidView)?;
                    let value = pending
                        .0
                        .get(&key)
                        .copied()
                        .unwrap_or_default()
                        .merge(value)
                        .to_le_bytes();
                    let within = pos % 8;
                    let len = (width - n).min(8 - within);
                    bytes[n..n + len].copy_from_slice(&value[within..within + len]);
                    n += len;
                }
            } else if operand.writable().is_none() {
                return Err(ExecuteError::InvalidView);
            }
            if update_bytes(op, frame, bytes) {
                for (i, &byte) in bytes.iter().enumerate() {
                    let pos = start + i;
                    pending
                        .0
                        .entry((buffer, pos / 8))
                        .or_default()
                        .set(pos, byte);
                }
            }
            Ok(None)
        })
    }
}
