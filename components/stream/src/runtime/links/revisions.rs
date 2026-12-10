//! Published routes share the flow generation. Only sources actually used by
//! live plans have an entry here. A writer updates each changed source once.
use super::*;
use alloc::sync::Weak;
use smallvec::SmallVec;

pub(super) const PENDING: u64 = 1;
pub(super) const DELETED: u64 = u64::MAX;

#[derive(Default)]
struct Source {
    last_change: u64,
    users: usize,
}

#[derive(Default)]
struct Watched {
    sources: BTreeMap<ContentHash, Source>,
    last_change: u64,
}

type Table = ThreadLock<Watched>;

#[derive(Default)]
pub(super) struct SourceIndex(Weak<Table>);

impl SourceIndex {
    pub(super) fn watch(
        &mut self,
        generation: &Arc<AtomicU64>,
        sources: impl Iterator<Item = ContentHash>,
    ) -> Dependencies {
        let sources: SmallVec<[_; 2]> = sources.collect();
        let table = self.0.upgrade().unwrap_or_else(|| {
            let table = Arc::new(ThreadLock::new(Watched::default()));
            self.0 = Arc::downgrade(&table);
            table
        });
        table.with(|rows| {
            for &hash in &sources {
                rows.sources.entry(hash).or_default().users += 1;
            }
        });
        let published = generation.load(Ordering::Acquire);
        debug_assert_eq!(published & PENDING, 0);
        Dependencies {
            generation: generation.clone(),
            approved: Arc::new(AtomicU64::new(published)),
            table,
            sources,
        }
    }

    pub(super) fn change(
        &self,
        generation: &AtomicU64,
        next: u64,
        sources: impl Iterator<Item = ContentHash>,
    ) {
        if let Some(table) = self.0.upgrade() {
            table.with(|rows| {
                for hash in sources {
                    if let Some(source) = rows.sources.get_mut(&hash) {
                        source.last_change = next & !PENDING;
                        rows.last_change = next & !PENDING;
                    }
                }
                generation.store(next, Ordering::Release);
            });
        } else {
            generation.store(next, Ordering::Release);
        }
    }
}

pub(in crate::runtime) struct Dependencies {
    generation: Arc<AtomicU64>,
    pub(in crate::runtime) approved: Arc<AtomicU64>,
    table: Arc<Table>,
    sources: SmallVec<[ContentHash; 2]>,
}

impl Dependencies {
    pub(in crate::runtime) fn reusable(&self) -> bool {
        let generation = self.generation.load(Ordering::Acquire);
        if self.approved.load(Ordering::Acquire) == generation {
            return true;
        }
        self.table.with(|rows| {
            let generation = self.generation.load(Ordering::Acquire);
            let previous = self.approved.load(Ordering::Relaxed);
            // A dormant source may change while a long graph is cached. If
            // no registered source changed since admission there is nothing
            // in this graph to look up.
            if generation == DELETED
                || (rows.last_change > previous
                    && self
                        .sources
                        .iter()
                        .any(|h| rows.sources[h].last_change > previous))
            {
                return false;
            }
            // A disjoint plan stays cached while the edit batch is pending.
            // The machine guard can reopen only after a real boundary.
            if generation & PENDING == 0 {
                self.approved.store(generation, Ordering::Release);
            }
            true
        })
    }
}

impl Drop for Dependencies {
    fn drop(&mut self) {
        self.table.with(|rows| {
            for hash in &self.sources {
                let source = rows
                    .sources
                    .get_mut(hash)
                    .expect("registered native source");
                source.users -= 1;
                if source.users == 0 {
                    rows.sources.remove(hash);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_edits_do_not_advance_the_watched_source_stamp() {
        let mut index = SourceIndex::default();
        let epoch = Arc::new(AtomicU64::new(0));
        let live = ContentHash([1; 32]);
        let dormant = ContentHash([2; 32]);
        let watched = index.watch(&epoch, core::iter::once(live));
        index.change(&epoch, 2, core::iter::once(dormant));
        assert_eq!(watched.table.with(|t| t.last_change), 0);
        assert!(watched.reusable());
        assert_eq!(watched.approved.load(Ordering::Acquire), 2);
        index.change(&epoch, 4, core::iter::once(live));
        index.change(&epoch, 6, core::iter::once(dormant));
        assert_eq!(watched.table.with(|t| t.last_change), 4);
        assert!(!watched.reusable());
    }
}
