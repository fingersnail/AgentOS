//! Value dependencies for pure functions over short, immutable text rows.
//! No code or input identities, heap offsets or mutable results are cached.
use super::reuse::scalar;
use super::*;

#[derive(Default)]
struct Uses {
    writes: usize,
    reads: Vec<usize>,
}
impl Uses {
    fn single(&self) -> Option<usize> {
        if let [i] = self.reads[..]
            && self.writes == 1
        {
            Some(i)
        } else {
            None
        }
    }
}

// One conservative use graph, including implicit register ranges. A register
// used twice in one instruction is deliberately not a single-use temporary.
impl Code {
    fn uses(&self) -> Vec<Uses> {
        use Op::*;
        let mut regs: Vec<_> = (0..self.size).map(|_| Uses::default()).collect();
        for (pc, &op) in self.ops.iter().enumerate() {
            let mut read = |r: Reg| {
                if r != Reg::MAX {
                    regs[r as usize].reads.push(pc)
                }
            };
            let dst = match op {
                Global(d, _) | Literal(d, _) | Root(d, _) => d,
                Copy(d, a)
                | Field(d, a, _)
                | Slice(d, a)
                | Neg(d, a)
                | Not(d, a)
                | Iterate(d, a)
                | Format(d, a, _)
                | New(d, _, a) => {
                    read(a);
                    d
                }
                Pair(d, a, b) | Get(d, a, b) | Binary(d, _, a, b) | Method1(d, _, a, b, _) => {
                    read(a);
                    read(b);
                    d
                }
                Inside(d, a, b, c) => {
                    read(a);
                    read(b);
                    read(c);
                    d
                }
                Build(d, _, a, n) | Invoke(d, _, a, n) => {
                    for r in a..a + n {
                        read(r)
                    }
                    d
                }
                Op::Next(a, i, j, d, ..) => {
                    read(a);
                    read(i);
                    regs[i as usize].writes += 1;
                    if j != Reg::MAX {
                        regs[j as usize].writes += 1
                    }
                    d
                }
                Unpack(d, a, n) => {
                    read(a);
                    for j in d..d + n {
                        regs[j as usize].writes += 1
                    }
                    continue;
                }
                Put(a, b, c) => {
                    read(a);
                    read(b);
                    read(c);
                    continue;
                }
                PutField(a, _, b) | Append(a, b) | BranchHas(a, b, ..) => {
                    read(a);
                    read(b);
                    continue;
                }
                Branch(a, ..) | BranchNil(a, ..) | Save(_, a) | Op::Return(a) | Close(a) => {
                    read(a);
                    continue;
                }
                Jump(_) => continue,
                CopyRows(..) | Detach(..) | CellRead(..) | CompareCell(..) => unreachable!(),
            };
            regs[dst as usize].writes += 1;
        }
        regs
    }
}

pub(super) struct Plan {
    source: Reg,
    globals: Vec<u16>,
    kind: Kind,
}
enum Kind {
    // Each observed cell only contributes its equality with this operand.
    Compare(Reg),
    // Only indexed observations are reusable. Iteration exposes whole rows.
    Copy { local: Reg, iters: Vec<Reg> },
}
impl Plan {
    pub fn iterates(&self, r: Reg) -> bool {
        matches!(&self.kind,Kind::Copy{local,..} if *local==r)
    }
    pub fn rows_iter(&self, r: Reg) -> bool {
        matches!(&self.kind,Kind::Copy{iters,..} if iters.contains(&r))
    }
}
impl Code {
    pub(super) fn plan_rows(&mut self, p: &Program, copy: Option<(usize, Reg, u32)>) {
        use Op::*;
        if self.defaults.is_empty()
            || self.ops.len() > 1024
            // A thawed set is replayed from its dense insertion sequence.
            // Pre-sized or constant-folded tables also depend on slot history.
            || self.ops.iter().any(|op| matches!(op, Op::Build(_,FOLDED,..)|Op::Invoke(_,Call::Library(Native::Set),_,1)))
            || !self.ops.iter().any(|op| matches!(op, Op::Next(..)))
        {
            return;
        }
        let mut targets = vec![false; self.ops.len() + 1];
        let mut globals = Vec::new();
        for &op in &self.ops {
            match op {
                Jump(to)
                | Branch(_, _, to)
                | BranchNil(_, _, to)
                | BranchHas(_, _, _, to)
                | Op::Next(_, _, _, _, _, to) => {
                    targets[to as usize] = true;
                }
                Global(_, j) => {
                    if !globals.contains(&j) {
                        globals.push(j)
                    }
                }
                Root(..)
                | Save(..)
                | PutField(..)
                | Close(..)
                | New(..)
                | Field(..)
                | Format(..)
                | Binary(_, Math::Is | Math::IsNot, ..) => return,
                Invoke(
                    _,
                    Call::Library(
                        Native::List | Native::Set | Native::Len | Native::Range | Native::Tuple,
                    ),
                    ..,
                ) => (),
                Invoke(_, Call::Method(j), ..)
                    if matches!(p.symbols[j as usize].as_str(), "pop" | "join") =>
                {
                    ()
                }
                Method1(_, j, ..) if matches!(p.symbols[j as usize].as_str(), "append" | "add") => {
                    ()
                }
                Invoke(..) | Method1(..) => return,
                _ => (),
            }
        }
        let uses = self.uses();
        for r in 0..self.defaults.len() as Reg {
            if uses[r as usize].writes != 0 || uses[r as usize].reads.is_empty() {
                continue;
            }
            if let Some((kind, changes)) = self.row_uses(&uses, &targets, r, copy) {
                for (i, op) in changes {
                    self.ops[i] = op
                }
                self.projection = Some(Plan {
                    source: r,
                    globals,
                    kind,
                });
                return;
            }
        }
    }

    fn row_uses(
        &self,
        uses: &[Uses],
        targets: &[bool],
        src: Reg,
        copy: Option<(usize, Reg, u32)>,
    ) -> Option<(Kind, Vec<(usize, Op)>)> {
        use Op::*;
        let mut changes = Vec::new();
        let mut iters = Vec::new();
        let mut needle = None;
        let reg = |r: Reg| &uses[r as usize];
        let local = if let Some((start, input, end)) = copy
            && input == src
        {
            let [iter] = reg(src).reads[..] else {
                return None;
            };
            if !(start..end as usize).contains(&iter)
                || !matches!(self.ops[iter],Iterate(_,s) if s==src)
            {
                return None;
            }
            let Build(d, LIST, _, 0) = self.ops[start] else {
                return None;
            };
            let Copy(out, s) = *self.ops.get(end as usize)? else {
                return None;
            };
            // Chained assignment can publish the comprehension result to
            // several locals. Both the producer and its binding must be
            // private, including on paths not taken during the first call.
            if d != s
                || reg(out).writes != 1
                || (out as usize) < self.defaults.len()
                || reg(d).reads.iter().any(|&pc| {
                    pc != end as usize
                        && !(pc < end as usize
                            && matches!(self.ops[pc],Append(target,_) if target==d))
                })
            {
                return None;
            }
            changes.push((start, CopyRows(d, src, end)));
            out
        } else {
            src
        };
        for &pc in &reg(local).reads {
            if let Iterate(iter, _) = self.ops[pc]
                && local != src
            {
                iters.push(iter);
                continue;
            }
            let Get(row, x, i) = self.ops[pc] else {
                return None;
            };
            if x != local || (row as usize) < self.defaults.len() {
                return None;
            }
            let use_pc = reg(row).single()?;
            // No effect, jump or rebinding may intervene between subscripts.
            if use_pc <= pc
                || targets[pc + 1..=use_pc].contains(&true)
                || !self.ops[pc + 1..use_pc]
                    .iter()
                    .all(|x| matches!(x,Get(d,..) if *d!=i))
            {
                return None;
            }
            match self.ops[use_pc] {
                Put(dst, ..) if dst == row && src != local => {
                    changes.push((pc, Detach(row, local, i)))
                }
                Get(cell, recv, col) if recv == row => {
                    if src != local {
                        changes.push((use_pc, CellRead(cell, row, col, i)));
                    }
                    // An adjacent equality test with a single use observes only
                    // its truth value. No other edge may enter that comparison.
                    if let Some(test) = reg(cell).single()
                        && test == use_pc + 1
                        && !targets[test]
                        && (cell as usize) >= self.defaults.len()
                        && let Binary(d, op @ (Math::Eq | Math::Ne), a, b) = self.ops[test]
                        && a == cell
                        && reg(b).writes == 0
                        && ((b as usize) < self.defaults.len()
                            || self.template[b as usize].kind() == TEXT)
                    {
                        if (b as usize) < self.defaults.len() {
                            needle = Some(b);
                        } else {
                            needle.get_or_insert(b);
                        }
                        changes.push((test, CompareCell(d, op, cell, b)));
                    } else if src == local {
                        // A scan needs the proof for every read. An edited
                        // copy can keep an exact CellRead dependency instead.
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let kind = if local == src {
            Kind::Compare(needle?)
        } else {
            Kind::Copy { local, iters }
        };
        Some((kind, changes))
    }
}

const WORDS: usize = 32;
const WAYS: usize = 4;
const BUCKETS: usize = 2048;
type Key = [W; WORDS];
#[derive(Clone, Copy, Default)]
struct Guard {
    row: u8,
    column: u8,
    byte: u8,
    unequal: bool,
}
pub(super) struct Probe {
    key: Key,
    bucket: usize,
    source: W,
    needle: W,
    guards: [Guard; 6],
    count: usize,
}

fn snapshot(heap: &Store, x: W, key: &mut Key, at: &mut usize, depth: usize) -> Option<()> {
    let slot = key.get_mut(*at)?;
    *at += 1;
    if scalar(x) {
        *slot = x;
    } else if depth < 3 && matches!(x.kind(), LIST | TUPLE) {
        *slot = W::tagged(x.kind(), heap.len(x));
        for &v in heap.items(x) {
            snapshot(heap, v, key, at, depth + 1)?
        }
    } else {
        return None;
    }
    Some(())
}

impl Store {
    // Compare plans key on character membership. Different tests on a
    // path invalidate it before publication. Copy plans record the exact
    // source cells read, even for coordinates subsequently overwritten.
    // Shape is always part of the key, including lengths of empty rows. Packed
    // offsets are used only for bounded ASCII inputs. All other arguments
    // take the original bytecode path, including conversion failures.
    pub(super) fn probe(&self, id: usize, code: &Code, regs: &[W]) -> Option<Probe> {
        let plan = code.projection.as_ref()?;
        let source = regs[plan.source as usize];
        if !matches!(source.kind(), TUPLE | LIST) || self.len(source) > 8 {
            return None;
        }
        let needle = match plan.kind {
            Kind::Compare(r) => {
                // Only parameters have been bound. A literal operand
                // is available in the template even on a cache hit.
                let n = if (r as usize) < code.defaults.len() {
                    regs[r as usize]
                } else {
                    code.template[r as usize]
                };
                if n.kind() != TEXT || n.at() >= 128 {
                    return None;
                }
                n
            }
            Kind::Copy { .. } => UNSET,
        };
        let mut shape = 0u32;
        let mut bits = 0u64;
        for (i, &v) in self.items(source).iter().enumerate() {
            if v.kind() != TEXT {
                return None;
            }
            let s = self.strings.bytes(v);
            if s.len() > 8 || !s.is_ascii() {
                return None;
            }
            shape |= (s.len() as u32) << (i * 4);
            if needle != UNSET {
                for (j, &c) in s.iter().enumerate() {
                    bits |= u64::from(c as usize == needle.at()) << (i * 8 + j);
                }
            }
        }
        let mut key = [UNSET; WORDS];
        key[0] = W(id as u32);
        key[1] = W::tagged(source.kind(), self.len(source));
        key[2] = W(shape);
        key[3] = W(bits as u32);
        key[4] = W((bits >> 32) as u32);
        let mut at = 5;
        for (i, &a) in regs[..code.defaults.len()].iter().enumerate() {
            if i != plan.source as usize {
                snapshot(self, a, &mut key, &mut at, 0)?
            }
        }
        for &j in &plan.globals {
            snapshot(self, self.globals[j as usize], &mut key, &mut at, 0)?
        }
        let h = key[..at]
            .iter()
            .fold(2166136261u32, |h, x| (h ^ x.0).wrapping_mul(16777619));
        let bucket = ((h ^ (h >> 16)) as usize % BUCKETS) * WAYS;
        Some(Probe {
            source,
            needle,
            key,
            bucket,
            guards: Default::default(),
            count: 0,
        })
    }
}

impl Probe {
    // This handle lives only within a non-root call, where the collector
    // cannot move its input. Entries persist only coordinates and bytes.
    pub fn observe(&mut self, heap: &Store, i: W, j: W) -> bool {
        if self.count == self.guards.len() {
            return false;
        }
        let (Ok(r), Ok(c)) = (i.int(), j.int()) else {
            return false;
        };
        let (r, c) = (r as usize, c as usize);
        let Some(&s) = heap.items(self.source).get(r) else {
            return false;
        };
        let Some(&byte) = heap.strings.bytes(s).get(c) else {
            return false;
        };
        self.guards[self.count] = Guard {
            row: r as u8,
            column: c as u8,
            byte,
            unequal: false,
        };
        self.count += 1;
        true
    }

    pub fn compare(&mut self, value: W, other: W) -> bool {
        if self.needle != UNSET {
            return self.needle == other;
        }
        // The copy plan recorded this read just before CompareCell.
        // Keep the exact dependency for overwritten cells and non-ASCII tests.
        let Some(g) = self.guards[..self.count].last_mut() else {
            return false;
        };
        if value == W::tagged(TEXT, g.byte as usize)
            && other.kind() == TEXT
            && other.at() < 128
            && value != other
        {
            g.byte = other.at() as u8;
            g.unequal = true;
        }
        true
    }
}

struct Entry {
    key: Key,
    guards: [Guard; 6],
    count: usize,
    value: Key,
}
#[derive(Default)]
pub(super) struct Memo {
    slots: Vec<u16>,
    entries: Vec<Entry>,
    hand: usize,
}
impl Memo {
    pub fn used(&self) -> usize {
        2 * self.slots.capacity() + self.entries.capacity() * core::mem::size_of::<Entry>()
    }
}

// Only trees of new containers are eligible. Reject shared descendants,
// cycles and references to the caller instead of losing alias information.
// Encode count and kind, never heap pointers. Scratch space also bounds
// both reconstruction cost and cancellation latency.
fn freeze(
    heap: &Store,
    x: W,
    fresh: usize,
    words: &mut Key,
    at: &mut usize,
    seen: &mut Key,
    depth: usize,
) -> Option<()> {
    let index = *at;
    let slot = words.get_mut(index)?;
    *at += 1;
    if scalar(x) {
        *slot = x;
    } else if depth < 4
        && matches!(x.kind(), LIST | TUPLE | SET)
        && x.at() >= fresh
        && !seen[..index].contains(&x)
    {
        // One header per container already fits in the word budget.
        // Use the same offset in scratch for identity, even for empty
        // descendants. A shared node still invalidates the entire tree.
        seen[index] = x;
        *slot = W::tagged(x.kind(), heap.len(x));
        for &v in heap.items(x) {
            freeze(heap, v, fresh, words, at, seen, depth + 1)?
        }
    } else {
        return None;
    }
    Some(())
}

impl Store {
    fn thaw(&mut self, words: &mut &[W]) -> R<W> {
        let x = words[0];
        *words = &words[1..];
        if scalar(x) {
            return Ok(x);
        }
        let dst = self.make(x.kind(), if x.kind() == SET { 0 } else { x.at() })?;
        for i in 0..x.at() {
            let item = self.thaw(words)?;
            if x.kind() == SET {
                self.insert(dst, item, NIL)?
            } else {
                self.items_mut(dst)[i] = item
            }
        }
        Ok(dst)
    }
    pub fn projected_hit(&mut self, probe: &Probe) -> R<Option<W>> {
        let cache = &self.projections;
        if cache.slots.is_empty() {
            return Ok(None);
        }
        for &slot in &cache.slots[probe.bucket..probe.bucket + WAYS] {
            let Some(entry) = cache.entries.get(slot as usize) else {
                break;
            };
            if entry.key == probe.key
                && entry.guards[..entry.count].iter().all(|g| {
                    let s = self.items(probe.source)[g.row as usize];
                    (self.strings.bytes(s)[g.column as usize] != g.byte) == g.unequal
                })
            {
                if scalar(entry.value[0]) {
                    return Ok(Some(entry.value[0]));
                }
                let words = entry.value;
                return self.thaw(&mut &words[..]).map(Some);
            }
        }
        Ok(None)
    }
    pub fn remember_projected(&mut self, probe: Probe, x: W, fresh: usize) {
        let mut value = [UNSET; WORDS];
        if freeze(self, x, fresh, &mut value, &mut 0, &mut [UNSET; WORDS], 0).is_none() {
            return;
        }
        let spare = self.room().saturating_sub(self.mem.len()) * 4;
        let cache = &mut self.projections;
        if cache.slots.is_empty() {
            if spare < WAYS * BUCKETS * 2 || cache.slots.try_reserve_exact(WAYS * BUCKETS).is_err()
            {
                return;
            }
            cache.slots.resize(WAYS * BUCKETS, u16::MAX);
        }
        let entry = Entry {
            key: probe.key,
            guards: probe.guards,
            count: probe.count,
            value,
        };
        let row = &mut cache.slots[probe.bucket..probe.bucket + WAYS];
        if let Some(free) = row.iter_mut().find(|x| **x == u16::MAX) {
            let len = cache.entries.len();
            if len == cache.entries.capacity() {
                let more = len.max(8);
                if spare < more * core::mem::size_of::<Entry>()
                    || cache.entries.try_reserve_exact(more).is_err()
                {
                    return;
                }
            }
            *free = len as u16;
            cache.entries.push(entry)
        } else {
            cache.entries[row[cache.hand] as usize] = entry;
            cache.hand = (cache.hand + 1) % WAYS;
        }
    }
}
