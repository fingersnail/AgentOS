//! Value numbering for synchronous reductions. Nothing survives a region.
//! Store only immutable results, keyed by exact, bounded argument snapshots.
//! An offset into the moving heap is never a key or a result.
use super::*;

impl Code {
    pub(super) fn can_reduce(&self, program: &Program) -> bool {
        use Op::*;
        !self.defaults.is_empty()
            && self.ops.iter().any(|op| matches!(op, Op::Next(..)))
            && self.ops.iter().all(|op| match *op {
                // No mutable closure, identity test, I/O, callbacks or nested dispatch.
                Global(..)
                | Root(..)
                | Save(..)
                | Close(..)
                | PutField(..)
                | Binary(_, Math::Is | Math::IsNot, ..) => false,
                Invoke(_, Call::Library(Native::Abs | Native::Len | Native::Range), ..) => true,
                Invoke(_, Call::Method(sym), ..) => program.symbols[sym as usize] == "join",
                Invoke(..) => false,
                // Stores, method receivers and formatting have additional runtime guards.
                Literal(..)
                | Copy(..)
                | Build(..)
                | Pair(..)
                | Append(..)
                | Unpack(..)
                | Field(..)
                | Get(..)
                | Put(..)
                | Inside(..)
                | Slice(..)
                | Neg(..)
                | Not(..)
                | Binary(..)
                | Iterate(..)
                | Jump(..)
                | Branch(..)
                | Op::Next(..)
                | Op::Return(..)
                | Format(..) => true,
            })
    }
}

fn scalar(x: W) -> bool {
    x.is_int() || matches!(x, TRUE | FALSE | NIL) || x.kind() == TEXT
}

const WORDS: usize = 32;
type Key = [W; WORDS];
#[derive(Default)]
pub(super) struct Reductions {
    slots: Vec<(Key, W)>,
}
impl Reductions {
    pub fn used(&self) -> usize {
        self.slots.capacity() * core::mem::size_of::<(Key, W)>()
    }
    pub fn lookup(&self, k: &Key) -> Option<W> {
        let (old, v) = self.slots.get(Self::index(k))?;
        (old == k && *v != UNSET).then_some(*v)
    }
    const SLOTS: usize = 4096;
    fn index(k: &Key) -> usize {
        let h = k
            .iter()
            .take_while(|x| **x != UNSET)
            .fold(2166136261u32, |h, x| (h ^ x.0).wrapping_mul(16777619));
        (h ^ (h >> 16)) as usize % Self::SLOTS
    }
}

impl Store {
    pub(super) fn reduction_key(&self, id: usize, args: &[W]) -> Option<Key> {
        let mut key = [UNSET; WORDS];
        key[0] = W(id as u32);
        let mut at = 1;
        let mut emit = |v| {
            *key.get_mut(at)? = v;
            at += 1;
            Some(())
        };
        for (i, &a) in args.iter().enumerate() {
            // Preserve instance equality: two distinct records compare unequal
            // even with identical fields. Leave repeated record aliases alone.
            let fields = if a.kind() == RECORD {
                if args[..i].contains(&a) {
                    return None;
                }
                emit(W::tagged(RECORD, self.len(a)))?;
                self.items(a)
            } else {
                core::slice::from_ref(&a)
            };
            for &v in fields {
                if scalar(v) {
                    emit(v)?;
                } else if matches!(v.kind(), LIST | TUPLE) {
                    emit(W::tagged(v.kind(), self.len(v)))?;
                    for &item in self.items(v) {
                        if !scalar(item) {
                            return None;
                        }
                        emit(item)?;
                    }
                } else {
                    return None;
                }
            }
        }
        Some(key)
    }
    pub(super) fn remember(&mut self, key: Key, value: W) {
        if !scalar(value) {
            return;
        }
        // Reserve only once a reduction has actually returned a scalar.
        if self.reductions.slots.is_empty() {
            let cost = Reductions::SLOTS * core::mem::size_of::<(Key, W)>();
            if self.room().saturating_sub(self.mem.len()) < cost / 4 {
                return;
            }
            if self
                .reductions
                .slots
                .try_reserve_exact(Reductions::SLOTS)
                .is_err()
            {
                return;
            }
            self.reductions
                .slots
                .resize(Reductions::SLOTS, ([UNSET; WORDS], UNSET));
        }
        self.reductions.slots[Reductions::index(&key)] = (key, value);
    }
}
