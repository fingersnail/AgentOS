//! Insertion order belongs to the entries. The ordered index only contains
//! offsets, so growing it never copies a string or retains an arena object.
use super::*;
use core::cmp::Ordering;

const SMALL: usize = 16;

pub(crate) trait Entry {
    fn key(&self) -> &V;
}
impl Entry for V {
    fn key(&self) -> &V {
        self
    }
}
impl Entry for (V, V) {
    fn key(&self) -> &V {
        &self.0
    }
}

pub(crate) struct Table<T> {
    pub entries: Vec<T>,
    pub(super) order: Vec<u32>,
}
impl<T> core::ops::Deref for Table<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.entries
    }
}
impl<'a, T> IntoIterator for &'a Table<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

// These immutable key domains have a total order consistent with Python
// equality. Arbitrary objects (including mixed numeric types) use equal().
enum Key<'a> {
    Text(&'a str),
    Row(&'a [V]),
}
impl<'a> Key<'a> {
    fn of(vm: &'a Vm<'_>, v: &'a V) -> Option<Self> {
        match v {
            S(s) => Some(Self::Text(s)),
            Obj(i)
                if let Seq('(', row) = &vm.arena[*i]
                    && row.iter().all(|v| matches!(v, S(_))) =>
            {
                Some(Self::Row(row))
            }
            _ => None,
        }
    }
    fn cmp(&self, rhs: &Self) -> Ordering {
        match (self, rhs) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Text(_), _) => Ordering::Less,
            (_, Self::Text(_)) => Ordering::Greater,
            (Self::Row(a), Self::Row(b)) => {
                for (x, y) in a.iter().zip(*b) {
                    let (S(x), S(y)) = (x, y) else { unreachable!() };
                    let ord = x.cmp(y);
                    if !ord.is_eq() {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
        }
    }
}

pub(crate) enum Slot {
    Found(usize),
    Vacant(Option<usize>),
}
impl Slot {
    pub fn found(self) -> Option<usize> {
        match self {
            Self::Found(i) => Some(i),
            Self::Vacant(_) => None,
        }
    }
}

impl<T: Entry> Table<T> {
    pub fn new(entries: Vec<T>) -> Self {
        Self {
            entries,
            order: Vec::new(),
        }
    }
    pub fn locate(&self, vm: &Vm<'_>, k: &V) -> R<Slot> {
        self.search(vm, k, 0)
    }
    pub fn search(&self, vm: &Vm<'_>, k: &V, depth: usize) -> R<Slot> {
        if !self.order.is_empty()
            && let Some(key) = Key::of(vm, k)
        {
            return Ok(
                match self
                    .order
                    .binary_search_by(|&i| Key::of(vm, self[i as usize].key()).unwrap().cmp(&key))
                {
                    Ok(j) => Slot::Found(self.order[j] as usize),
                    Err(j) => Slot::Vacant(Some(j)),
                },
            );
        }
        for (i, v) in self.iter().enumerate() {
            if vm.equal(v.key(), k, depth)? {
                return Ok(Slot::Found(i));
            }
        }
        Ok(Slot::Vacant(None))
    }
    // Bulk-loaded records and incremental inserts share the same index.
    pub(super) fn initial_order(&self, vm: &Vm<'_>) -> Vec<u32> {
        if self.len() < SMALL || !self.iter().all(|v| Key::of(vm, v.key()).is_some()) {
            return Vec::new();
        }
        let key = |i: u32| Key::of(vm, self.entries[i as usize].key()).unwrap();
        let mut order: Vec<_> = (0..self.len() as u32).collect();
        order.sort_unstable_by(|&i, &j| key(i).cmp(&key(j)));
        // A bulk decoder may have supplied duplicate fields. Keep its
        // existing first-match semantics until it resolves those fields.
        if !order.windows(2).any(|p| key(p[0]).cmp(&key(p[1])).is_eq()) {
            order
        } else {
            Vec::new()
        }
    }
    pub fn append(&mut self, pos: Option<usize>, value: T) {
        if let Some(pos) = pos {
            self.order.insert(pos, self.entries.len() as u32);
        } else {
            self.order.clear();
        }
        self.entries.push(value);
    }
}

impl Vm<'_> {
    pub fn map(&mut self, entries: Vec<(V, V)>) -> R<V> {
        self.alloc(Map(Table::new(entries)))
    }
    pub fn add_to_set(&mut self, id: usize, value: V) -> R<()> {
        let Set(set) = &self.arena[id] else {
            unreachable!()
        };
        let Slot::Vacant(pos) = set.locate(self, &value)? else {
            self.inserted(id, &value, false);
            return Ok(());
        };
        limited(set.len() + 1, ITEMS)?;
        self.charge(64)?;
        let Set(set) = &mut self.arena[id] else {
            unreachable!()
        };
        set.append(pos, value);
        self.promote_table(id);
        if self.audit.is_some()
            && let Set(set) = &self.arena[id]
        {
            self.inserted(id, set.last().unwrap(), true);
        }
        Ok(())
    }
    pub(crate) fn promote_table(&mut self, id: usize) {
        let order = match &self.arena[id] {
            Set(s) if s.len() == SMALL => s.initial_order(self),
            Map(m) if m.len() == SMALL => m.initial_order(self),
            _ => return,
        };
        match &mut self.arena[id] {
            Set(s) => s.order = order,
            Map(m) => m.order = order,
            _ => unreachable!(),
        }
    }
}
