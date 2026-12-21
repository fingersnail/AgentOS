//! A set iterates occupied slots. Dense values are stable under table growth,
//! and dictionaries have a separate insertion-ordered representation.
//! Probe, integer/tuple hash and growth rules target 64-bit CPython 3.12.
use super::*;
use syntax::Operand;

pub(super) const MIN: usize = 8;
pub(super) const DEAD: u32 = u32::MAX;
pub(super) const NONE: u64 = 0xfca86420;
const MODULUS: u64 = (1 << 61) - 1;

fn signed(magnitude: u64, negative: bool) -> u64 {
    match (negative, magnitude) {
        (true, 1) => u64::MAX - 1,
        (true, n) => n.wrapping_neg(),
        _ => magnitude,
    }
}
pub(super) fn integer(n: i64) -> u64 {
    signed(n.unsigned_abs() % MODULUS, n < 0)
}
fn float(n: f64) -> u64 {
    // A power of two modulo 2^61-1 is a rotation of the significand.
    if !n.is_finite() {
        return signed(if n.is_nan() { 0 } else { 314159 }, n.is_sign_negative());
    }
    let bits = n.to_bits();
    let exp = ((bits >> 52) & 2047) as i32;
    let sig = (bits & ((1 << 52) - 1)) | (u64::from(exp != 0) << 52);
    let shift = (exp.max(1) - 1023 - 52).rem_euclid(61);
    signed(
        ((sig << shift) & MODULUS) | (sig >> (61 - shift)),
        n.is_sign_negative(),
    )
}
// Text has no portable CPython slot order across interpreter secrets.
// Use the same local content hash in both native execution engines.
pub(super) fn text(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100000001b3)
    })
}
pub(super) fn tuple(parts: impl ExactSizeIterator<Item = R<u64>>) -> R<u64> {
    const SEED: u64 = 2870177450012600261;
    let finish = parts.len() as u64 ^ (SEED ^ 3527539);
    let mut h = SEED;
    for part in parts {
        h = h
            .wrapping_add(part?.wrapping_mul(14029467366897019727))
            .rotate_left(31)
            .wrapping_mul(11400714785074694791);
    }
    Ok(match h.wrapping_add(finish) {
        u64::MAX => 1546275796,
        n => n,
    })
}
fn hash(vm: &Vm<'_>, k: &V, depth: u8) -> R<u64> {
    if depth > 48 {
        return Err("RecursionError: set key".into());
    }
    Ok(match k {
        I(n) | Npi(n) => integer(*n),
        B(b) => u64::from(*b),
        Nil => NONE,
        F(n) | Npf(n) => float(*n),
        S(s) | Path(s) => text(s.as_bytes()),
        Bytes(b) => text(b),
        Obj(i) => match &vm.arena[*i] {
            Seq('(', xs) => tuple(xs.iter().map(|v| hash(vm, v, depth + 1)))?,
            Seq(..) | Map(_) | Set(_) | Deque(_) => return Err("TypeError: unhashable type".into()),
            // Other objects are compared by the VM, never by a raw address.
            _ => 0,
        },
        Numeric(_) => return Err("TypeError: unhashable type: 'numpy.ndarray'".into()),
        _ => 0,
    })
}

// Slot words contain 1-based entry numbers. Remember the last deleted slot,
// but don't reuse it until the rest of the probe rules out a duplicate.
pub(super) fn probe(
    h: u64,
    size: usize,
    mut slot: impl FnMut(usize) -> u32,
    mut same: impl FnMut(usize) -> R<bool>,
) -> R<(Option<usize>, usize)> {
    debug_assert!(size >= MIN && size.is_power_of_two());
    let mask = size - 1;
    let mut start = h as usize & mask;
    let mut perturb = h;
    let mut free = None;
    loop {
        let end = if start + 9 <= mask { start + 9 } else { start };
        for i in start..=end {
            match slot(i) {
                0 => return Ok((None, free.unwrap_or(i))),
                DEAD => free = Some(i),
                word => {
                    let j = word as usize - 1;
                    if same(j)? {
                        return Ok((Some(j), i));
                    }
                }
            }
        }
        perturb >>= 5;
        start = (start * 5 + 1).wrapping_add(perturb as usize) & mask;
    }
}
pub(super) fn full(fill: usize, size: usize) -> bool {
    fill * 5 >= (size - 1) * 3
}
pub(super) fn capacity(minimum: usize) -> usize {
    (minimum + 1).next_power_of_two().max(MIN)
}
pub(super) fn growth(used: usize) -> usize {
    capacity(used * if used > 50000 { 2 } else { 4 })
}
pub(super) fn live(word: u32) -> bool {
    word != 0 && word != DEAD
}
fn vacant(slots: &[u32], hash: u64) -> usize {
    probe(hash, slots.len(), |i| slots[i], |_| Ok(false))
        .unwrap()
        .1
}
fn relocated(old: impl Iterator<Item = u32>, size: usize, hash: impl Fn(usize) -> u64) -> Vec<u32> {
    let mut out = vec![0; size];
    for word in old.filter(|w| live(*w)) {
        let pos = vacant(&out, hash(word as usize - 1));
        out[pos] = word;
    }
    out
}

fn constant(x: &E) -> bool {
    fn operand(x: &Operand) -> bool {
        match x {
            Operand::Expr(e) => constant(e),
            Operand::Name(_) => false,
            _ => true,
        }
    }
    match x {
        E::Atom(n) => {
            matches!(n.as_str(), "True" | "False" | "None")
                || n.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        }
        E::Bytes(_) | E::Text(_) => true,
        E::Collect('(', xs) => xs.iter().all(|v| constant(v)),
        E::Unary(op, x) if matches!(op.as_str(), "-" | "+" | "~" | "not") => constant(x),
        E::Arithmetic(op, x, y) if matches!(op.as_str(), "+" | "-" | "*" | "/" | "//" | "%") => {
            operand(x) && operand(y)
        }
        _ => false,
    }
}
pub(super) fn folded(xs: &[Ex]) -> bool {
    xs.len() >= 3 && xs.iter().all(|e| constant(e))
}

// The compiler interns constant set displays as frozensets, recursively
// rebuilding the constant in slot order. SET_UPDATE then merges this into
// an empty mutable set. Neither pass preserves source insertion order.
pub(super) fn literal(
    first: impl Iterator<Item = u32>,
    used: usize,
    hash: impl Fn(usize) -> u64,
) -> Vec<u32> {
    let mut pool = vec![0; MIN];
    for (i, word) in first.filter(|w| live(*w)).enumerate() {
        let p = vacant(&pool, hash(word as usize - 1));
        pool[p] = word;
        if full(i + 1, pool.len()) {
            pool = relocated(pool.into_iter(), growth(i + 1), &hash);
        }
    }
    let size = if full(used, MIN) {
        capacity(used * 2)
    } else {
        MIN
    };
    if size == pool.len() {
        pool
    } else {
        relocated(pool.into_iter(), size, hash)
    }
}

#[derive(Default)]
pub(crate) struct Members {
    pub(super) entries: Vec<(u64, V)>,
    pub(super) slots: Vec<u32>,
    pub(super) fill: usize,
    pub(super) finger: usize,
}
impl Members {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) fn cost(&self) -> usize {
        self.entries.capacity() * core::mem::size_of::<(u64, V)>() + self.slots.capacity() * 4
    }
    pub fn iter(&self) -> impl Iterator<Item = &V> {
        self.slots
            .iter()
            .filter(|&&w| live(w))
            .map(|&w| &self.entries[w as usize - 1].1)
    }
    pub(crate) fn next(&self, size: usize, pos: &mut usize) -> R<Option<V>> {
        if *pos == usize::MAX {
            return Ok(None);
        }
        if self.len() != size || *pos == usize::MAX - 1 {
            *pos = usize::MAX - 1;
            return Err("RuntimeError: Set changed size during iteration".into());
        }
        while *pos < self.slots.len() {
            let w = self.slots[*pos];
            *pos += 1;
            if live(w) {
                return Ok(Some(self.entries[w as usize - 1].1.clone()));
            }
        }
        *pos = usize::MAX;
        Ok(None)
    }
    pub(crate) fn advance(&self, size: usize, pos: &core::cell::Cell<usize>) -> R<Option<V>> {
        let mut cursor = pos.get();
        let result = self.next(size, &mut cursor);
        pos.set(cursor);
        result
    }
    fn find(&self, vm: &Vm<'_>, x: &V, h: u64, depth: usize) -> R<(Option<usize>, usize)> {
        if self.slots.is_empty() {
            return Ok((None, h as usize & (MIN - 1)));
        }
        probe(
            h,
            self.slots.len(),
            |p| self.slots[p],
            |i| {
                let (other, k) = &self.entries[i];
                if *other == h {
                    vm.equal(k, x, depth)
                } else {
                    Ok(false)
                }
            },
        )
    }
    pub fn contains(&self, vm: &Vm<'_>, x: &V, depth: usize) -> R<bool> {
        Ok(self.find(vm, x, hash(vm, x, 0)?, depth)?.0.is_some())
    }
    fn delete(&mut self, pos: usize) -> V {
        let index = self.slots[pos] as usize - 1;
        self.slots[pos] = DEAD;
        let (_, value) = self.entries.swap_remove(index);
        if index < self.len() {
            let end = self.len();
            let (_, moved) = probe(
                self.entries[index].0,
                self.slots.len(),
                |p| self.slots[p],
                |i| Ok(i == end),
            )
            .unwrap();
            self.slots[moved] = index as u32 + 1;
        }
        value
    }
}

impl Vm<'_> {
    fn members(&self, id: usize) -> &Members {
        let Set(s) = &self.arena[id] else {
            unreachable!()
        };
        s
    }
    fn members_mut(&mut self, id: usize) -> &mut Members {
        let Set(s) = &mut self.arena[id] else {
            unreachable!()
        };
        s
    }
    // Reserve the full replacement while its predecessor is still alive.
    // Reclaim only the old buffers and give the collector the new live cost.
    fn resize_members(
        &mut self,
        id: usize,
        needed: usize,
        size: Option<usize>,
        pending: Option<(usize, u64)>,
    ) -> R<()> {
        let s = self.members(id);
        let grow = needed > s.entries.capacity();
        if !grow && size.is_none() {
            return Ok(());
        }
        let cap = needed.next_power_of_two().max(4);
        let cost = if grow {
            cap * core::mem::size_of::<(u64, V)>()
        } else {
            0
        };
        let extra = cost + size.unwrap_or(0) * 4;
        if s.len() >= 1024 {
            self.checkpoint()?
        }
        self.charge(extra)?;
        let s = self.members_mut(id);
        let old = s.cost();
        if grow && s.entries.try_reserve_exact(cap - s.len()).is_err() {
            self.budget += extra;
            return Err("MemoryError: set entries".into());
        }
        if let Some(size) = size {
            // Include the pending key at its old-table position. Reinserting
            // it last changes the result for clusters spanning a resize.
            if let Some((pos, _)) = pending {
                s.slots[pos] = needed as u32;
            }
            s.slots = relocated(s.slots.iter().copied(), size, |i| {
                if i < s.len() {
                    s.entries[i].0
                } else {
                    pending.unwrap().1
                }
            });
            s.fill = s.len() + usize::from(pending.is_some());
        }
        let new = s.cost();
        self.budget += extra + old - new;
        self.recycler.replace_charge(id, 128 + new);
        Ok(())
    }
    pub fn add_to_set(&mut self, id: usize, x: V) -> R<()> {
        let h = hash(self, &x, 0)?;
        let s = self.members(id);
        let (found, pos) = s.find(self, &x, h, 0)?;
        if found.is_some() {
            self.inserted(id, &x, false);
            return Ok(());
        }
        let n = s.len() + 1;
        limited(n, ITEMS)?;
        let empty = s.slots.is_empty();
        let new_slot = empty || s.slots[pos] == 0;
        let grow = new_slot && full(s.fill + 1, s.slots.len().max(MIN));
        if grow {
            self.resize_members(id, n, Some(growth(n)), Some((pos, h)))?
        } else {
            self.resize_members(id, n, empty.then_some(MIN), None)?
        }
        let s = self.members_mut(id);
        if !grow {
            s.slots[pos] = n as u32;
            s.fill += usize::from(new_slot);
        }
        s.entries.push((h, x));
        if self.audit.is_some() {
            self.inserted(id, &self.members(id).entries[n - 1].1, true)
        }
        Ok(())
    }
    pub(crate) fn build_set(&mut self, values: Vec<V>, fold: bool) -> R<V> {
        let out = self.alloc(Set(Members::default()))?;
        let id = out.id()?;
        for (i, x) in values.into_iter().enumerate() {
            if i != 0 && i % 1024 == 0 {
                self.checkpoint()?
            }
            self.add_to_set(id, x)?;
        }
        if fold {
            let scratch = self.members(id).slots.len() * 8;
            self.charge(scratch)?;
            let s = self.members_mut(id);
            let old = s.cost();
            s.slots = literal(s.slots.iter().copied(), s.len(), |i| s.entries[i].0);
            let new = s.cost();
            self.budget += scratch + old - new;
            self.recycler.replace_charge(id, 128 + new);
        }
        Ok(out)
    }
    pub(crate) fn copy_set(&mut self, from: usize) -> R<V> {
        let out = self.alloc(Set(Members::default()))?;
        self.update_set(out.id()?, &Obj(from), false)?;
        Ok(out)
    }
    pub(crate) fn update_set(&mut self, id: usize, source: &V, tick: bool) -> R<()> {
        if !tick && source == &Obj(id) {
            return Ok(());
        }
        let n = match source {
            Obj(i) => match &self.arena[*i] {
                Set(s) => s.len(),
                Map(m) => m.len(),
                _ => 0,
            },
            _ => 0,
        };
        if n > 0 {
            let s = self.members(id);
            if full(s.fill + n, s.slots.len().max(MIN)) {
                let size = capacity((s.len() + n) * 2);
                self.resize_members(id, s.len(), Some(size), None)?;
            }
            if let Obj(i) = source
                && let Set(other) = &self.arena[*i]
                && self.members(id).fill == 0
                && other.len() == other.fill
                && other.slots.len() == self.members(id).slots.len().max(MIN)
            {
                self.resize_members(
                    id,
                    n,
                    self.members(id).slots.is_empty().then_some(MIN),
                    None,
                )?;
                for p in 0..self.members(*i).slots.len() {
                    let source = self.members(*i);
                    let word = source.slots[p];
                    if !live(word) {
                        continue;
                    }
                    let (h, x) = source.entries[word as usize - 1].clone();
                    if tick {
                        self.tick()?
                    }
                    let dest = self.members_mut(id);
                    dest.entries.push((h, x));
                    dest.fill += 1;
                    let index = dest.len();
                    dest.slots[p] = index as u32;
                    if self.audit.is_some() {
                        self.inserted(id, &self.members(id).entries[index - 1].1, true)
                    }
                }
                return Ok(());
            }
        }
        if let Obj(from) = source
            && let Set(other) = &self.arena[*from]
        {
            for i in 0..other.slots.len() {
                let s = self.members(*from);
                let word = s.slots[i];
                if !live(word) {
                    continue;
                }
                let x = s.entries[word as usize - 1].1.clone();
                if tick {
                    self.tick()?
                } else if i % 1024 == 0 {
                    self.checkpoint()?
                }
                self.add_to_set(id, x)?;
            }
        } else {
            for (i, x) in self.items(source)?.into_iter().enumerate() {
                if i % 1024 == 1023 {
                    self.checkpoint()?
                }
                self.add_to_set(id, x)?;
            }
        }
        Ok(())
    }
    pub(crate) fn set_method(&mut self, id: usize, name: &str, arg: Option<&V>) -> R<V> {
        let s = self.members(id);
        match name {
            "clear" => {
                let cost = s.cost();
                *self.members_mut(id) = Members::default();
                self.budget += cost;
                self.recycler.replace_charge(id, 128);
            }
            "pop" => {
                if s.is_empty() {
                    return Err("KeyError: pop from an empty set".into());
                }
                let s = self.members_mut(id);
                let mask = s.slots.len() - 1;
                let mut p = s.finger & mask;
                while !live(s.slots[p]) {
                    p = (p + 1) & mask
                }
                s.finger = p + 1;
                return Ok(s.delete(p));
            }
            "remove" | "discard" => {
                let k = arg.unwrap();
                let (found, p) = s.find(self, k, hash(self, k, 0)?, 0)?;
                if found.is_some() {
                    self.members_mut(id).delete(p);
                } else if name == "remove" {
                    return Err(format!("KeyError: {}", self.show(k, true)?).into());
                }
            }
            _ => unreachable!(),
        }
        Ok(Nil)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn set_slot_budget_tombstones_and_rebuilds() {
        let mut vm = Vm::new(Fs::default(), &|| false);
        let id = vm.build_set(vec![], false).unwrap().id().unwrap();
        let start = vm.budget;
        let mut next = 0;
        for (len, slots) in [
            (4, 8),
            (5, 32),
            (18, 32),
            (19, 128),
            (77, 512),
            (307, 2048),
            (1229, 8192),
            (4915, 32768),
            (19661, 131072),
            (65536, 131072),
        ] {
            while next < len {
                vm.add_to_set(id, I(next as i64)).unwrap();
                next += 1;
            }
            let s = vm.members(id);
            assert_eq!(s.slots.len(), slots);
            assert_eq!(s.len(), len);
            assert_eq!(s.cost(), start - vm.budget);
            assert_eq!(s.iter().count(), len);
        }
        assert!(vm.add_to_set(id, I(next as i64)).is_err());
        let cost = vm.members(id).cost();
        vm.add_to_set(id, I(6)).unwrap();
        vm.set_method(id, "discard", Some(&I(6))).unwrap();
        assert_eq!(vm.members(id).fill, ITEMS);
        vm.add_to_set(id, I(6)).unwrap();
        assert_eq!(vm.members(id).fill, ITEMS);
        assert_eq!(vm.members(id).cost(), cost);
        vm.set_method(id, "clear", None).unwrap();
        assert_eq!(vm.budget, start);
    }

    #[test]
    fn set_failed_resize_is_atomic() {
        let mut vm = Vm::new(Fs::default(), &|| false);
        let id = vm
            .build_set(vec![I(0), I(8), I(16), I(24)], false)
            .unwrap()
            .id()
            .unwrap();
        let slots = vm.members(id).slots.clone();
        let budget = vm.budget;
        let peak = 8 * core::mem::size_of::<(u64, V)>() + 32 * 4;
        vm.budget = peak - 1;
        assert!(vm.add_to_set(id, I(32)).is_err());
        assert_eq!(vm.members(id).slots, slots);
        assert_eq!(vm.members(id).len(), 4);
        vm.budget = peak;
        vm.add_to_set(id, I(32)).unwrap();
        assert_eq!(vm.members(id).len(), 5);
        assert!(budget > peak);
    }
    #[test]
    fn set_bulk_build_checks_cancellation() {
        let mut vm = Vm::new(Fs::default(), &|| true);
        let e = vm.build_set((0..2048).map(I).collect(), false).unwrap_err();
        assert!(format!("{e:?}").contains("KeyboardInterrupt"));
    }
}
