//! Local advisory locks. POSIX and OFD ranges share a conflict domain.
//! Whole-file flock locks use their own domain and the open description's lifetime.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum FileKey {
    Region(usize),
    Directory(ObjectId, u64),
    Pipe(usize),
    Description(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Owner {
    Process(u64),
    Ofd(usize),
    Flock(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Span {
    pub start: u64,
    pub end: u64,
}

impl Span {
    pub const WHOLE: Self = Self {
        start: 0,
        end: i64::MAX as u64,
    };

    pub fn from_flock(base: u64, offset: i64, length: i64) -> Sys<Self> {
        let anchor = i128::from(base) + i128::from(offset);
        let (start, end) = match length.cmp(&0) {
            core::cmp::Ordering::Less => (anchor + i128::from(length), anchor - 1),
            core::cmp::Ordering::Equal => (anchor, i128::from(i64::MAX)),
            core::cmp::Ordering::Greater => (anchor, anchor + i128::from(length) - 1),
        };
        if anchor < 0 || start < 0 {
            return Err(22);
        }
        if anchor > i128::from(i64::MAX) || end > i128::from(i64::MAX) {
            return Err(75);
        }
        Ok(Self {
            start: start as u64,
            end: end as u64,
        })
    }

    pub fn len_field(self) -> i64 {
        if self.end == Self::WHOLE.end {
            0
        } else {
            (self.end - self.start + 1) as i64
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Record {
    pub owner: Owner,
    pub pid: i32,
    pub kind: Kind,
    pub span: Span,
}

impl Record {
    fn conflicts(self, other: Self) -> bool {
        self.owner != other.owner
            && matches!(self.owner, Owner::Flock(_)) == matches!(other.owner, Owner::Flock(_))
            && (self.kind == Kind::Write || other.kind == Kind::Write)
            && self.span.overlaps(other.span)
    }
}

#[derive(Default)]
struct Table {
    files: BTreeMap<FileKey, Vec<Record>>,
    waiting: BTreeMap<i32, Sleeping>,
}

struct Sleeping {
    file: FileKey,
    request: Record,
    wake: Weak<pipe::Wake>,
}

impl Table {
    fn conflicts<'a>(
        &'a self,
        key: &FileKey,
        request: Record,
    ) -> impl Iterator<Item = Record> + 'a {
        self.files
            .get(key)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |record| record.conflicts(request))
    }

    /// Follow the current blockers across files, including waits of other
    /// threads sharing the same POSIX owner. OFD locks have no deadlock detection.
    fn cycle(&self, key: &FileKey, request: Record) -> bool {
        let Owner::Process(origin) = request.owner else {
            return false;
        };
        let owners = |r: Record| match r.owner {
            Owner::Process(p) => Some(p),
            _ => None,
        };
        let mut pending: Vec<_> = self.conflicts(key, request).filter_map(owners).collect();
        let mut visited = BTreeSet::new();
        while let Some(pid) = pending.pop() {
            if pid == origin {
                return true;
            }
            if visited.insert(pid) {
                for wait in self
                    .waiting
                    .values()
                    .filter(|w| w.request.owner == Owner::Process(pid))
                {
                    pending.extend(self.conflicts(&wait.file, wait.request).filter_map(owners));
                }
            }
        }
        false
    }

    fn listeners(&self, file: &FileKey) -> Vec<Weak<pipe::Wake>> {
        self.waiting
            .values()
            .filter(|w| &w.file == file)
            .map(|w| w.wake.clone())
            .collect()
    }

    fn replace(&mut self, key: &FileKey, request: Record, unlock: bool) {
        if unlock && !self.files.contains_key(key) {
            return;
        }
        let records = self.files.entry(key.clone()).or_default();
        let mut pieces = Vec::new();
        records.retain(|r| {
            if r.owner != request.owner || !r.span.overlaps(request.span) {
                return true;
            }
            if r.span.start < request.span.start {
                pieces.push(Record {
                    span: Span {
                        start: r.span.start,
                        end: request.span.start - 1,
                    },
                    ..*r
                });
            }
            if r.span.end > request.span.end {
                pieces.push(Record {
                    span: Span {
                        start: request.span.end + 1,
                        end: r.span.end,
                    },
                    ..*r
                });
            }
            false
        });
        records.extend(pieces);
        if !unlock {
            records.push(request);
        }
        records.sort_unstable_by_key(|r| (r.owner, r.span.start));
        records.dedup_by(|next, prev| {
            if next.owner == prev.owner
                && next.kind == prev.kind
                && next.span.start <= prev.span.end + 1
            {
                prev.span.end = prev.span.end.max(next.span.end);
                true
            } else {
                false
            }
        });
        if records.is_empty() {
            self.files.remove(key);
        }
    }

    fn remove_owners(&mut self, key: &FileKey, owners: &[Owner]) -> bool {
        let Some(records) = self.files.get_mut(key) else {
            return false;
        };
        let before = records.len();
        records.retain(|r| !owners.contains(&r.owner));
        let changed = records.len() != before;
        if records.is_empty() {
            self.files.remove(key);
        }
        changed
    }
}

pub(super) struct Locks {
    table: ThreadLock<Table>,
    next_owner: AtomicU64,
}

fn notify(wakes: Vec<Weak<pipe::Wake>>) {
    for wake in wakes.into_iter().filter_map(|w| w.upgrade()) {
        wake.notify();
    }
}

impl Locks {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            table: ThreadLock::new(Table::default()),
            next_owner: AtomicU64::new(1),
        })
    }

    pub fn new_owner(&self) -> u64 {
        self.next_owner.fetch_add(1, Ordering::Relaxed)
    }

    pub fn conflict(&self, key: &FileKey, request: Record) -> Option<Record> {
        self.table
            .with(|t| t.conflicts(key, request).min_by_key(|r| r.span.start))
    }

    /// Check, and if necessary register a sleeper, under the same lock.
    /// The caller's ordinary activity wait rechecks its wake generation.
    pub fn set(
        &self,
        key: &FileKey,
        request: Record,
        unlock: bool,
        tid: i32,
        sleeper: Option<Weak<pipe::Wake>>,
    ) -> Sys<bool> {
        let (result, wakes) = self.table.with(|t| {
            t.waiting.remove(&tid);
            let mut wakes = Vec::new();
            if !unlock && matches!(request.owner, Owner::Flock(_)) {
                // Linux flock conversion drops the old mode before attempting the new one.
                if t.files.get(key).is_some_and(|rs| {
                    rs.iter()
                        .any(|r| r.owner == request.owner && r.kind != request.kind)
                }) {
                    t.remove_owners(key, &[request.owner]);
                    wakes = t.listeners(key);
                }
            }
            if !unlock && t.conflicts(key, request).next().is_some() {
                let Some(wake) = sleeper else {
                    return (Err(11), wakes);
                };
                if t.cycle(key, request) {
                    return (Err(35), wakes);
                }
                t.waiting.insert(
                    tid,
                    Sleeping {
                        file: key.clone(),
                        request,
                        wake,
                    },
                );
                return (Ok(false), wakes);
            }
            t.replace(key, request, unlock);
            (Ok(true), t.listeners(key))
        });
        notify(wakes);
        result
    }

    pub fn cancel(&self, tid: i32) {
        self.table.with(|t| {
            t.waiting.remove(&tid);
        });
    }

    pub fn release(&self, key: &FileKey, owners: &[Owner]) {
        let wakes = self.table.with(|t| {
            let changed = t.remove_owners(key, owners);
            if changed
                || t.waiting
                    .values()
                    .any(|w| &w.file == key && owners.contains(&w.request.owner))
            {
                t.listeners(key)
            } else {
                Vec::new()
            }
        });
        notify(wakes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(owner: u64, span: Span) -> Record {
        Record {
            owner: Owner::Process(owner),
            pid: owner as i32,
            kind: Kind::Write,
            span,
        }
    }

    #[test]
    fn bounds_and_partial_unlocks_preserve_the_remaining_ranges() {
        assert_eq!(Span::from_flock(0, 0, -1), Err(22));
        assert_eq!(Span::from_flock(i64::MAX as u64, 1, 1), Err(75));
        assert_eq!(
            Span::from_flock(16, -2, -4),
            Ok(Span { start: 10, end: 13 })
        );
        let table = Locks::new();
        let key = FileKey::Region(1);
        let set = |r, unlock| table.set(&key, r, unlock, 1, None);
        assert_eq!(set(write(1, Span::WHOLE), false), Ok(true));
        let middle = Span { start: 7, end: 9 };
        assert_eq!(set(write(1, middle), true), Ok(true));
        assert!(table.conflict(&key, write(2, middle)).is_none());
        let right = table
            .conflict(&key, write(2, Span { start: 9, end: 20 }))
            .unwrap();
        assert_eq!((right.span.start, right.span.len_field()), (10, 0));
        assert_eq!(set(write(1, middle), false), Ok(true));
        assert_eq!(
            table.conflict(&key, write(2, middle)).unwrap().span,
            Span::WHOLE
        );
    }

    #[test]
    fn deadlock_edges_follow_current_owners_across_files() {
        let table = Locks::new();
        let a = FileKey::Region(11);
        let b = FileKey::Region(22);
        let p = write(1, Span::WHOLE);
        let q = write(2, Span::WHOLE);
        assert_eq!(table.set(&a, p, false, 1, None), Ok(true));
        assert_eq!(table.set(&b, q, false, 2, None), Ok(true));
        assert_eq!(table.set(&b, p, false, 3, Some(Weak::new())), Ok(false));
        assert_eq!(table.set(&a, q, false, 2, Some(Weak::new())), Err(35));
        table.cancel(3);
        assert_eq!(table.set(&a, q, false, 2, Some(Weak::new())), Ok(false));
        table.release(&a, &[p.owner]);
        assert_eq!(table.set(&a, q, false, 2, None), Ok(true));
    }
}
