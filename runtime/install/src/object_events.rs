//! Object notifications become eligible at provider return or at the close of
//! their explicit group. Only commits for the same object wait on one another.
use super::*;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_event::{DeferredEvents, PublicationNotices, UnobservedPublications};
use iface_object::{ReservedChange, StagedChanges};
use operation_order::OperationQueue;

const SHARDS: usize = 16;
type Counter = Arc<dyn UnobservedPublications>;

#[derive(Default)]
struct SourceState {
    last: Option<(u64, u8)>,
    counters: [Option<(Vec<ObjectId>, Counter)>; 4],
}

struct Source {
    turns: OperationQueue,
    state: ThreadLock<SourceState>,
    cached: AtomicBool,
    deleted: AtomicBool,
}
impl Default for Source {
    fn default() -> Self {
        Self {
            turns: OperationQueue::default(),
            state: ThreadLock::new(SourceState::default()),
            cached: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
        }
    }
}

#[derive(Default)]
struct Sources {
    recent: Option<(ObjectId, Arc<Source>)>,
    live: BTreeMap<ObjectId, Arc<Source>>,
}
impl Sources {
    fn get(&mut self, id: &ObjectId) -> Arc<Source> {
        if let Some((recent, state)) = &self.recent
            && recent == id
        {
            return state.clone();
        }
        if let Some(state) = self.live.get(id) {
            return state.clone();
        }
        // A group or a publisher waiting for its turn owns another Arc. Only
        // reuse a private row after its last turn and without an object counter.
        if let Some((previous_id, row)) = &mut self.recent
            && let Some(private) = Arc::get_mut(row)
            && !*private.cached.get_mut()
        {
            private.state = ThreadLock::new(SourceState::default());
            *private.deleted.get_mut() = false;
            previous_id.kind.clone_from(&id.kind);
            previous_id.random = id.random;
            return row.clone();
        }
        let state = Arc::new(Source::default());
        if let Some((old, previous)) = self.recent.replace((id.clone(), state.clone()))
            && (Arc::strong_count(&previous) > 1 || previous.cached.load(Ordering::Acquire))
        {
            self.live.insert(old, previous);
        }
        state
    }

    fn release(&mut self, id: &ObjectId, state: Arc<Source>) {
        if Arc::strong_count(&state) != 2 {
            return;
        }
        let deleted = state.deleted.load(Ordering::Acquire);
        if deleted || !state.cached.load(Ordering::Acquire) {
            self.live.remove(id);
        }
        if deleted && self.recent.as_ref().is_some_and(|(last, _)| last == id) {
            self.recent = None;
        }
    }
}

struct Row {
    change: ObjectChange,
    related: Vec<ObjectId>,
    source: Arc<Source>,
}
struct Group {
    #[cfg(feature = "instrumentation")]
    id: u64,
    #[cfg(feature = "instrumentation")]
    start: Option<(u64, CpuId)>,
    rows: Vec<Row>,
}
type GroupMap = ThreadLock<BTreeMap<u64, Vec<Group>>>;

pub(super) struct ObjectEvents {
    environment: alloc::sync::Weak<BoundEnvironment>,
    carrier_key: fn() -> u64,
    #[cfg(feature = "instrumentation")]
    cpu: fn() -> CpuId,
    store: Arc<dyn ObjectStore>,
    events: Arc<dyn DeferredEvents>,
    kinds: [Option<Counter>; 4],
    sources: [ThreadLock<Sources>; SHARDS],
    groups: [GroupMap; SHARDS],
    active: AtomicUsize,
    #[cfg(feature = "instrumentation")]
    next_group: AtomicU64,
    superseded: AtomicU64,
    waiter: media::StorageWait,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    #[cfg(feature = "instrumentation")]
    trace: Option<Arc<dyn iface_object::ChangeGroupObserver>>,
}
const KINDS: [&str; 4] = [
    "object.created",
    "object.updated",
    "object.deleted",
    iface_context::CONTEXT_GROWTH,
];

impl ObjectEvents {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        environment: alloc::sync::Weak<BoundEnvironment>,
        carrier_key: fn() -> u64,
        store: Arc<dyn ObjectStore>,
        events: Arc<dyn DeferredEvents>,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        #[cfg(feature = "instrumentation")] cpu: fn() -> CpuId,
        #[cfg(feature = "instrumentation")] trace: Option<Arc<dyn iface_object::ChangeGroupObserver>>,
    ) -> Self {
        #[cfg(feature = "instrumentation")]
        let first = trace.as_ref().map_or(0, |_| {
            let mut bytes = [0; 16];
            entropy.fill(&mut bytes).expect("object group trace boot ID");
            u64::from_le_bytes(bytes[..8].try_into().unwrap()) & (u64::MAX >> 1)
        });
        Self {
            environment,
            carrier_key,
            #[cfg(feature = "instrumentation")]
            cpu,
            store,
            kinds: KINDS.map(|kind| events.unobserved_publications(kind)),
            events,
            sources: core::array::from_fn(|_| ThreadLock::new(Sources::default())),
            groups: core::array::from_fn(|_| ThreadLock::new(BTreeMap::new())),
            active: AtomicUsize::new(0),
            #[cfg(feature = "instrumentation")]
            next_group: AtomicU64::new(first),
            superseded: AtomicU64::new(0),
            waiter: media::StorageWait::default(),
            clock,
            entropy,
            #[cfg(feature = "instrumentation")]
            trace,
        }
    }

    fn lane(&self, id: &ObjectId) -> &ThreadLock<Sources> {
        &self.sources[(id.random ^ (id.random >> 64)) as usize % SHARDS]
    }

    fn counted(&self, counter: &Counter, id: &ObjectId) -> bool {
        counter.count_object_event(id, &mut || {
            let mut bytes = [0; 16];
            self.entropy
                .fill(&mut bytes)
                .expect("object change event ID");
            u128::from_le_bytes(bytes)
        })
    }

    fn unobserved(&self, index: usize, row: &Row, related: &[ObjectId]) -> bool {
        let id = &row.change.revision.id;
        if self.kinds[index]
            .as_ref()
            .is_some_and(|c| self.counted(c, id))
        {
            return true;
        }
        let cached = row.source.state.with(|s| {
            s.counters[index]
                .as_ref()
                .filter(|(ids, _)| ids == related)
                .map(|(_, c)| c.clone())
        });
        let counter = cached.or_else(|| {
            let handle = self
                .events
                .unobserved_publications_for(KINDS[index], id, related)?;
            row.source
                .state
                .with(|s| s.counters[index] = Some((related.to_vec(), handle.clone())));
            row.source.cached.store(true, Ordering::Release);
            Some(handle)
        });
        counter.is_some_and(|c| self.counted(&c, id))
    }

    fn event<'a>(
        &'a self,
        kind: usize,
        row: &Row,
        related: Vec<ObjectId>,
        attrs: Vec<iface_event::Attribute>,
        notices: &mut PublicationNotices<'a>,
    ) {
        let event = Event {
            id: ObjectId::generate("event", self.entropy.as_ref()).expect("object change event ID"),
            kind: KINDS[kind].into(),
            source: row.change.revision.id.clone(),
            related,
            time_ns: self.clock.now_ns(),
            cause: None,
            attributes: attrs,
            content: Value::U64(row.change.revision.version),
        };
        let tickets = self
            .events
            .publish_deferred(event, notices)
            .expect("publish object change");
        automatically_routed(tickets);
    }

    fn reserve_row(&self, change: ObjectChange, related: Vec<ObjectId>) -> Option<(u64, Row)> {
        let id = &change.revision.id;
        let source = self.lane(id).with(|lane| lane.get(id));
        let mut row = Some(Row {
            change,
            related,
            source,
        });
        if self.active.load(Ordering::Acquire) != 0 {
            let carrier = (self.carrier_key)();
            self.groups[carrier as usize % SHARDS].with(|groups| {
                if let Some(group) = groups.get_mut(&carrier).and_then(|stack| stack.last_mut()) {
                    group.rows.push(row.take().unwrap());
                }
            });
        }
        row.map(|r| (r.source.turns.reserve(), r))
    }

    fn commit<'a>(
        &'a self,
        (ticket, row): (u64, Row),
        notices: &mut PublicationNotices<'a>,
    ) -> bool {
        let id = &row.change.revision.id;
        let turn = row.source.turns.enter_reserved(ticket, Some(&self.waiter));
        let kind = match row.change.kind {
            ChangeKind::Created => 0,
            ChangeKind::Updated => 1,
            ChangeKind::Deleted => 2,
        };
        let stamp = (row.change.revision.version, kind as u8);
        let publish = row.source.state.with(|state| {
            if state.last.is_some_and(|previous| previous >= stamp) {
                return false;
            }
            state.last = Some(stamp);
            true
        });
        if publish {
            let _span = iface_object::CommitSpan::new(self.store.commit_probe(), "notify", 1);
            if kind == 2 {
                row.source.deleted.store(true, Ordering::Release);
                if id.kind == "agent"
                    && let Some(bound) = self.environment.upgrade()
                    && let Some(env) = bound.0.with(|slot| slot.clone())
                {
                    let recipient = id.clone();
                    notices.push(Box::new(move || env.recipient_deleted(&recipient)));
                }
            }
            if !self.unobserved(kind, &row, &row.related) {
                self.event(
                    kind,
                    &row,
                    row.related.clone(),
                    alloc::vec![iface_event::Attribute {
                        name: "object_type".into(),
                        value: Value::Text(id.kind.as_str().into()),
                    }],
                    notices,
                );
            }
            if kind != 2
                && matches!(
                    id.kind.as_str(),
                    iface_context::CONTEXT_KIND | iface_context::SCRATCH_KIND
                )
                && !self.unobserved(3, &row, &[])
                && let Ok((segments, bytes)) =
                    context::committed_size(self.store.as_ref(), &row.change.revision)
            {
                let attrs = [
                    ("segments", segments as u64),
                    ("bytes", bytes as u64),
                    ("version", stamp.0),
                ]
                .map(|(name, value)| iface_event::Attribute {
                    name: name.into(),
                    value: Value::U64(value),
                });
                self.event(3, &row, Vec::new(), attrs.into(), notices);
            }
        } else {
            self.superseded.fetch_add(1, Ordering::Relaxed);
        }
        drop(turn);
        self.lane(id).with(|lane| lane.release(id, row.source));
        publish
    }
}

impl StagedChanges for ObjectEvents {
    fn superseded_notifications(&self) -> u64 {
        self.superseded.load(Ordering::Relaxed)
    }

    fn reserve(&self, change: ObjectChange) -> ReservedChange<'_> {
        match self.reserve_row(change, Vec::new()) {
            Some(row) => ReservedChange::Publish(Box::new(move |notices| {
                self.commit(row, notices);
            })),
            None => ReservedChange::Grouped,
        }
    }

    fn stage(&self, change: ObjectChange, related: Vec<ObjectId>) {
        if let Some(row) = self.reserve_row(change, related) {
            let mut notices = Vec::new();
            self.commit(row, &mut notices);
            for notify in notices {
                notify();
            }
        }
    }

    fn begin_group(&self) {
        let carrier = (self.carrier_key)();
        let group = Group {
            #[cfg(feature = "instrumentation")]
            id: self.next_group.fetch_add(1, Ordering::Relaxed),
            #[cfg(feature = "instrumentation")]
            start: self
                .trace
                .as_ref()
                .map(|_| (self.clock.now_ns(), (self.cpu)())),
            rows: Vec::new(),
        };
        self.groups[carrier as usize % SHARDS]
            .with(|groups| groups.entry(carrier).or_default().push(group));
        self.active.fetch_add(1, Ordering::Release);
    }

    fn end_group(&self) -> Result<(), ObjectError> {
        let carrier = (self.carrier_key)();
        let group = self.groups[carrier as usize % SHARDS]
            .with(|groups| {
                let stack = groups.get_mut(&carrier)?;
                let group = stack.pop()?;
                if stack.is_empty() {
                    groups.remove(&carrier);
                }
                Some(group)
            })
            .ok_or(ObjectError::InvalidData)?;
        self.active.fetch_sub(1, Ordering::Release);
        #[cfg(feature = "instrumentation")]
        if let (Some(trace), Some((at, cpu))) = (&self.trace, group.start) {
            trace.group(group.id, at, self.clock.now_ns(), cpu, (self.cpu)());
        }
        let mut notices = Vec::new();
        #[cfg(feature = "instrumentation")]
        let mut changed = Vec::new();
        // Finish each source before reserving the next, and defer reentrant
        // notifications until every row has committed.
        for row in group.rows {
            #[cfg(feature = "instrumentation")]
            let observed = self.trace.as_ref().map(|trace| (trace, row.change.revision.id.clone()));
            let ticket = row.source.turns.reserve();
            let _published = self.commit((ticket, row), &mut notices);
            #[cfg(feature = "instrumentation")]
            if _published && let Some((trace, id)) = observed {
                trace.published(group.id, changed.len(), &id, self.clock.now_ns());
                changed.push(id);
            }
        }
        for notify in notices {
            notify();
        }
        #[cfg(feature = "instrumentation")]
        if let Some(trace) = &self.trace {
            trace.finished(group.id, &changed);
        }
        Ok(())
    }
}
impl ChangeSink for ObjectEvents {
    fn staged(&self) -> Option<&dyn StagedChanges> {
        Some(self)
    }
    fn begin_batch(&self) {
        self.begin_group();
    }
    fn end_batch(&self) {
        let _ = self.end_group();
    }
    fn changed(&self, change: ObjectChange) {
        self.stage(change, Vec::new());
    }
    fn changed_with_related(&self, change: ObjectChange, related: Vec<ObjectId>) {
        self.stage(change, related);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_requires_an_idle_source_without_object_counters() {
        let mut lane = Sources::default();
        let id = |random| ObjectId { random, kind: "file".into() };
        let held = lane.get(&id(1));
        let held_addr = Arc::as_ptr(&held);
        held.state.with(|s| s.last = Some((9, 1)));
        let next_addr = Arc::as_ptr(&lane.get(&id(2)));
        assert_ne!(held_addr, next_addr);
        assert_eq!(lane.get(&id(1)).state.with(|s| s.last), Some((9, 1)));
        lane.release(&id(1), held);

        let recycled = lane.get(&id(3));
        assert_eq!(Arc::as_ptr(&recycled), next_addr);
        assert_eq!(recycled.state.with(|s| s.last), None);
        recycled.cached.store(true, Ordering::Release);
        drop(recycled);
        assert_ne!(Arc::as_ptr(&lane.get(&id(4))), next_addr);
        assert_eq!(Arc::as_ptr(&lane.get(&id(3))), next_addr);
    }
}
