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
// A completed tuple copied from scalar words needs neither a capacity
// nor a relocatable payload pointer. The high bit is outside the heap's
// 24-bit length domain. Builders and nested tuples keep normal headers.
const INLINE: u32 = 1 << 31;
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
        cap * self.stride()
            + if self.kind() == MAP && cap >= 16 {
                map_slots(cap)
            } else {
                0
            }
    }
}

// Keep at least a quarter of the probe slots empty. Entries occupy a
// separate ordered prefix, so an empty slot needs no key/value pair.
fn map_slots(entries: usize) -> usize {
    (entries + entries.div_ceil(3)).next_power_of_two()
}

#[derive(Default)]
pub(super) struct Strings {
    pages: Vec<Vec<u8>>,
    offsets: Vec<u32>,
    length: usize,
    reserved: usize,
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
        for i in 0..128u8 {
            self.intern(core::str::from_utf8(&[i]).unwrap())?;
        }
        Ok(())
    }
    pub fn used(&self) -> usize {
        self.reserved
            + self.pages.capacity() * core::mem::size_of::<Vec<u8>>()
            + 4 * (self.slots.capacity() + self.offsets.capacity())
            + self.decimals.capacity() * core::mem::size_of::<(W, u16, W)>()
    }
    pub fn bytes(&self, x: W) -> &[u8] {
        let i = x.at();
        let addr = self.offsets[i];
        let page = &self.pages[(addr >> 16) as usize];
        let end = match self.offsets.get(i + 1) {
            Some(&next) if next >> 16 == addr >> 16 => next as u16 as usize,
            _ => page.len(),
        };
        &page[addr as u16 as usize..end]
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
            self.decimals.try_reserve_exact(64).map_err(|_| FULL)?;
            self.decimals.resize(64, (UNSET, 0, UNSET));
        }
        self.decimals[index] = (value, id, text);
        Ok(text)
    }
    // Keep a borrowed str contiguous, without relocating all earlier text
    // on growth. A large string owns one page starting at offset zero.
    fn append(&mut self, text: &str) -> R<()> {
        const PAGE: usize = 1 << 16;
        limited(text.len(), MAX)?;
        limited(self.length + text.len(), 8 * MAX)?;
        self.offsets.try_reserve(1).map_err(|_| FULL)?;
        if self
            .pages
            .last()
            .is_none_or(|p| p.len() >= PAGE || p.len() + text.len() > PAGE)
        {
            let mut page = Vec::new();
            self.pages.try_reserve(1).map_err(|_| FULL)?;
            page.try_reserve_exact(text.len()).map_err(|_| FULL)?;
            self.reserved += page.capacity();
            self.pages.push(page);
        }
        let index = self.pages.len() - 1;
        let page = &mut self.pages[index];
        let cap = page.capacity();
        if page.len() + text.len() > cap {
            let target = (cap * 2).clamp(128, PAGE).max(page.len() + text.len());
            page.try_reserve_exact(target - page.len())
                .map_err(|_| FULL)?;
            self.reserved += page.capacity() - cap;
        }
        // Every two successive pages hold more than PAGE bytes together,
        // so the byte limit bounds the page index well below 2^16.
        self.offsets.push(((index << 16) | page.len()) as u32);
        page.extend_from_slice(text.as_bytes());
        self.length += text.len();
        Ok(())
    }
    pub fn intern(&mut self, text: &str) -> R<W> {
        let count = self.offsets.len();
        if text.len() == 1 && count >= 128 {
            return Ok(W::tagged(TEXT, text.as_bytes()[0] as usize));
        }
        if 3 * count >= 2 * self.slots.len() {
            let size = (self.slots.len() * 2).max(256);
            limited(size, 1 << 20)?;
            self.slots
                .try_reserve_exact(size - self.slots.len())
                .map_err(|_| FULL)?;
            self.slots.clear();
            self.slots.resize(size, 0);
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
                self.append(text)?;
                self.slots[j] = (count + 1) as u32;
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
    // Except for sealed tuples, headers store length, payload offset and capacity.
    // Maps keep insertion-ordered pairs and an open-addressed offset index.
    pub mem: Vec<W>,
    pub strings: Strings,
    pub external: Vec<V>,
    wide: Vec<i64>,
    pub globals: Vec<W>,
    pub limit: usize,
    pub threshold: usize,
}
// A logical budget cannot guarantee that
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
        (self.mem[x.at()].0 & !INLINE) as usize
    }
    fn inline_tuple(&self, x: W) -> bool {
        x.kind() == TUPLE && self.mem[x.at()].0 & INLINE != 0
    }
    fn base(&self, x: W) -> usize {
        if self.inline_tuple(x) {
            return x.at() + 1;
        }
        self.mem[x.at() + 1].0 as usize
    }
    fn cap(&self, x: W) -> usize {
        debug_assert!(!self.inline_tuple(x));
        self.mem[x.at() + 2].0 as usize
    }
    pub fn items(&self, x: W) -> &[W] {
        let at = self.base(x);
        &self.mem[at..at + self.len(x) * x.stride()]
    }
    pub fn items_mut(&mut self, x: W) -> &mut [W] {
        debug_assert!(!self.inline_tuple(x));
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
        // Keep the original logical limit, including room for collector scratch.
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
        let at = self.base(src) + start;
        // Only the final copy may seal a tuple. Bound the extra scan and
        // mark to one bitmap word of values, even for large sequences.
        if tag == TUPLE && len <= 31 && self.mem[at..at + len].iter().all(|v| v.kind() < LIST) {
            let i = self.mem.len();
            self.grow(i + 1 + len)?;
            self.mem[i] = W(INLINE | len as u32);
            self.mem.copy_within(at..at + len, i + 1);
            return Ok(W::tagged(TUPLE, i));
        }
        let x = self.make(tag, len)?;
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
            if x.kind() == TUPLE && self.items(x) == self.items(y) {
                // Word identity already implies equality for each child.
                return Ok(true);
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
                for &v in self.items(k) {
                    let hash = if v.is_int() || v.kind() == TEXT {
                        mix(v.0)
                    } else {
                        self.hash_key(v, depth + 1)?
                    };
                    h = (h ^ hash).wrapping_mul(1000003)
                }
                Ok(h ^ (h >> 17))
            }
            LIST | MAP | SET | RECORD | DEQUE | EXTERNAL => Err("TypeError: unhashable key".into()),
            _ if matches!(k, TRUE | FALSE) => Ok(mix(W::integer(k.int()? as i64)?.0)),
            _ => Ok(mix(k.0)),
        }
    }
    // The ordered pair storage alone bounds the 1-based entry index
    // below 2^24. Use the remaining byte to reject collisions before
    // following the index into a potentially cold tuple. Never accept
    // a hash match without comparing the keys.
    fn map_index(hash: usize, entry: usize) -> W {
        W((hash as u32 & !MASK) | (entry + 1) as u32)
    }
    fn bucket(&self, x: W, k: W, hash: usize, check: bool) -> R<(Option<usize>, usize)> {
        let cap = self.cap(x);
        let stride = x.stride();
        let base = self.base(x);
        let mut at = hash;
        if cap < 16 {
            for j in 0..self.len(x) {
                if self.eq(self.mem[base + j * stride], k, 0)? {
                    return Ok((Some(j), 0));
                }
            }
            return Ok((None, 0));
        }
        let mask = map_slots(cap) - 1;
        for _ in 0..2048 {
            let slot = base + cap * stride + (at & mask);
            let word = self.mem[slot].0;
            if word == 0 {
                return Ok((None, slot));
            }
            if check && (word ^ hash as u32) & !MASK == 0 {
                let j = (word & MASK) as usize - 1;
                if self.eq(self.mem[base + j * stride], k, 0)? {
                    return Ok((Some(j), slot));
                }
            }
            at = at.wrapping_add(1)
        }
        Err(FULL.into())
    }
    pub fn locate(&self, x: W, k: W) -> R<(Option<usize>, usize)> {
        if x.kind() == SET {
            return self.set_probe(x, k, self.set_hash(k, 0)?);
        }
        self.bucket(x, k, self.hash_key(k, 0)?, true)
    }
    fn expand(&mut self, x: W) -> R<()> {
        let n = self.len(x);
        let cap = if x.kind() == MAP && n >= 8 {
            map_slots(n + 1) / 4 * 3
        } else {
            (n * 2).max(4)
        };
        let old = self.base(x);
        let next = self.mem.len();
        let stride = x.stride();
        self.grow(next + x.size(cap))?;
        self.mem.copy_within(old..old + n * stride, next);
        self.mem[x.at() + 1] = W(next as u32);
        self.mem[x.at() + 2] = W(cap as u32);
        if x.kind() == MAP && cap >= 16 {
            for j in 0..n {
                let k = self.mem[next + j * stride];
                let hash = self.hash_key(k, 0)?;
                let slot = self.bucket(x, k, hash, false)?.1;
                self.mem[slot] = Self::map_index(hash, j)
            }
        }
        Ok(())
    }
    pub fn insert(&mut self, x: W, k: W, v: W) -> R<()> {
        if x.kind() == SET {
            return self.set_insert(x, k);
        }
        let hash = self.hash_key(k, 0)?;
        let (found, mut slot) = self.bucket(x, k, hash, true)?;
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
                slot = self.bucket(x, k, hash, false)?.1
            }
        }
        if slot != 0 {
            self.mem[slot] = Self::map_index(hash, n)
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

// One bit per old word. The rank of a marked word is its address after
// sliding. Headers and payloads can move separately: a growing container
// appends its new payload and a deque can drop a prefix.
#[derive(Clone, Default)]
struct Marks {
    bits: u32,
    before: u32,
}

impl Marks {
    fn mark(map: &mut [Self], mut pos: usize, mut n: usize) {
        while n != 0 {
            let bit = pos % 32;
            let take = n.min(32 - bit);
            map[pos / 32].bits |= (u32::MAX >> (32 - take)) << bit;
            pos += take;
            n -= take;
        }
    }

    fn rank(map: &[Self], pos: usize) -> u32 {
        let block = &map[pos / 32];
        block.before + (block.bits & ((1 << (pos % 32)) - 1)).count_ones()
    }
}

impl Store {
    pub fn collect(&mut self, regs: &mut [W], vm: &mut Vm<'_>) -> R<()> {
        vm.checkpoint()?;
        let limit = self.room().min(MASK as usize);
        // Include the one-past-end address of a zero-capacity payload.
        let blocks = self.mem.len() / 32 + 1;
        let mut map = Vec::new();
        map.try_reserve_exact(blocks).map_err(|_| FULL)?;
        map.resize(blocks, Marks::default());
        let mut objects = Vec::new();
        fn visit(heap: &Store, map: &mut [Marks], objects: &mut Vec<W>, x: W) -> R<()> {
            if x.kind() >= LIST {
                let i = x.at();
                if map[i / 32].bits & (1 << (i % 32)) == 0 {
                    // No child or internal offset to fix up. All references
                    // to this tuple are still relocated by their owners.
                    if heap.inline_tuple(x) {
                        Marks::mark(map, i, 1 + heap.len(x));
                        return Ok(());
                    }
                    objects.try_reserve(1).map_err(|_| FULL)?;
                    objects.push(x);
                    Marks::mark(map, i, 3);
                }
            }
            Ok(())
        }
        for &x in regs.iter().chain(&self.globals) {
            visit(self, &mut map, &mut objects, x)?;
        }
        let mut next = 0;
        while next < objects.len() {
            if next % 2048 == 0 {
                vm.checkpoint()?;
            }
            let x = objects[next];
            next += 1;
            Marks::mark(&mut map, self.base(x), x.size(self.cap(x)));
            // Trace only logical entries. Spare slots and raw hash indexes
            // move with their owner but must not keep old references alive.
            let mut has_refs = false;
            for (i, &child) in self.items(x).iter().enumerate() {
                if i % 8192 == 8191 {
                    vm.checkpoint()?;
                }
                if child.kind() >= LIST {
                    has_refs = true;
                    visit(self, &mut map, &mut objects, child)?;
                }
            }
            // Once scanned, the worklist needs only the header offset
            // for a leaf. Its payload contains no relocatable references.
            if !has_refs {
                objects[next - 1] = W(x.at() as u32);
            }
        }

        // Before the first hole, offsets are unchanged. Still relocate
        // references *in* that prefix, which may point into the suffix.
        let mut fixed = 0;
        let mut live = 0;
        for (i, block) in map.iter_mut().enumerate() {
            if i * 32 == live as usize {
                fixed = i * 32;
            }
            block.before = live;
            live += block.bits.count_ones();
        }
        if live as usize > limit {
            return Err(FULL.into());
        }
        // No further heap reservations or fallible reference discovery.
        // Interrupted relocation, like interrupted copying, terminates the
        // machine without exporting its roots.
        let relocate = |v: &mut W| {
            if v.kind() >= LIST && v.at() >= fixed {
                *v = W::tagged(v.kind(), Marks::rank(&map, v.at()) as usize);
            }
        };
        for (i, &x) in objects.iter().enumerate() {
            if i % 2048 == 0 {
                vm.checkpoint()?;
            }
            let base = self.base(x);
            if x.kind() >= LIST {
                let end = base + self.len(x) * x.stride();
                for (j, slot) in self.mem[base..end].iter_mut().enumerate() {
                    if j % 8192 == 8191 {
                        vm.checkpoint()?;
                    }
                    relocate(slot);
                }
            }
            if base >= fixed {
                self.mem[x.at() + 1] = W(Marks::rank(&map, base));
            }
        }
        for root in regs.iter_mut().chain(&mut self.globals) {
            relocate(root);
        }

        // Walk in old address order. A run's destination never crosses its
        // old end, so copy_within cannot overwrite a later source.
        for (i, block) in map.iter().enumerate() {
            if i % 256 == 0 {
                vm.checkpoint()?;
            }
            if i * 32 < fixed {
                continue;
            }
            let mut bits = block.bits;
            let mut dst = block.before as usize;
            while bits != 0 {
                let offset = bits.trailing_zeros();
                let n = (bits >> offset).trailing_ones();
                let start = i * 32 + offset as usize;
                self.mem.copy_within(start..start + n as usize, dst);
                dst += n as usize;
                bits &= !((u32::MAX >> (32 - n)) << offset);
            }
        }
        let live = live as usize;
        self.mem.truncate(live);
        self.threshold = live + ((limit - live) / 2).min(1024 * 1024);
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
    fn sealed_copies_move_with_no_interior_pointers() {
        let mut vm = Vm::new(Fs::default(), &|| false);
        for len in [0, 1, 2, 7, 30, 31, 32] {
            let mut heap = Store {
                limit: 1 << 20,
                ..Default::default()
            };
            let src = heap.from_slice(LIST, &vec![TRUE; len]).unwrap();
            let before = heap.mem.len();
            let key = heap.copy(TUPLE, src, 0, len).unwrap();
            assert_eq!(heap.mem.len() - before, len + if len <= 31 { 1 } else { 3 });
            heap.items_mut(src).fill(FALSE);
            let holder = heap.from_slice(LIST, &[key, key]).unwrap();
            let nested = heap.copy(TUPLE, holder, 0, 2).unwrap();
            assert!(!heap.inline_tuple(nested));
            let map = heap.make(MAP, 0).unwrap();
            heap.insert(map, key, nested).unwrap();
            let mut roots = [map];
            heap.collect(&mut roots, &mut vm).unwrap();
            let [key, nested] = heap.items(roots[0]) else {
                panic!()
            };
            assert_eq!(heap.items(*nested), [*key, *key]);
            assert_eq!(heap.items(*key), vec![TRUE; len]);
            let query = heap.from_slice(TUPLE, &vec![TRUE; len]).unwrap();
            assert_eq!(heap.locate(roots[0], query).unwrap().0, Some(0));
        }
    }

    #[test]
    fn colliding_tuple_keys_survive_growth_equality_and_relocation() {
        let mut heap = Store {
            limit: 1 << 20,
            ..Default::default()
        };
        // Force both the same home bucket and the same high byte.
        let tmp = heap.from_slice(TUPLE, &[NIL, TRUE]).unwrap();
        let mut seen = vec![None; 256 * 64];
        let mut pair = None;
        for i in 0..=seen.len() {
            let key = W::integer(i as i64).unwrap();
            heap.items_mut(tmp)[0] = key;
            let h = heap.hash_key(tmp, 0).unwrap() as u32;
            let slot = ((h >> 24) * 64 + (h & 63)) as usize;
            if let Some(first) = seen[slot].replace(key) {
                pair = Some([first, key]);
                break;
            }
        }
        let keys = pair.unwrap();
        let map = heap.make(MAP, 0).unwrap();
        for i in 0..32 {
            heap.insert(map, W::integer(i).unwrap(), NIL).unwrap();
        }
        for (value, key) in [FALSE, TRUE].into_iter().zip(keys) {
            let tuple = heap.from_slice(TUPLE, &[key, TRUE]).unwrap();
            heap.insert(map, tuple, value).unwrap();
        }
        let invalid = heap.from_slice(TUPLE, &[map]).unwrap();
        assert_eq!(
            heap.insert(map, invalid, NIL).unwrap_err().kind(),
            "TypeError"
        );
        let mut roots = [map];
        let mut vm = Vm::new(Fs::default(), &|| false);
        for n in [32, 100] {
            for i in 32..n {
                heap.insert(roots[0], W::integer(i).unwrap(), NIL).unwrap();
            }
            heap.collect(&mut roots, &mut vm).unwrap();
            let map = roots[0];
            for (j, key) in keys.into_iter().enumerate() {
                let tuple = heap
                    .from_slice(TUPLE, &[key, W::integer(1).unwrap()])
                    .unwrap();
                let index = heap.locate(map, tuple).unwrap().0.unwrap();
                assert_eq!(index, 32 + j);
                assert_eq!(heap.items(map)[index * 2 + 1], [FALSE, TRUE][j]);
                heap.insert(map, tuple, [FALSE, TRUE][j]).unwrap();
                assert_eq!(heap.len(map), n as usize + 2);
                let original = heap.items(map)[2 * index];
                assert_eq!(heap.items(original), [key, TRUE]);
            }
        }
    }

    #[test]
    fn stationary_prefix_still_relocates_its_children_and_failure_preserves_the_map() {
        let mut heap = Store {
            limit: 1 << 20,
            ..Default::default()
        };
        let prefix = heap.make(LIST, 61).unwrap();
        heap.make(LIST, 17).unwrap();
        let child = heap.from_slice(TUPLE, &[NIL, TRUE]).unwrap();
        heap.items_mut(prefix).fill(child);
        let mut roots = [prefix, child];
        let mut vm = Vm::new(Fs::default(), &|| false);
        heap.collect(&mut roots, &mut vm).unwrap();
        assert_eq!(roots[0], prefix);
        assert_eq!(roots[1].at(), 64);
        assert_eq!(heap.items(prefix), [roots[1]; 61]);
        assert_eq!(heap.items(roots[1]), [NIL, TRUE]);

        let map = heap.make(MAP, 0).unwrap();
        for i in 0..24 {
            heap.insert(map, W::integer(i).unwrap(), prefix).unwrap();
        }
        let before = heap.mem.clone();
        heap.limit = heap.mem.len() * 8;
        assert_eq!(heap.insert(map, NIL, TRUE), Err(FULL.into()));
        assert_eq!(heap.mem, before);
        assert_eq!(heap.locate(map, NIL).unwrap().0, None);
        assert_eq!(
            heap.locate(map, W::integer(23).unwrap()).unwrap().0,
            Some(23)
        );
    }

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

    #[test]
    fn compaction_reuses_storage_and_preserves_detached_payloads() {
        let mut heap = Store {
            limit: 1 << 20,
            ..Default::default()
        };
        let mut vm = Vm::new(Fs::default(), &|| false);
        let mut roots = [NIL; 4];
        for gap in 0..32 {
            heap.make(TUPLE, gap).unwrap();
            let map = heap.make(MAP, 0).unwrap();
            let queue = heap.make(DEQUE, 0).unwrap();
            let set = heap.make(SET, 0).unwrap();
            let child = heap.from_slice(LIST, &[map, queue, set]).unwrap();
            for i in 0..65 {
                heap.make(TUPLE, i % 11).unwrap();
                heap.insert(map, W::integer(i as i64).unwrap(), child)
                    .unwrap();
                heap.push(queue, child).unwrap();
                heap.set_insert(set, W::integer(i as i64).unwrap()).unwrap();
            }
            for _ in 0..19 {
                heap.pop(queue, true).unwrap();
            }
            let slots = heap.slots(set).to_vec();
            roots.copy_from_slice(&[map, child, queue, set]);
            let storage = heap.mem.as_ptr();
            heap.collect(&mut roots, &mut vm).unwrap();
            assert_eq!(heap.mem.as_ptr(), storage);
            let [map, child, queue, set] = roots;
            assert_eq!(heap.items(child), [map, queue, set]);
            assert_eq!(heap.items(queue), [child; 46]);
            assert_eq!(heap.slots(set), slots);
            for i in 0..65 {
                let key = W::integer(i).unwrap();
                let entry = heap.locate(map, key).unwrap().0.unwrap();
                assert_eq!(heap.items(map)[2 * entry + 1], child);
            }
            heap.push(queue, map).unwrap();
            assert_eq!(heap.items(queue)[46], map);
        }
    }

    #[test]
    fn cancellation_before_relocation_keeps_every_root_and_word() {
        let mut heap = Store {
            limit: 1 << 20,
            ..Default::default()
        };
        heap.make(LIST, 5).unwrap();
        let list = heap.from_slice(LIST, &[TRUE, NIL]).unwrap();
        heap.globals.push(list);
        let mut regs = [list];
        let before = heap.mem.clone();
        let mut vm = Vm::new(Fs::default(), &|| true);
        assert_eq!(
            heap.collect(&mut regs, &mut vm).unwrap_err().kind(),
            "KeyboardInterrupt"
        );
        assert_eq!(heap.mem, before);
        assert_eq!(regs, [list]);
        assert_eq!(heap.globals, [list]);
    }

    #[test]
    fn interned_text_survives_page_boundaries_and_rehash() {
        let mut strings = Strings::default();
        strings.ascii().unwrap();
        let fill = "x".repeat((1 << 16) - 128);
        let large = "界".repeat(30000);
        let texts = [fill.as_str(), "", "é", &large, "last"];
        let keys = texts.map(|s| strings.intern(s).unwrap());
        for i in 0..2048 {
            strings.intern(&i.to_string()).unwrap();
        }
        for (key, text) in keys.into_iter().zip(texts) {
            assert_eq!(strings.get(key), text);
            assert_eq!(strings.intern(text).unwrap(), key);
        }
        assert_eq!(
            strings.reserved,
            strings.pages.iter().map(Vec::capacity).sum::<usize>()
        );
        assert_eq!(
            strings.length,
            strings.pages.iter().map(Vec::len).sum::<usize>()
        );
    }
}
