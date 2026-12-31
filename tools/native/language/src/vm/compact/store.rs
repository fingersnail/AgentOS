//! Word values and the command-local heap for register code. Offsets rather
//! than pointers let us relocate live objects at a loop back edge. No reference
//! into the byte or word pool crosses a dispatch boundary.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct W(pub u32);
const MASK: u32 = 0xffffff;
pub(super) const NIL: W = W(0x80000000);
pub(super) const UNSET: W = W(0x80000001);
pub(super) const FALSE: W = W(0x80000002);
pub(super) const TRUE: W = W(0x80000003);
pub(super) const TEXT: u8 = 0x81;
pub(super) const EXTERNAL: u8 = 0x82;
pub(super) const WIDE: u8 = 0x84;
pub(super) const RANGE: u8 = 0x83;
pub(super) const LIST: u8 = 0x90;
pub(super) const TUPLE: u8 = 0x91;
pub(super) const RECORD: u8 = 0x92;
pub(super) const DEQUE: u8 = 0x93;
pub(super) const MAP: u8 = 0x94;
pub(super) const SET: u8 = 0x95;
pub(super) const SET_ITER: u8 = 0x96;
// Instruction tag only. The result is always a mutable SET.
pub(super) const FOLDED: u8 = 0x97;
pub(super) const FULL: &str = "MemoryError: compact workspace";
impl W {
    pub fn kind(self) -> u8 {
        (self.0 >> 24) as u8
    }
    pub fn at(self) -> usize {
        (self.0 & MASK) as usize
    }
    pub fn tagged(tag: u8, n: usize) -> Self {
        Self(((tag as u32) << 24) | n as u32)
    }
    pub fn is_int(self) -> bool {
        self.0 < 0x80000000
    }
    pub fn int(self) -> R<i32> {
        if self.is_int() {
            Ok(self.0 as i32 - (1 << 30))
        } else if self == TRUE || self == FALSE {
            Ok(i32::from(self == TRUE))
        } else {
            Err("TypeError: expected integer".into())
        }
    }
    pub fn integer(x: i64) -> R<W> {
        if !(-(1 << 30)..1 << 30).contains(&x) {
            return Err("OverflowError: compact integer".into());
        }
        Ok(W((x + (1 << 30)) as u32))
    }
    pub fn boolean(x: bool) -> Self {
        if x { TRUE } else { FALSE }
    }
    pub fn stride(self) -> usize {
        if self.kind() == MAP { 2 } else { 1 }
    }
    fn size(self, cap: usize) -> usize {
        if self.kind() == SET {
            return cap + set_space(cap);
        }
        cap * (self.stride()
            + if cap >= 16 && self.kind() == MAP {
                2
            } else {
                0
            })
    }
}

#[derive(Default)]
pub(super) struct Strings {
    bytes: Vec<u8>,
    ends: Vec<u32>,
    slots: Vec<u32>,
    // Region-local format IDs and interned text IDs never move.
    decimals: Vec<(W, u16, W)>,
}
fn hash(bytes: &[u8]) -> usize {
    let mut h = 2166136261u32;
    for &x in bytes {
        h = (h ^ u32::from(x)).wrapping_mul(16777619)
    }
    mix(h)
}
fn mix(mut x: u32) -> usize {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846ca68b);
    (x ^ (x >> 16)) as usize
}
impl Strings {
    pub fn ascii(&mut self) -> R<()> {
        self.ends.push(0);
        for i in 0..128u8 {
            self.intern(core::str::from_utf8(&[i]).unwrap())?;
        }
        Ok(())
    }
    pub fn used(&self) -> usize {
        self.bytes.capacity()
            + 4 * (self.slots.capacity() + self.ends.capacity())
            + self.decimals.capacity() * core::mem::size_of::<(W, u16, W)>()
    }
    pub fn bytes(&self, x: W) -> &[u8] {
        let i = x.at();
        &self.bytes[self.ends[i] as usize..self.ends[i + 1] as usize]
    }
    pub fn get(&self, x: W) -> &str {
        core::str::from_utf8(self.bytes(x)).unwrap()
    }
    pub fn decimal(&mut self, vm: &Vm<'_>, value: W, id: u16, fmt: &str) -> R<W> {
        let index = (value.0 ^ u32::from(id).wrapping_mul(31)) as usize % 64;
        if let Some(&(x, f, text)) = self.decimals.get(index)
            && (x, f) == (value, id)
        {
            return Ok(text);
        }
        let text = self.intern(&vm.format(&I(i64::from(value.int()?)), fmt)?)?;
        if self.decimals.is_empty() {
            self.decimals.resize(64, (UNSET, 0, UNSET));
        }
        self.decimals[index] = (value, id, text);
        Ok(text)
    }
    pub fn intern(&mut self, text: &str) -> R<W> {
        let count = self.ends.len() - 1;
        if text.len() == 1 && count >= 128 {
            return Ok(W::tagged(TEXT, text.as_bytes()[0] as usize));
        }
        if 3 * count >= 2 * self.slots.len() {
            let size = (self.slots.len() * 2).max(256);
            limited(size, 1 << 20)?;
            self.slots = vec![0; size];
            for i in 0..count {
                let mut j = hash(self.bytes(W::tagged(TEXT, i))) & (size - 1);
                while self.slots[j] != 0 {
                    j = (j + 1) & (size - 1)
                }
                self.slots[j] = (i + 1) as u32;
            }
        }
        let mask = self.slots.len() - 1;
        let mut j = hash(text.as_bytes()) & mask;
        for _ in 0..2048 {
            let n = self.slots[j];
            if n == 0 {
                limited(text.len(), MAX)?;
                limited(self.bytes.len() + text.len(), 8 * MAX)?;
                self.slots[j] = (count + 1) as u32;
                self.bytes.extend_from_slice(text.as_bytes());
                self.ends.push(self.bytes.len() as u32);
                return Ok(W::tagged(TEXT, count));
            }
            let v = W::tagged(TEXT, n as usize - 1);
            if self.bytes(v) == text.as_bytes() {
                return Ok(v);
            }
            j = (j + 1) & mask;
        }
        Err(FULL.into())
    }
}

#[derive(Default)]
pub(super) struct Store {
    pub reductions: reuse::Reductions,
    pub projections: rows::Memo,
    // Three header words: length, payload offset, capacity. Maps keep
    // insertion-ordered pairs followed by an open-addressed offset index.
    pub mem: Vec<W>,
    pub strings: Strings,
    pub external: Vec<V>,
    wide: Vec<i64>,
    pub globals: Vec<W>,
    pub limit: usize,
    pub threshold: usize,
}
// Both buffers use word offsets. A logical budget cannot guarantee that
// the allocator can provide a contiguous block for this command.
fn reserve_words(words: &mut Vec<W>, target: usize) -> R<()> {
    words
        .try_reserve_exact(target - words.len())
        .map_err(|_| FULL.into())
}

impl Store {
    pub fn room(&self) -> usize {
        self.limit.saturating_sub(
            self.strings.used()
                + self.reductions.used()
                + self.projections.used()
                + 8 * self.wide.capacity()
                + self.external.capacity() * core::mem::size_of::<V>()
                + self.globals.capacity() * 4,
        ) / 8
    }
    // A register holds a small signed value inline. Keep the VM's full
    // i64 domain when a result crosses the boundary, including map keys.
    pub fn int(&self, value: W) -> R<i64> {
        if value.kind() == WIDE {
            Ok(self.wide[value.at()])
        } else {
            value.int().map(i64::from)
        }
    }
    pub fn number(&mut self, value: i64) -> R<W> {
        if (-(1 << 30)..1 << 30).contains(&value) {
            return W::integer(value);
        }
        let slot = self.wide.len();
        limited(slot + 1, ITEMS)?;
        self.wide.push(value);
        Ok(W::tagged(WIDE, slot))
    }
    pub fn ext(&mut self, x: V) -> R<W> {
        limited(self.external.len() + 1, ITEMS)?;
        let id = self.external.len();
        self.external.push(x);
        Ok(W::tagged(EXTERNAL, id))
    }
    pub fn len(&self, x: W) -> usize {
        self.mem[x.at()].0 as usize
    }
    fn base(&self, x: W) -> usize {
        self.mem[x.at() + 1].0 as usize
    }
    fn cap(&self, x: W) -> usize {
        self.mem[x.at() + 2].0 as usize
    }
    pub fn items(&self, x: W) -> &[W] {
        let at = self.base(x);
        &self.mem[at..at + self.len(x) * x.stride()]
    }
    pub fn items_mut(&mut self, x: W) -> &mut [W] {
        let at = self.base(x);
        let end = at + self.len(x) * x.stride();
        &mut self.mem[at..end]
    }
    pub fn make(&mut self, tag: u8, len: usize) -> R<W> {
        let i = self.mem.len();
        let x = W::tagged(tag, i);
        let cap = if tag == SET { sets::MIN } else { len };
        let end = i + 3 + x.size(cap);
        self.grow(end)?;
        self.mem[i] = W(len as u32);
        self.mem[i + 1] = W((i + 3) as u32);
        self.mem[i + 2] = W(cap as u32);
        Ok(x)
    }
    fn grow(&mut self, end: usize) -> R<()> {
        // The live word offsets can move during collection. Reserve
        // room for both the source and the destination before growing.
        let room = self.room().min(MASK as usize);
        if end > room {
            return Err(FULL.into());
        }
        if end > self.mem.capacity() {
            let target = end.max((self.mem.len() + 65536).min(room));
            reserve_words(&mut self.mem, target)?;
        }
        self.mem.resize(end, W(0));
        Ok(())
    }
    pub fn from_slice(&mut self, tag: u8, row: &[W]) -> R<W> {
        let x = self.make(tag, row.len())?;
        self.items_mut(x).copy_from_slice(row);
        Ok(x)
    }
    pub fn copy(&mut self, tag: u8, src: W, start: usize, len: usize) -> R<W> {
        let x = self.make(tag, len)?;
        let at = self.base(src) + start;
        self.mem.copy_within(at..at + len, x.at() + 3);
        Ok(x)
    }
    pub fn pop(&mut self, x: W, front: bool) -> R<W> {
        let n = self.len(x);
        if n == 0 {
            return Err("IndexError: pop from empty sequence".into());
        }
        let b = self.base(x);
        self.mem[x.at()].0 -= 1;
        if front {
            self.mem[x.at() + 1].0 += 1;
            self.mem[x.at() + 2].0 -= 1;
            Ok(self.mem[b])
        } else {
            Ok(self.mem[b + n - 1])
        }
    }
    pub fn eq(&self, x: W, y: W, depth: u8) -> R<bool> {
        if x == y {
            return Ok(true);
        }
        if x.kind() == WIDE && y.kind() == WIDE {
            return Ok(self.int(x)? == self.int(y)?);
        }
        if x.kind() != y.kind() {
            return Ok(
                matches!(x, TRUE | FALSE) && y.is_int() && x.int()? == y.int()?
                    || matches!(y, TRUE | FALSE) && x.is_int() && x.int()? == y.int()?,
            );
        }
        if matches!(x.kind(), TUPLE | LIST | SET | MAP | DEQUE) {
            if self.len(x) != self.len(y) {
                return Ok(false);
            }
            if depth > 48 {
                return Err("RecursionError: comparison".into());
            }
            if x.kind() == MAP {
                for row in self.items(x).chunks_exact(2) {
                    let Some(index) = self.locate(y, row[0])?.0 else {
                        return Ok(false);
                    };
                    if !self.eq(row[1], self.items(y)[2 * index + 1], depth + 1)? {
                        return Ok(false);
                    }
                }
            } else if x.kind() == SET {
                for a in self.items(x) {
                    if self.locate(y, *a)?.0.is_none() {
                        return Ok(false);
                    }
                }
            } else {
                for (a, b) in self.items(x).iter().zip(self.items(y)) {
                    if !self.eq(*a, *b, depth + 1)? {
                        return Ok(false);
                    }
                }
            }
            return Ok(true);
        }
        Ok(false)
    }
    fn hash_key(&self, k: W, depth: u8) -> R<usize> {
        match k.kind() {
            WIDE => {
                let n = self.int(k)?;
                Ok(mix(n as u32 ^ (n >> 32) as u32))
            }
            TUPLE => {
                if depth > 48 {
                    return Err("RecursionError: key".into());
                }
                let mut h = 0x345678usize;
                for v in self.items(k) {
                    h = (h ^ self.hash_key(*v, depth + 1)?).wrapping_mul(1000003)
                }
                Ok(h ^ (h >> 17))
            }
            LIST | MAP | SET | RECORD | DEQUE | EXTERNAL => Err("TypeError: unhashable key".into()),
            _ if matches!(k, TRUE | FALSE) => Ok(mix(W::integer(k.int()? as i64)?.0)),
            _ => Ok(mix(k.0)),
        }
    }
    fn bucket(&self, x: W, k: W, check: bool) -> R<(Option<usize>, usize)> {
        let cap = self.cap(x);
        let stride = x.stride();
        let base = self.base(x);
        let mut at = self.hash_key(k, 0)?;
        if cap < 16 {
            for j in 0..self.len(x) {
                if self.eq(self.mem[base + j * stride], k, 0)? {
                    return Ok((Some(j), 0));
                }
            }
            return Ok((None, 0));
        }
        let mask = cap * 2 - 1;
        for _ in 0..2048 {
            let slot = base + cap * stride + (at & mask);
            let p = self.mem[slot].0 as usize;
            if p == 0 {
                return Ok((None, slot));
            }
            if check && self.eq(self.mem[base + (p - 1) * stride], k, 0)? {
                return Ok((Some(p - 1), slot));
            }
            at = at.wrapping_add(1)
        }
        Err(FULL.into())
    }
    pub fn locate(&self, x: W, k: W) -> R<(Option<usize>, usize)> {
        if x.kind() == SET {
            return self.set_probe(x, k, self.set_hash(k, 0)?);
        }
        self.bucket(x, k, true)
    }
    fn expand(&mut self, x: W) -> R<()> {
        let n = self.len(x);
        let cap = (n * 2).max(4);
        let old = self.base(x);
        let next = self.mem.len();
        let stride = x.stride();
        self.grow(next + x.size(cap))?;
        self.mem.copy_within(old..old + n * stride, next);
        self.mem[x.at() + 1] = W(next as u32);
        self.mem[x.at() + 2] = W(cap as u32);
        if x.kind() == MAP && cap >= 16 {
            for j in 0..n {
                let slot = self.bucket(x, self.mem[next + j * stride], false)?.1;
                self.mem[slot] = W((j + 1) as u32)
            }
        }
        Ok(())
    }
    pub fn insert(&mut self, x: W, k: W, v: W) -> R<()> {
        if x.kind() == SET {
            return self.set_insert(x, k);
        }
        let (found, mut slot) = self.locate(x, k)?;
        if let Some(j) = found {
            if x.kind() == MAP {
                self.items_mut(x)[2 * j + 1] = v
            }
            return Ok(());
        }
        let n = self.len(x);
        if n == self.cap(x) {
            self.expand(x)?;
            if self.cap(x) >= 16 {
                slot = self.bucket(x, k, false)?.1
            }
        }
        if slot != 0 {
            self.mem[slot] = W((n + 1) as u32)
        }
        self.mem[x.at()].0 += 1;
        let p = self.base(x) + n * x.stride();
        self.mem[p] = k;
        if x.kind() == MAP {
            self.mem[p + 1] = v
        }
        Ok(())
    }
    pub fn push(&mut self, x: W, v: W) -> R<()> {
        let n = self.len(x);
        if n == self.cap(x) {
            self.expand(x)?;
        }
        let i = self.base(x) + n;
        self.mem[i] = v;
        self.mem[x.at()].0 += 1;
        Ok(())
    }
}

// Offsets in the stack, globals and object payloads are the only roots.
// A forwarding record handles cycles. The table index contains entry
// numbers, so copying a dictionary needs no rehash.
impl Store {
    pub fn collect(&mut self, regs: &mut [W], vm: &mut Vm<'_>) -> R<()> {
        // Reserve before installing any forwarding address or changing a
        // root. Each live allocation is copied at most once, at its original
        // capacity. Keep follow's bound within that reservation throughout.
        let limit = self.room().min(MASK as usize);
        let capacity = self.mem.len().min(limit);
        let mut dst = Vec::new();
        reserve_words(&mut dst, capacity)?;
        let old = &mut self.mem;
        fn follow(old: &mut [W], dst: &mut Vec<W>, x: W, limit: usize) -> R<W> {
            if x.kind() < LIST {
                return Ok(x);
            }
            let p = x.at();
            if old[p].kind() >= LIST {
                return Ok(old[p]);
            }
            let len = old[p];
            let base = old[p + 1].0 as usize;
            let cap = old[p + 2];
            let next = dst.len();
            let out = W::tagged(x.kind(), next);
            let n = x.size(cap.0 as usize);
            if next + 3 + n > limit {
                return Err(FULL.into());
            }
            // Store the tag with the capacity until the breadth-first pass
            // visits the header. Unused capacity is never interpreted.
            dst.push(len);
            dst.push(W(next as u32 + 3));
            dst.push(W::tagged(x.kind(), cap.0 as usize));
            dst.extend_from_slice(&old[base..base + n]);
            old[p] = out;
            Ok(out)
        }
        for x in regs.iter_mut().chain(self.globals.iter_mut()) {
            *x = follow(old, &mut dst, *x, capacity)?;
        }
        let mut p = 0;
        let mut poll = 0;
        while p < dst.len() {
            let tag = dst[p + 2];
            let n = tag.at();
            dst[p + 2] = W(n as u32);
            for i in p + 3..p + 3 + dst[p].0 as usize * tag.stride() {
                if poll == 0 {
                    vm.checkpoint()?;
                    poll = 8192
                }
                poll -= 1;
                let v = dst[i];
                dst[i] = follow(old, &mut dst, v, capacity)?;
            }
            p += 3 + tag.size(n);
        }
        self.threshold = dst.len() + (limit.saturating_sub(dst.len()) / 2).min(2 * 1024 * 1024);
        self.mem = dst;
        Ok(())
    }
}

// A register set stores the traced words first and a raw, 1-based slot
// index after them. Only the live words are references for moving GC.
// The dense prefix has space for the insertion that triggers growth.
fn set_space(cap: usize) -> usize {
    (cap.saturating_sub(1) * 3).div_ceil(5)
}
impl Store {
    pub(super) fn set_hash(&self, k: W, depth: u8) -> R<u64> {
        if depth > 48 {
            return Err("RecursionError: set key".into());
        }
        Ok(match k {
            NIL => sets::NONE,
            _ if k.is_int() || matches!(k, TRUE | FALSE) || k.kind() == WIDE => {
                sets::integer(self.int(k)?)
            }
            _ if k.kind() == TEXT => sets::text(self.strings.get(k).as_bytes()),
            _ if k.kind() == TUPLE => {
                sets::tuple(self.items(k).iter().map(|x| self.set_hash(*x, depth + 1)))?
            }
            _ => return Err("TypeError: unhashable key".into()),
        })
    }
    pub(super) fn slots(&self, x: W) -> &[W] {
        let cap = self.cap(x);
        let base = self.base(x) + set_space(cap);
        &self.mem[base..base + cap]
    }
    fn set_probe(&self, x: W, k: W, h: u64) -> R<(Option<usize>, usize)> {
        let slots = self.slots(x);
        sets::probe(
            h,
            slots.len(),
            |p| slots[p].0,
            |j| self.eq(self.items(x)[j], k, 0),
        )
    }
    fn reset_slots(&mut self, x: W, cap: usize) -> R<usize> {
        let base = self.base(x);
        let len = self.len(x);
        let next = self.mem.len();
        self.grow(next + x.size(cap))?;
        self.mem.copy_within(base..base + len, next);
        self.mem[x.at() + 1] = W(next as u32);
        self.mem[x.at() + 2] = W(cap as u32);
        Ok(next + set_space(cap))
    }
    pub(super) fn install_slots(&mut self, x: W, slots: &[u32]) -> R<()> {
        if self.cap(x) != slots.len() {
            self.reset_slots(x, slots.len())?;
        }
        let base = self.base(x) + set_space(slots.len());
        for (i, &word) in slots.iter().enumerate() {
            self.mem[base + i] = W(word)
        }
        Ok(())
    }
    fn set_insert(&mut self, x: W, k: W) -> R<()> {
        let h = self.set_hash(k, 0)?;
        let (found, pos) = self.set_probe(x, k, h)?;
        if found.is_some() {
            return Ok(());
        }
        let n = self.len(x) + 1;
        limited(n, ITEMS)?;
        let base = self.base(x);
        let cap = self.cap(x);
        let index = base + set_space(cap);
        self.mem[index + pos] = W(n as u32);
        self.mem[base + n - 1] = k;
        self.mem[x.at()] = W(n as u32);
        if sets::full(n, cap) {
            let size = sets::growth(n);
            let dst = self.reset_slots(x, size)?;
            for p in index..index + cap {
                let word = self.mem[p];
                if word.0 != 0 {
                    let h = self.set_hash(self.mem[base + word.0 as usize - 1], 0)?;
                    let pos = sets::probe(h, size, |j| self.mem[dst + j].0, |_| Ok(false))?.1;
                    self.mem[dst + pos] = word;
                }
            }
        }
        Ok(())
    }
    pub(super) fn fold_set(&mut self, x: W) -> R<()> {
        let n = self.len(x);
        if self.mem.len() + self.cap(x) + n > self.room() {
            return Err(FULL.into());
        }
        let hashes = self
            .items(x)
            .iter()
            .map(|k| self.set_hash(*k, 0))
            .collect::<R<Vec<_>>>()?;
        let slots = sets::literal(self.slots(x).iter().map(|p| p.0), n, |j| hashes[j]);
        self.install_slots(x, &slots)
    }
    pub(super) fn set_iterator(&mut self, x: W) -> R<W> {
        self.from_slice(SET_ITER, &[x, W(self.len(x) as u32), W(0)])
    }
    pub(super) fn set_next(&mut self, it: W) -> R<Option<W>> {
        let b = self.base(it);
        let x = self.mem[b];
        if self.len(x) != self.mem[b + 1].0 as usize {
            return Err("RuntimeError: Set changed size during iteration".into());
        }
        while (self.mem[b + 2].0 as usize) < self.cap(x) {
            let word = self.slots(x)[self.mem[b + 2].0 as usize];
            self.mem[b + 2].0 += 1;
            if word.0 != 0 {
                return Ok(Some(self.items(x)[word.0 as usize - 1]));
            }
        }
        Ok(None)
    }
    pub(super) fn set_from(&mut self, src: W, vm: &mut Vm<'_>) -> R<W> {
        let x = self.make(SET, 0)?;
        if matches!(src.kind(), SET | MAP) {
            let n = self.len(src);
            if sets::full(n, sets::MIN) {
                self.reset_slots(x, sets::capacity(n * 2))?;
            }
            if src.kind() == SET && self.cap(x) == self.cap(src) {
                let start = self.base(src);
                let end = start + x.size(self.cap(x));
                let dst = self.base(x);
                self.mem.copy_within(start..end, dst);
                self.mem[x.at()] = W(n as u32);
                return Ok(x);
            }
        }
        let seq = self.sequence(TUPLE, src)?;
        for i in 0..self.len(seq) {
            if i & 1023 == 0 {
                vm.checkpoint()?
            }
            self.set_insert(x, self.items(seq)[i])?;
        }
        Ok(x)
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;

    #[test]
    fn rejected_reservation_preserves_source_and_empty_destination() {
        for mut words in [vec![TRUE, NIL], Vec::new()] {
            let before = words.clone();
            let capacity = words.capacity();
            // Exercise TryReserveError deterministically without exhausting RAM.
            assert_eq!(reserve_words(&mut words, usize::MAX), Err(FULL.into()));
            assert_eq!(words, before);
            assert_eq!(words.capacity(), capacity);
            reserve_words(&mut words, 8).unwrap();
            assert!(words.capacity() >= 8);
        }
    }

    #[test]
    fn growth_limit_and_collection_preserve_shared_cycles() {
        let mut heap = Store {
            globals: vec![NIL],
            limit: 8 * 8 + 4, // eight words plus one global root
            ..Default::default()
        };
        heap.make(LIST, 1).unwrap();
        let live = heap.make(LIST, 1).unwrap();
        heap.items_mut(live)[0] = live;
        heap.globals[0] = live;
        let mut regs = [live, live];
        assert_eq!(heap.make(LIST, 0), Err(FULL.into()));
        assert_eq!(heap.items(live), &[live]);
        let mut vm = Vm::new(Fs::default(), &|| false);
        heap.limit += 8 * 8;
        heap.collect(&mut regs, &mut vm).unwrap();
        // Schedule the next collection against the budget, not the old length.
        assert_eq!(heap.threshold, 10);
        assert_eq!(heap.mem.len(), 4);
        assert_eq!(regs[0], regs[1]);
        assert_eq!(heap.globals, [regs[0]]);
        assert_eq!(heap.items(regs[0]), &[regs[0]]);
        heap.make(LIST, 1).unwrap();
    }
}
