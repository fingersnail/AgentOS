//! Recycle temporary container slots at synchronous loop boundaries.
//!
//! A Rust caller can hold VM values outside the Python scopes. Pin the whole
//! prefix that existed at loop entry, including any later reuse within that
//! prefix. At the back edge the body and its Rust temporaries have gone away.
//! The loop iterator was made before the checkpoint. Follow references from
//! pinned objects as well, since an old container may have acquired new items.
//! This never moves a live object or changes its id.
use super::*;

const INTERVAL: u64 = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Recycler {
    charges: Vec<usize>,
    free: Vec<usize>,
    allocated: u64,
    last: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Boundary {
    prefix: usize,
    start: u64,
}

impl Recycler {
    pub(super) fn replace_charge(&mut self, id: usize, charge: usize) -> usize {
        core::mem::replace(&mut self.charges[id], charge)
    }

    pub(super) fn boundary(&self) -> Boundary {
        Boundary {
            prefix: self.charges.len(),
            start: self.allocated,
        }
    }

    pub(super) fn insert(
        &mut self,
        arena: &mut Vec<Object>,
        object: Object,
        charge: usize,
    ) -> usize {
        self.allocated += charge as u64;
        if let Some(id) = self.free.pop() {
            debug_assert!(matches!(arena[id], Vacant));
            arena[id] = object;
            self.charges[id] = charge;
            id
        } else {
            self.charges.push(charge);
            arena.push(object);
            arena.len() - 1
        }
    }
}

struct Mark {
    live: Vec<bool>,
    todo: Vec<usize>,
}

impl Mark {
    fn id(&mut self, id: usize) {
        if !self.live[id] {
            self.live[id] = true;
            self.todo.push(id);
        }
    }
    fn value(&mut self, mut v: &V) {
        while let Method(receiver, _) = v {
            v = receiver;
        }
        match v {
            Exc(Exception::Called(p, _)) => self.value(&p.args),
            Obj(i) => self.id(*i),
            Bound(i, f) => {
                self.id(*i);
                self.id(*f);
            }
            Numeric(_) | Npi(_) | Npf(_) | Dtype(_) | OGrid | Stamp(_) | Delta(_) | Range(_)
            | Nil | B(_) | I(_) | Fraction(..) | Decimal(_) | F(_) | S(_) | Path(_) | Bytes(_)
            | Module(_) | Builtin(_) | Exc(_) | Slice(..) | Isolated => {}
            Method(..) => unreachable!(),
        }
    }
    fn values<'a>(&mut self, values: impl IntoIterator<Item = &'a V>) {
        for v in values {
            self.value(v);
        }
    }
    fn iterator(&mut self, values: &tasks::Values) {
        use tasks::Values;
        match values {
            Values::Observed(_, inner) => self.iterator(inner),
            Values::Snapshot(items) => self.values(items.as_slice()),
            Values::RangeIter(i)
            | Values::Set(i, ..)
            | Values::Sequence(i, _)
            | Values::Until(i)
            | Values::Suspended(i)
            | Values::Enumerate(i)
            | Values::Iter(i) => self.id(*i),
            Values::Span(..) => {}
        }
    }
    fn edges(&mut self, object: &Object) {
        match object {
            Seq(_, items) | Groups(items) | Iter(items, _) => self.values(items),
            Deque(items) => self.values(items),
            SetIter(id, ..) => self.id(*id),
            Set(items) => self.values(items.iter()),
            Completed(p) | Future(Some(Err(Exception::Called(p, _)))) => self.value(&p.args),
            Future(Some(Ok(value))) => self.value(value),
            Map(items) => {
                for (k, v) in items {
                    self.value(k);
                    self.value(v);
                }
            }
            Instance(class, attrs) => {
                self.id(*class);
                self.values(attrs.values());
            }
            Function(f) => self.values(f.args.iter().filter_map(|(_, v)| v.as_ref())),
            CsvWriter(v, _) => self.value(v),
            Until(Some(pair)) => {
                self.value(&pair.0);
                self.value(&pair.1);
            }
            Enumerate(Some(values), _) => self.iterator(values),
            // All scopes are roots, including function and class scopes.
            Class(..)
            | File { .. }
            | Hash(_)
            | Pattern(_)
            | RangeIter(..)
            | Until(None)
            | Enumerate(None, _)
            | Generator(None, true)
            | Vacant => {}
            _ => unreachable!("opaque object checked before marking"),
        }
    }
}

impl Vm<'_> {
    pub(super) fn recycle(&mut self, boundary: Boundary) -> R<()> {
        let r = &mut self.recycler;
        if r.allocated - r.last.max(boundary.start) < INTERVAL {
            return Ok(());
        }
        r.last = r.allocated;
        // Suspended frames, task queues and extension objects may retain
        // handles outside ordinary Python containers. Leave the arena intact
        // in their presence. An exhausted generator no longer owns a frame.
        if self.arena.iter().any(|o| {
            !matches!(
                o,
                Seq(..)
                    | Map(_)
                    | Set(_)
                    | Completed(_)
                    | Future(_)
                    | Executor { closed: true, .. }
                    | Instance(..)
                    | Function(_)
                    | Class(..)
                    | File { .. }
                    | Groups(_)
                    | Iter(..)
                    | SetIter(..)
                    | RangeIter(..)
                    | Until(_)
                    | Enumerate(..)
                    | CsvWriter(..)
                    | Deque(_)
                    | Generator(None, true)
                    | Hash(_)
                    | Pattern(_)
                    | Vacant
            )
        }) {
            return Ok(());
        }

        let mut mark = Mark {
            live: vec![false; self.arena.len()],
            todo: Vec::new(),
        };
        for (i, obj) in self.arena.iter().enumerate() {
            if i < boundary.prefix || matches!(obj, File { closed: false, .. }) {
                mark.id(i);
            }
        }
        for scope in &self.scopes {
            mark.values(scope.vars.values());
        }
        for (&key, factory) in &self.factories {
            mark.id(key);
            mark.value(factory);
        }
        mark.value(&self.search);
        mark.value(&self.argv);
        if let Some(Exception::Called(p, _)) = &self.exc {
            mark.value(&p.args);
        }
        let mut visited = 0;
        while let Some(i) = mark.todo.pop() {
            visited += 1;
            if visited % 1024 == 0 && !self.interrupted && (self.cancelled)() {
                return Err(self.interrupt());
            }
            mark.edges(&self.arena[i]);
        }
        // Only return the initial allocation debited for this exact slot.
        // Growth charges and separately accounted resources stay independent.
        for i in boundary.prefix..self.arena.len() {
            if !mark.live[i] && r.charges[i] != 0 {
                self.arena[i] = Vacant;
                self.budget += core::mem::take(&mut r.charges[i]);
                r.free.push(i);
            }
        }
        Ok(())
    }
}
