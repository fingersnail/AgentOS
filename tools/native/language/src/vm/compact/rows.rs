//! Value dependencies for pure functions over short, immutable text rows.
//! Entries key on value snapshots. Private read-only materializations
//! are discarded before the next collection.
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
    // A temporary used as a membership key need not escape on both
    // successors. Follow every path up to its unique definition or return.
    // An edge back into the test itself would expose the deferred value.
    fn defer_keys(&mut self, uses: &[Uses]) {
        use Op::*;
        let target = |op: Op| match op {
            Branch(_, _, t)
            | BranchNil(_, _, t)
            | BranchHas(_, _, _, t, _)
            | Jump(t)
            | Op::Next(_, _, _, _, _, t) => Some(t as usize),
            _ => None,
        };
        for pc in 1..self.ops.len() {
            let BranchHas(key, container, cond, to, _) = self.ops[pc] else {
                continue;
            };
            let Invoke(dst, Call::Library(Native::Tuple), src, 1) = self.ops[pc - 1] else {
                continue;
            };
            let u = &uses[key as usize];
            if dst != key
                || key == container
                || u.writes != 1
                || self.ops.iter().any(|op| target(*op) == Some(pc))
            {
                continue;
            }
            let dead = |start: usize| {
                let mut pending = vec![start];
                let mut seen = vec![false; self.ops.len()];
                while let Some(at) = pending.pop() {
                    if at >= seen.len() || seen[at] {
                        continue;
                    }
                    if u.reads.binary_search(&at).is_ok() {
                        return false;
                    }
                    if at == pc - 1 {
                        continue;
                    }
                    seen[at] = true;
                    let op = self.ops[at];
                    if let Some(t) = target(op) {
                        pending.push(t)
                    }
                    if !matches!(op, Op::Return(..) | Jump(..)) {
                        pending.push(at + 1)
                    }
                }
                true
            };
            let discard = if dead(pc + 1) {
                !cond
            } else if dead(to as usize) {
                cond
            } else {
                continue;
            };
            self.ops[pc - 1] = Invoke(dst, Call::Library(Native::TupleKey), src, 1);
            self.ops[pc] = BranchHas(key, container, cond, to, Some(discard));
        }
    }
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
                Direct(d, _, inputs, n, _) => {
                    for &r in &inputs[..n as usize] {
                        read(r)
                    }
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
                CopyRows(d, a, _) => {
                    read(a);
                    d
                }
                Detach(d, a, b) | CompareCell(d, _, a, b) => {
                    read(a);
                    read(b);
                    d
                }
                CellRead(d, a, b, c, _) => {
                    read(a);
                    read(b);
                    read(c);
                    d
                }
                CellPut(a, b, c, d) => {
                    read(a);
                    read(b);
                    read(c);
                    read(d);
                    continue;
                }
            };
            regs[dst as usize].writes += 1;
        }
        regs
    }
}

// Can a call's result, including any descendant, only be read? Follow
// every register use, even after a jump or later assignment. Reject identity,
// writes, publication, and unknown callees. A second pass may use the proof
// for a leaf function's parameters, never assuming recursive calls are pure.
impl Code {
    fn read_only(&self, uses: &[Uses], start: Reg, params: &[u8]) -> bool {
        use Op::*;
        let mut pending = vec![start];
        let mut seen = vec![false; uses.len()];
        while let Some(r) = pending.pop() {
            if core::mem::replace(&mut seen[r as usize], true) {
                continue;
            }
            for &pc in &uses[r as usize].reads {
                match self.ops[pc] {
                    Copy(d, _) | Iterate(d, _) => pending.push(d),
                    Get(d, x, _) | CellRead(d, x, ..) => {
                        if x == r {
                            pending.push(d)
                        }
                    }
                    Op::Next(_, _, _, d, ..) => pending.push(d),
                    Unpack(d, _, n) => pending.extend(d..d + n),
                    Binary(_, Math::Is | Math::IsNot, ..) => return false,
                    Binary(..) | Branch(..) | BranchHas(..) | BranchNil(..) | Not(..) | Neg(..)
                    | Inside(..) | CompareCell(..) => (),
                    // A verified list store never keeps its indices.
                    Detach(_, x, _) if x != r => (),
                    CellPut(x, _, v, _) if x != r && v != r => (),
                    Direct(_, id, args, n, _)
                        if params.get(id as usize).is_some_and(|mask| {
                            args[..n as usize]
                                .iter()
                                .enumerate()
                                .all(|(i, &a)| a != r || mask & (1 << i) != 0)
                        }) =>
                    {
                        ()
                    }
                    _ => return false,
                }
            }
        }
        true
    }
}
impl Program {
    pub(super) fn plan_borrows(&mut self) {
        let mut params = vec![0u8; self.code.len()];
        for (i, c) in self.code.iter().enumerate() {
            if c.projection.is_none() {
                continue;
            }
            let uses = c.uses();
            for r in 0..c.defaults.len().min(4) {
                if c.read_only(&uses, r as Reg, &[]) {
                    params[i] |= 1 << r
                }
            }
        }
        // Save and Return are explicit escapes. Root operands are also
        // visible to nested functions outside the local use graph.
        let skip_root = self
            .code
            .iter()
            .any(|c| c.ops.iter().any(|op| matches!(op, Op::Root(..))));
        for c in self.code.iter_mut().skip(usize::from(skip_root)) {
            if c.ops.len() > 1024
                || !c
                    .ops
                    .iter()
                    .any(|op| matches!(op, Op::Direct(..) | Op::BranchHas(..)))
            {
                continue;
            }
            let uses = c.uses();
            c.defer_keys(&uses);
            for pc in 0..c.ops.len() {
                if let Op::Direct(d, id, args, n, _) = c.ops[pc]
                    && c.read_only(&uses, d, &params)
                {
                    c.ops[pc] = Op::Direct(d, id, args, n, true);
                }
            }
        }
    }
}

pub(super) struct Plan {
    source: Reg,
    globals: Vec<u16>,
    joins: Vec<Reg>,
    kind: Kind,
}
enum Kind {
    // Each observed cell only contributes its equality with this operand.
    Compare(Reg),
    // Only indexed observations are reusable. Iteration exposes whole rows.
    Copy { local: Reg, iters: Vec<Reg> },
}
impl Plan {
    pub fn joins(&self, iter: Reg) -> bool {
        self.joins.contains(&iter)
    }
    pub fn iterates(&self, r: Reg) -> bool {
        matches!(&self.kind,Kind::Copy{local,..} if *local==r)
    }
    pub fn rows_iter(&self, r: Reg) -> bool {
        matches!(&self.kind,Kind::Copy{iters,..} if iters.contains(&r))
    }
}
impl Code {
    pub(super) fn plan_rows(
        &mut self,
        p: &Program,
        copy: Option<(usize, Reg, u32)>,
        joins: &[(usize, Reg, u32)],
    ) {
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
                | BranchHas(_, _, _, to, _)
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
                Direct(..) | Invoke(..) | Method1(..) => return,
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
                let mut returns = Vec::new();
                for &(start, input, end) in joins {
                    // Only an unfiltered map of empty-string joins whose
                    // fresh list is returned directly. Any other iteration
                    // exposes the whole copy and disables reuse.
                    if matches!(kind,Kind::Copy{local,..} if local==input)
                        && let Build(d, LIST, _, 0) = self.ops[start]
                        && matches!(self.ops.get(end as usize),Some(Op::Return(s)) if *s==d)
                        && let Iterate(iter, s) = self.ops[start + 1]
                        && s == input
                    {
                        returns.push(iter);
                    }
                }
                self.projection = Some(Plan {
                    joins: returns,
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
                Put(dst, col, v) if dst == row && src != local => {
                    changes.push((pc, Detach(row, local, i)));
                    changes.push((use_pc, CellPut(dst, col, v, i)));
                }
                Get(cell, recv, col) if recv == row => {
                    if src != local {
                        changes.push((use_pc, CellRead(cell, row, col, i, false)));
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
        // A cell read solely for a subsequent store cannot
        // influence a path that returns before reaching that store. The
        // read still executes, and shape remains guarded on every path.
        for (_, op) in &mut changes {
            if let CellRead(d, _, _, _, deferred) = op
                && (*d as usize) >= self.defaults.len()
                && let Some(pc) = reg(*d).single()
                && matches!(self.ops[pc], Put(_,_,v) if v==*d)
            {
                *deferred = true;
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
// Function, source kind and length, shape, and 64 bits of input data.
const PREFIX: usize = 5;
const WAYS: usize = 8;
const BUCKETS: usize = 1024;
type Key = [u32; WORDS];
type Tree = [W; WORDS];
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
    signature: u16,
    source: W,
    needle: W,
    edits: u64,
    pub joined: bool,
    from_edit: bool,
    pending: Option<(Reg, Guard)>,
    guards: [Guard; 6],
    count: usize,
}

// A prefix-free short key uses one byte per small integer or small
// unsigned pair and an explicit kind and length for each container.
// Zero is reserved for padding. Other values keep the full word encoding.
#[inline]
fn short_args(heap: &Store, args: &[W], src: usize) -> Option<u64> {
    let mut bytes = 0u64;
    let mut emit = |v: u64| {
        if bytes >> 56 != 0 {
            return None;
        }
        bytes = (bytes << 8) | v;
        Some(())
    };
    for (i, &v) in args.iter().enumerate() {
        if i == src {
            continue;
        }
        let n = v.0.wrapping_sub((1 << 30) - 63);
        if n < 127 {
            emit(u64::from(n + 1))?
        } else if matches!(v.kind(), LIST | TUPLE) {
            let row = heap.items(v);
            if row.len() >= 8 {
                return None;
            }
            let base = if v.kind() == LIST { 192 } else { 224 };
            emit(base + row.len() as u64)?;
            for &item in row {
                let n = item.0.wrapping_sub((1 << 30) - 63);
                if n < 127 {
                    emit(u64::from(n + 1))?
                } else if item.kind() == TUPLE
                    && let &[a, b] = heap.items(item)
                {
                    let j = a.0.wrapping_sub(1 << 30);
                    let k = b.0.wrapping_sub(1 << 30);
                    if (j | k) >= 8 {
                        return None;
                    }
                    emit(u64::from(128 + 8 * j + k))?
                } else {
                    return None;
                }
            }
        } else {
            return None;
        }
    }
    Some(bytes)
}

#[inline]
fn snapshot(heap: &Store, x: W, key: &mut Key, at: &mut usize, depth: usize) -> Option<()> {
    let slot = key.get_mut(*at)?;
    *at += 1;
    if scalar(x) {
        *slot = x.0;
    } else if depth < 3 && matches!(x.kind(), LIST | TUPLE) {
        // The tag is outside the scalar and container header domains.
        // Two small integers in a tuple then need a single key word.
        if x.kind() == TUPLE
            && let &[a, b] = heap.items(x)
        {
            let i = a.0.wrapping_sub((1 << 30) - 2048);
            let j = b.0.wrapping_sub((1 << 30) - 2048);
            if i < 4096 && j < 4096 {
                *slot = 0xff00_0000 | (i << 12) | j;
                return Some(());
            }
        }
        *slot = W::tagged(x.kind(), heap.len(x)).0;
        // Avoid a recursive call and a bounds check per leaf of a
        // homogeneous row. Preserve the same length-delimited encoding.
        let items = heap.items(x);
        if items.len() > WORDS - *at {
            return None;
        }
        for &v in items {
            if scalar(v) {
                *key.get_mut(*at)? = v.0;
                *at += 1;
            } else {
                snapshot(heap, v, key, at, depth + 1)?
            }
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
    // Only misses carry mutable observation state into the new frame.
    pub fn projected(
        &mut self,
        id: usize,
        code: &Code,
        regs: &[W],
        borrow: bool,
        pending: &mut Option<Probe>,
    ) -> Option<R<W>> {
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
        // Interned text is immutable. Recheck every handle on each call
        // so even a write through a list alias invalidates the decoded rows.
        let rows = self.items(source);
        let n = rows.len();
        if n != self.projections.last.len || self.projections.last.text[..n] != *rows {
            let mut input = Input {
                len: n,
                ..Input::default()
            };
            for (i, &v) in rows.iter().enumerate() {
                if v.kind() != TEXT {
                    return None;
                }
                let s = self.strings.bytes(v);
                if s.len() > 8 || !s.is_ascii() {
                    return None;
                }
                input.text[i] = v;
                input.shape |= (s.len() as u32) << (4 * i);
                input.bytes[i][..s.len()].copy_from_slice(s);
            }
            self.projections.last = input;
        }
        let input = &self.projections.last;
        let shape = input.shape;
        let mut bits = 0u64;
        if needle != UNSET {
            for i in 0..n {
                let len = (shape >> (4 * i)) & 15;
                for (j, &c) in input.bytes[i][..len as usize].iter().enumerate() {
                    bits |= u64::from(c as usize == needle.at()) << (i * 8 + j);
                }
            }
        }
        let mut key = [UNSET.0; WORDS];
        key[0] = id as u32;
        key[1] = W::tagged(source.kind(), n).0;
        key[2] = shape;
        let mut h = 0x9e3779b97f4a7c15u64;
        let at = if needle == UNSET
            && plan.globals.is_empty()
            && let Some(packed) =
                short_args(self, &regs[..code.defaults.len()], plan.source as usize)
        {
            // Copy plans never use the membership bitmap. Reserve a
            // disjoint tag so no long-form entry can match a short key.
            key[1] |= 1 << 20;
            key[3] = packed as u32;
            key[4] = (packed >> 32) as u32;
            h = (h ^ packed).wrapping_mul(0x9e3779b97f4a7c15);
            h = (h ^ u64::from(key[0] ^ key[1] ^ key[2])).wrapping_mul(0x9e3779b97f4a7c15);
            PREFIX
        } else {
            key[3] = bits as u32;
            key[4] = (bits >> 32) as u32;
            let mut at = PREFIX;
            for (i, &a) in regs[..code.defaults.len()].iter().enumerate() {
                if i != plan.source as usize {
                    snapshot(self, a, &mut key, &mut at, 0)?
                }
            }
            for &j in &plan.globals {
                snapshot(self, self.globals[j as usize], &mut key, &mut at, 0)?
            }
            for pair in key[..at.next_multiple_of(2)].chunks_exact(2) {
                let x = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
                h = (h ^ x).wrapping_mul(0x9e3779b97f4a7c15);
            }
            at
        };
        let bucket = ((h >> 48) as usize % BUCKETS) * WAYS;
        // Use spare hash bits to reject candidates before touching their
        // larger results. The length is exact, never just a fingerprint.
        let signature = (h as u16 & !31) | ((at - 1) as u16);
        let cache = &self.projections;

        for slot in cache.slots.get(bucket..bucket + WAYS).unwrap_or_default() {
            if slot.empty() {
                break;
            }
            if slot.signature != signature || !slot.first.matches(&cache.last) {
                continue;
            }
            if slot.key != key[..PREFIX] {
                continue;
            }
            if slot.scalar != UNSET {
                return Some(Ok(slot.scalar));
            }
            let index = slot.index as usize;
            let entry = &cache.entries[index];
            if entry.guards[..entry.count]
                .iter()
                .all(|g| g.matches(&cache.last))
                && entry.tail[..at - PREFIX] == key[PREFIX..at]
            {
                if let Some(edits) = entry.edits {
                    let rows = entry.value;
                    return Some(self.patched(source, edits, &rows));
                }
                if scalar(entry.value[0]) {
                    return Some(Ok(entry.value[0]));
                }
                if borrow && entry.borrowed != UNSET {
                    return Some(Ok(entry.borrowed));
                }
                let words = entry.value;
                let value = self.thaw(&mut &words[..]);
                if borrow && let Ok(value) = value {
                    // Never lend an object produced by user code or a
                    // previous call that could have exposed a writable alias.
                    self.projections.entries[index].borrowed = value;
                }
                return Some(value);
            }
        }
        *pending = Some(Probe {
            signature,
            source,
            needle,
            edits: 0,
            joined: false,
            from_edit: false,
            pending: None,
            key,
            bucket,
            guards: Default::default(),
            count: 0,
        });
        None
    }
}

impl Probe {
    // This handle lives only within a non-root call, where the collector
    // cannot move its input. Entries persist only coordinates and bytes.
    // Even a store into another temporary list can expose this value.
    pub fn stored(&mut self, r: Reg) -> bool {
        if let Some((v, guard)) = self.pending
            && r == v
        {
            if self.count == self.guards.len() {
                return false;
            }
            self.guards[self.count] = guard;
            self.count += 1;
            self.pending = None;
        }
        true
    }
    // Record writes even if the previous cell had the same value.
    pub fn write(&mut self, i: W, j: W, v: W) -> bool {
        let (Ok(r), Ok(c)) = (i.int(), j.int()) else {
            return false;
        };
        if !(0..8).contains(&r) || !(0..8).contains(&c) || v.kind() != TEXT || v.at() >= 128 {
            return false;
        }
        self.edits |= 1u64 << (8 * r + c);
        true
    }
    pub fn observe(&mut self, heap: &Store, i: W, j: W, defer: Option<Reg>) -> bool {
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
        self.from_edit = self.edits & (1u64 << (8 * r + c)) != 0;
        if self.from_edit {
            return true;
        }
        let guard = Guard {
            row: r as u8,
            column: c as u8,
            byte,
            unequal: false,
        };
        if let Some(r) = defer
            && self.pending.is_none()
        {
            self.pending = Some((r, guard));
        } else {
            self.guards[self.count] = guard;
            self.count += 1;
        }
        true
    }

    pub fn compare(&mut self, value: W, other: W) -> bool {
        if self.needle != UNSET {
            return self.needle == other;
        }
        if self.from_edit {
            return true;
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
    tail: [u32; WORDS - PREFIX],
    guards: [Guard; 5],
    count: usize,
    edits: Option<u64>,
    value: Tree,
    borrowed: W,
}
struct Input {
    len: usize,
    text: [W; 8],
    bytes: [[u8; 8]; 8],
    shape: u32,
}
impl Default for Input {
    fn default() -> Self {
        Self {
            len: 0,
            text: [UNSET; 8],
            bytes: [[0; 8]; 8],
            shape: 0,
        }
    }
}
#[derive(Clone, Copy)]
struct Slot {
    key: [u32; PREFIX],
    scalar: W,
    signature: u16,
    index: u16,
    first: Guard,
}
impl Guard {
    const ANY: Self = Self {
        row: 8,
        column: 0,
        byte: 0,
        unequal: false,
    };
    fn matches(&self, input: &Input) -> bool {
        self.row == 8
            || (input.bytes[self.row as usize][self.column as usize] != self.byte) == self.unequal
    }
}
impl Slot {
    fn empty(&self) -> bool {
        self.index == u16::MAX && self.scalar == UNSET
    }
    const EMPTY: Self = Self {
        key: [0; PREFIX],
        scalar: UNSET,
        signature: 0,
        index: u16::MAX,
        first: Guard::ANY,
    };
}

#[derive(Default)]
pub(super) struct Memo {
    last: Input,
    slots: Vec<Slot>,
    entries: Vec<Entry>,
    hand: usize,
}
impl Memo {
    // Borrowed materializations are never collector roots. Every live
    // register is relocated normally and no old offset survives collection.
    pub fn release_borrows(&mut self) {
        for entry in &mut self.entries {
            entry.borrowed = UNSET
        }
    }
    pub fn used(&self) -> usize {
        self.slots.capacity() * core::mem::size_of::<Slot>()
            + self.entries.capacity() * core::mem::size_of::<Entry>()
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
    words: &mut Tree,
    at: &mut usize,
    seen: &mut Tree,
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
    // An untouched character belongs to this invocation. Only take
    // overwritten positions from the interned output of the earlier call.
    fn patched(&mut self, source: W, mut edits: u64, rows: &Tree) -> R<W> {
        let result = self.copy(LIST, source, 0, self.len(source))?;
        while edits != 0 {
            let i = edits.trailing_zeros() as usize / 8;
            let mut mask = (edits >> (8 * i)) as u8;
            edits ^= u64::from(mask) << (8 * i);
            let old = self.items(source)[i];
            let new = rows[i + 1];
            if old == new {
                continue;
            }
            let mut bytes = [0; 8];
            let src = self.strings.bytes(old);
            let n = src.len();
            bytes[..n].copy_from_slice(src);
            let dest = self.strings.bytes(new);
            while mask != 0 {
                let j = mask.trailing_zeros() as usize;
                bytes[j] = dest[j];
                mask &= mask - 1;
            }
            let s = self
                .strings
                .intern(core::str::from_utf8(&bytes[..n]).unwrap())?;
            self.items_mut(result)[i] = s;
        }
        Ok(result)
    }
    pub fn remember_projected(&mut self, probe: Probe, x: W, fresh: usize) {
        let mut value = [UNSET; WORDS];
        if freeze(self, x, fresh, &mut value, &mut 0, &mut [UNSET; WORDS], 0).is_none() {
            return;
        }
        let mut spare = self.room().saturating_sub(self.mem.len()) * 4;
        let cache = &mut self.projections;
        if cache.slots.is_empty() {
            let cost = WAYS * BUCKETS * core::mem::size_of::<Slot>();
            if spare < cost || cache.slots.try_reserve_exact(WAYS * BUCKETS).is_err() {
                return;
            }
            cache.slots.resize(WAYS * BUCKETS, Slot::EMPTY);
            spare -= cost;
        }
        // Test one dependency with the slot before fetching an entire
        // result. A dependency-free entry still requires the exact key.
        let [head, tail @ ..] = probe.guards;
        let first = if probe.count == 0 { Guard::ANY } else { head };
        let row = &mut cache.slots[probe.bucket..probe.bucket + WAYS];
        let free = row.iter().position(Slot::empty);
        let slot = &mut row[free.unwrap_or(cache.hand)];
        // A five-word query with at most one cell guard and a scalar
        // result fits beside the fingerprint. Compare the entire key.
        // An existing entry index stays reserved for this slot only.
        let small = probe.signature & 31 == (PREFIX - 1) as u16
            && probe.count <= 1
            && !probe.joined
            && scalar(x);
        if small {
            slot.scalar = x;
        } else {
            let entry = Entry {
                tail: probe.key[PREFIX..].try_into().unwrap(),
                guards: tail,
                count: probe.count.saturating_sub(1),
                edits: probe.joined.then_some(probe.edits),
                value,
                borrowed: UNSET,
            };
            if slot.index == u16::MAX {
                let len = cache.entries.len();
                if len == cache.entries.capacity() {
                    // The directory is already resident. Grow the larger
                    // out-of-line records at most 256 at a time.
                    let more = len.clamp(8, 256);
                    if spare < more * core::mem::size_of::<Entry>()
                        || cache.entries.try_reserve_exact(more).is_err()
                    {
                        return;
                    }
                }
                slot.index = len as u16;
                cache.entries.push(entry)
            } else {
                cache.entries[slot.index as usize] = entry;
            }
            slot.scalar = UNSET;
        }
        slot.key.copy_from_slice(&probe.key[..PREFIX]);
        slot.first = first;
        slot.signature = probe.signature;
        if free.is_none() {
            cache.hand = (cache.hand + 1) % WAYS;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_an_inline_result_retains_exact_keys_and_a_bounded_record_count() {
        let mut heap = Store::default();
        heap.limit = 2 << 20;
        let input = heap.make(LIST, 0).unwrap();
        let code = Code {
            projection: Some(Plan {
                source: 0,
                kind: Kind::Copy {
                    local: 1,
                    iters: vec![],
                },
                globals: vec![],
                joins: vec![],
            }),
            defaults: vec![None, None],
            ..Code::default()
        };
        let key = [input, W::integer(12).unwrap()];
        let lookup = |heap: &mut Store, pending: &mut Option<Probe>| {
            heap.projected(0, &code, &key, false, pending)
                .map(|result| result.unwrap())
        };
        let mut pending = None;
        assert_eq!(lookup(&mut heap, &mut pending), None);
        let slot = pending.as_ref().unwrap().bucket;
        // Fill the same bucket with distinct keys and the same fingerprint.
        // Then cycle through all slots twice, changing payload types.
        for round in 0..4 {
            for i in 0..WAYS {
                let mut probe = pending.take().unwrap();
                if i + 1 < WAYS {
                    probe.key[PREFIX - 1] ^= (i + 1) as u32;
                }
                let expected = if round % 2 == 0 {
                    NIL
                } else {
                    heap.make(LIST, 0).unwrap()
                };
                heap.remember_projected(probe, expected, input.at() + 3);
                let got = lookup(&mut heap, &mut pending);
                if i + 1 < WAYS {
                    assert_eq!(got, None);
                } else {
                    if expected == NIL {
                        assert_eq!(got, Some(NIL));
                    } else {
                        let list = got.unwrap();
                        assert_eq!(list.kind(), LIST);
                        assert_ne!(list, expected);
                        assert_eq!(heap.len(list), 0);
                    }
                    heap.projections.slots[slot + i].key[PREFIX - 1] ^= 100;
                    assert_eq!(lookup(&mut heap, &mut pending), None);
                }
            }
            assert_eq!(
                heap.projections.entries.len(),
                if round == 0 { 0 } else { WAYS }
            );
        }
    }
}
