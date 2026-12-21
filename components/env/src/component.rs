mod calls;
mod directory;
mod path;
use path::{MissingName, PathProbe};
pub(crate) mod fragment_wait;
mod volume;
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use directory::TableDirectory;
use iface_activity::{Activities, ActivityError, ReleaseWhen, ResumeState, WaitCondition};
use iface_environment::timing::{Phase, scope as phase_scope};
use iface_environment::{
    Access, Binding, BindingAccess, BindingInfo, Builtins, CallDoc, EnvironmentError, Environments,
    ForkMode, Implementor, Interface, PinRequest, Region, RegionPins, Signature, Slot, Target,
    TargetKind, ToolExecution, ValueType, stream_reply_child,
};
use iface_event::{Delivery, EventError, Events, Filter, ObjectScope, Subscription};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_measure::{Measurements, Record};
use iface_object::{
    BytePin, ChangeKind, ChangeSink, ObjectChange, ObjectData, ObjectError, ObjectId, ObjectStore,
    ObjectVersion, Objects, Reference, ReferenceKind, VersionHandle,
};
use iface_platform::{Clock, Entropy, Locked};
use spin::Once;

use crate::{
    BindingChange, BindingSnapshot, BindingTable, ENVIRONMENT_KIND,
    notification::{Notice, PendingEvent},
    provider::StoredType,
    region,
};

/// All component calls go through the protocol crates.
pub struct EnvironmentServices {
    pub objects: Arc<dyn Objects>,
    pub store: Arc<dyn ObjectStore>,
    pub events: Arc<dyn Events>,
    pub activities: Arc<dyn Activities>,
    pub kernel: Arc<dyn KernelInterface>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
}

#[derive(Default)]
struct Effects {
    events: VecDeque<PendingEvent>,
    wake: Vec<WaitCondition>,
    delivering: bool,
}

pub(crate) type BindingObserver = Arc<Once<iface_environment::BindingInvalidation>>;

pub(crate) struct LiveTable {
    pub(crate) table: ThreadLock<BindingTable>,
    // A concurrent save can replace this hint. The provider verifies every
    // revision in order before sharing the captured handles with a stored row.
    pub(crate) captured_sources: ThreadLock<Option<Weak<[VersionHandle]>>>,
    // The source environment owns each numbered save until release_save or destruction.
    saves: ThreadLock<BTreeMap<u64, VersionHandle>>,
    pub(crate) closed: AtomicBool,
    link_observer: Once<Option<Arc<AtomicBool>>>,
    stale: AtomicBool,
    recheck_targets: AtomicBool,
    pub(crate) generation: Arc<AtomicU64>,
}

impl LiveTable {
    // Subscribing and invalidating race through the same Once. An environment
    // closed before its first subscriber never allocates a flag.
    pub(crate) fn invalidate_link_observer(&self) {
        if let Some(flag) = self.link_observer.call_once(|| None) {
            flag.store(true, Ordering::Release);
        }
    }

    pub(crate) fn new(table: BindingTable) -> Self {
        Self {
            link_observer: Once::new(),
            table: ThreadLock::new(table),
            captured_sources: ThreadLock::new(None),
            saves: ThreadLock::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            recheck_targets: AtomicBool::new(false),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[derive(Default)]
pub struct EnvironmentState {
    pub(crate) tables: Arc<TableDirectory>,
    pending_effects: Arc<AtomicBool>,
    by_target: BTreeMap<ObjectId, BTreeSet<ObjectId>>,
    // Marks are set during a locked reconciliation and cleared before publication.
    by_environment: BTreeMap<ObjectId, BTreeMap<ObjectId, bool>>,
    pub(crate) deleting: BTreeSet<ObjectId>,
    // A lazy load can outlive a completed delete, including its reservation.
    table_delete_epoch: u64,
    pub(crate) regions: crate::cache::RegionCache,
    // Resolved-region writes and page leases do not carry a path or an
    // environment. Only the live workspace owns the corresponding guards.
    pub(crate) input_guards: BTreeMap<ObjectId, Weak<()>>,
    pub(crate) sources: BTreeMap<ObjectId, (u64, Arc<[VersionHandle]>)>,
    pub(crate) saved_bindings: BTreeMap<ObjectId, crate::provider::SavedHead>,
    pub(crate) prototype: Option<(Arc<crate::table::BuiltinSlots>, ObjectData)>,
    effects: Effects,
    // Only targets still present in a current or queued binding can be pending.
    deleted: BTreeSet<ObjectId>,
    target_delete_epoch: u64,
    live_targets: BTreeSet<ObjectId>,
    builtins: BTreeMap<String, Builtin>,
    requests: calls::Requests,
    last_checked_request: Option<ObjectId>,
    requests_since_sweep: usize,
    stream_calls: Option<Arc<dyn iface_environment::StreamCalls>>,
}

impl EnvironmentState {
    pub(crate) fn sealed_input(&self, id: &ObjectId) -> bool {
        self.input_guards.get(id).is_some_and(|guard| guard.strong_count() != 0)
    }
}

fn default_subscription(env: &ObjectId) -> ObjectId {
    ObjectId {
        kind: "subscription".into(),
        random: env.random,
    }
}

pub(crate) fn condition(env: &ObjectId, name: &str) -> WaitCondition {
    WaitCondition::Binding {
        environment: env.clone(),
        name: name.into(),
    }
}

impl EnvironmentState {
    pub(crate) fn descriptor(&self, revision: &ObjectVersion) -> Option<Arc<[VersionHandle]>> {
        let (version, sources) = self.sources.get(&revision.id)?;
        (*version == revision.version).then(|| sources.clone())
    }

    pub(crate) fn release_descriptor(&mut self, revision: &ObjectVersion) {
        if self.sources.get(&revision.id).is_some_and(|(version, _)| *version == revision.version) {
            self.sources.remove(&revision.id);
        }
    }
    fn add_builtin_doc(&self, info: &mut BindingInfo) {
        if info.doc.is_none()
            && let Target::Interface(Interface {
                implementor: Implementor::Kernel { name },
                signature,
            }) = &info.binding.target
            && let Some(builtin) = self.builtins.get(name)
            && builtin
                .signature
                .parameters
                .iter()
                .map(|p| p.kind)
                .eq(signature.parameters.iter().map(|p| p.kind))
            && builtin.signature.returns == signature.returns
        {
            info.doc = builtin.doc.clone();
        }
    }
    fn index<'a>(&mut self, env: &ObjectId, targets: impl Iterator<Item = &'a ObjectId>) {
        let mut targets = targets.peekable();
        if targets.peek().is_none() && !self.by_environment.contains_key(env) {
            return;
        }
        let members = self.by_environment.entry(env.clone()).or_default();
        for id in targets {
            if let Some(seen) = members.get_mut(id) {
                *seen = true;
            } else {
                members.insert(id.clone(), true);
                self.by_target.entry(id.clone()).or_default().insert(env.clone());
            }
        }
        members.retain(|id, seen| {
            if core::mem::take(seen) {
                return true;
            }
            if let Some(envs) = self.by_target.get_mut(id) {
                envs.remove(env);
                if envs.is_empty() {
                    self.by_target.remove(id);
                    self.deleted.remove(id);
                    self.live_targets.remove(id);
                }
            }
            false
        });
        if members.is_empty() {
            self.by_environment.remove(env);
        }
    }

    pub(crate) fn forget(&mut self, env: &ObjectId, open: Vec<WaitCondition>) {
        self.table_delete_epoch = self.table_delete_epoch.wrapping_add(1);
        if !open.is_empty() {
            self.effects.wake.extend(open);
            self.pending_effects.store(true, Ordering::Release);
        }
        self.tables.remove(env);
        self.saved_bindings.remove(env);
        self.index(env, core::iter::empty());
    }
}

fn environment_inbox() -> ObjectId {
    ObjectId {
        kind: "environment-events".into(),
        random: 0,
    }
}

pub struct EnvironmentComponent<L> {
    pub(crate) services: EnvironmentServices,
    file_clock: Option<(u64, u64)>,
    state: Arc<L>,
    tables: Arc<TableDirectory>,
    pending_effects: Arc<AtomicBool>,
    binding_observer: BindingObserver,
    deletion_reader: Once<ObjectId>,
    shared_file_source: Once<alloc::sync::Weak<dyn iface_environment::SharedFileSnapshots>>,
    volume_slots: ThreadLock<Option<Arc<crate::table::VolumeSlots>>>,
    watching_callers: AtomicBool,
    draining: AtomicBool,
    deletion_drain: ThreadLock<()>,
    metrics: Option<(Arc<dyn Measurements>, fn() -> u32)>,
}

fn binding_info(entry: &crate::table::Entry) -> BindingInfo {
    BindingInfo {
        binding: entry.binding.clone(),
        doc: entry.doc.clone(),
    }
}

struct Builtin {
    signature: Signature,
    doc: Option<CallDoc>,
    handler: Arc<dyn KernelInterface>,
    words: Option<Arc<dyn iface_environment::WordBuiltin>>,
    tool_execution: ToolExecution,
}

struct Catalog<L>(Arc<EnvironmentComponent<L>>);
impl<L: Locked<EnvironmentState> + Send + Sync + 'static> KernelInterface for Catalog<L> {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        self.0.call_kernel(caller, call)
    }
}
impl<L: Locked<EnvironmentState> + Send + Sync + 'static> Builtins for Catalog<L> {
    fn word_interfaces(&self) -> Vec<String> {
        self.0.state.with(|s| {
            s.builtins.iter().filter_map(|(name, builtin)| {
                let sig = &builtin.signature;
                let mut types = sig.parameters.iter().map(|p| &p.kind).chain(&sig.returns);
                let fits = sig.parameters.len() <= 8 && sig.returns.len() <= 8
                    && types.all(|ty| matches!(ty, ValueType::U64 | ValueType::I64));
                fits.then(|| name.clone())
            }).collect()
        })
    }

    fn register_word_call(
        &self,
        name: &str,
        signature: Signature,
        handler: Arc<dyn iface_environment::WordBuiltin>,
    ) -> Result<(), EnvironmentError> {
        if !signature
            .parameters
            .iter()
            .map(|p| &p.kind)
            .chain(&signature.returns)
            .all(|ty| matches!(ty, ValueType::U64 | ValueType::I64))
        {
            return Err(EnvironmentError::TypeMismatch);
        }
        self.0.register_builtin(
            name,
            Builtin {
                signature,
                doc: None,
                handler: handler.clone(),
                words: Some(handler),
                tool_execution: ToolExecution::Caller,
            },
        )
    }
    fn register_call(
        &self,
        name: &str,
        signature: Signature,
        handler: Arc<dyn KernelInterface>,
    ) -> Result<(), EnvironmentError> {
        self.0.register_builtin(
            name,
            Builtin {
                signature,
                doc: None,
                handler,
                words: None,
                tool_execution: ToolExecution::Caller,
            },
        )
    }
    fn register_documented_call(
        &self,
        name: &str,
        signature: Signature,
        doc: CallDoc,
        handler: Arc<dyn KernelInterface>,
    ) -> Result<(), EnvironmentError> {
        self.register_tool_call(name, signature, doc, handler, ToolExecution::Caller)
    }
    fn register_tool_call(
        &self,
        name: &str,
        signature: Signature,
        doc: CallDoc,
        handler: Arc<dyn KernelInterface>,
        execution: ToolExecution,
    ) -> Result<(), EnvironmentError> {
        if signature.parameters.len() != doc.parameters.len() {
            return Err(EnvironmentError::TypeMismatch);
        }
        self.0.register_builtin(
            name,
            Builtin {
                signature,
                doc: Some(doc),
                handler,
                words: None,
                tool_execution: execution,
            },
        )
    }
    fn call_doc(&self, name: &str) -> Option<CallDoc> {
        self.0.state.with(|s| s.builtins.get(name)?.doc.clone())
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    fn register_builtin(&self, name: &str, builtin: Builtin) -> Result<(), EnvironmentError> {
        self.state.with(|s| {
            if name.is_empty() || s.builtins.contains_key(name) {
                return Err(EnvironmentError::TypeMismatch);
            }
            s.prototype = None;
            s.builtins.insert(name.into(), builtin);
            Ok(())
        })
    }
    pub(crate) fn with_file_clock(mut self, utc: &dyn iface_platform::UtcClock) -> Self {
        let tick = self.services.clock.now_ns();
        self.file_clock = utc
            .unix_seconds()
            .ok()
            .and_then(|s| s.checked_mul(1_000_000_000))
            .map(|wall| (wall, tick));
        self
    }

    fn file_now(&self) -> Option<iface_environment::FileTime> {
        let (wall, start) = self.file_clock?;
        Some(iface_environment::FileTime::from_unix_ns(
            wall.saturating_add(self.services.clock.now_ns().saturating_sub(start)),
        ))
    }

    pub fn with_measurements(
        mut self,
        measurements: Arc<dyn Measurements>,
        cpu: fn() -> u32,
    ) -> Self {
        self.metrics = Some((measurements, cpu));
        self
    }

    #[cfg(test)]
    pub(crate) fn pending_deletion_count(&self) -> usize {
        self.state.with(|s| s.deleted.len())
    }

    /// Number of reply records held by the environment.
    pub fn retained_request_count(&self) -> usize {
        self.state.with(|state| state.requests.len())
    }
    pub fn register(
        services: EnvironmentServices,
        lock: impl FnOnce(EnvironmentState) -> L,
    ) -> Result<Self, ObjectError> {
        let registry = EnvironmentState::default();
        let tables = registry.tables.clone();
        let pending_effects = registry.pending_effects.clone();
        let state = Arc::new(lock(registry));
        // A previous attempt may already have installed the region provider.
        let binding_observer = Arc::new(Once::new());
        let regions = StoredType::<L> {
            binding_observer: binding_observer.clone(),
            objects: Arc::downgrade(&services.objects),
            store: services.store.clone(),
            clock: services.clock.clone(),
            state: state.clone(),
            kind: region::TRIAL_REGION_KIND,
        };
        match services.objects.register(Box::new(regions)) {
            Ok(()) | Err(ObjectError::AlreadyExists) => {}
            Err(error) => return Err(error),
        }
        let environments = StoredType {
            binding_observer: binding_observer.clone(),
            objects: Arc::downgrade(&services.objects),
            store: services.store.clone(),
            clock: services.clock.clone(),
            state: state.clone(),
            kind: ENVIRONMENT_KIND,
        };
        services.objects.register(Box::new(environments))?;
        Ok(Self {
            file_clock: None,
            services,
            state,
            tables,
            pending_effects,
            binding_observer,
            deletion_reader: Once::new(),
            shared_file_source: Once::new(),
            volume_slots: ThreadLock::new(None),
            watching_callers: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            deletion_drain: ThreadLock::new(()),
            metrics: None,
        })
    }

    fn with_table<T>(
        &self,
        env: &ObjectId,
        f: impl FnOnce(&mut BindingTable, &mut Effects) -> Result<T, EnvironmentError>,
    ) -> Result<T, EnvironmentError> {
        self.with_live_table(env, |_, table, effects| f(table, effects))
    }

    fn with_live_table<T>(
        &self,
        env: &ObjectId,
        f: impl FnOnce(&Arc<LiveTable>, &mut BindingTable, &mut Effects) -> Result<T, EnvironmentError>,
    ) -> Result<T, EnvironmentError> {
        let _phase = phase_scope(Phase::Table, || self.services.clock.now_ns());
        let admission_locks = self.sync_inbox(false);
        if env.kind != ENVIRONMENT_KIND {
            return Err(EnvironmentError::Unknown);
        }
        let mut loaded: Option<BindingTable> = None;
        let mut epoch = 0;
        let cached = self.tables.get(env);
        let cached_hit = cached.is_some();
        let live = if let Some(live) = cached {
            live
        } else {
            loop {
                let result = self.state.with(|s| {
                    if s.deleting.contains(env) {
                        return Err(EnvironmentError::Busy);
                    }
                    if let Some(live) = s.tables.get(env) {
                        return Ok(Some(live));
                    }
                    let Some(mut table) = loaded.take().filter(|_| epoch == s.table_delete_epoch)
                    else {
                        epoch = s.table_delete_epoch;
                        return Ok(None);
                    };
                    for id in table.deleted_targets(&s.deleted) {
                        table.reopen_object(&id);
                    }
                    s.index(env, table.index_targets());
                    let live = Arc::new(LiveTable::new(table));
                    s.tables.insert(env, live.clone());
                    Ok(Some(live))
                })?;
                if let Some(live) = result {
                    break live;
                }
                loaded = Some(self.load_table(env)?);
            }
        };
        let mut changed = false;
        let result = live.table.with(|table| {
            if live.closed.load(Ordering::Acquire) {
                return Err(EnvironmentError::Busy);
            }
            let mut effects = Effects::default();
            let stale = live.stale.load(Ordering::Acquire);
            if stale {
                self.reconcile_table(env, &live, table, &mut effects);
            }
            table.check_restored_targets |= live.recheck_targets.swap(false, Ordering::AcqRel);
            let value = f(&live, table, &mut effects);
            if table.index_dirty || !effects.events.is_empty() || !effects.wake.is_empty() {
                live.generation.fetch_add(1, Ordering::Release);
                changed = true;
                self.reconcile_table(env, &live, table, &mut effects);
            } else if cached_hit
                && !stale
                && let Some(inbox_locks) = admission_locks
            {
                // This sample covers a resident table without mutation or maintenance.
                agent_base::timing::mark(agent_base::timing::tracepoint::env::LOCKS, 1 + inbox_locks, inbox_locks);
            }
            value
        });
        if changed && let Some(observer) = self.binding_observer.get() {
            observer(env);
        }
        result
    }

    // Only the holder of this table can publish its index or its notifications.
    // The registry never waits for a table while holding the registry lock.
    fn reconcile_table(
        &self,
        env: &ObjectId,
        live: &LiveTable,
        table: &mut BindingTable,
        effects: &mut Effects,
    ) {
        self.state.with(|s| {
            let stale = live.stale.swap(false, Ordering::AcqRel);
            if let Some(slot) = table.take_added_slot()
                && !stale && table.index_dirty
                && !table.references(Some(&[slot])).any(|id| s.deleted.contains(id))
            {
                for id in table.references(Some(&[slot])) {
                    if s.by_environment.entry(env.clone()).or_default().insert(id.clone(), false).is_none() {
                        s.by_target.entry(id.clone()).or_default().insert(env.clone());
                    }
                }
                table.index_dirty = false;
            }
            if stale || table.index_dirty {
                for id in table.deleted_targets(&s.deleted) {
                    for slot in table.reopen_object(&id) {
                        if let Ok(binding) = table.resolve(slot) {
                            self.change(effects, env, slot, &binding.name, "deleted_target");
                        }
                    }
                }
                s.index(env, table.index_targets());
                table.index_dirty = false;
            }
            s.effects.events.append(&mut effects.events);
            s.effects.wake.append(&mut effects.wake);
            if !s.effects.events.is_empty() || !s.effects.wake.is_empty() {
                s.pending_effects.store(true, Ordering::Release);
            }
        });
    }

    fn load_table(&self, env: &ObjectId) -> Result<BindingTable, EnvironmentError> {
        let store = &self.services.store;
        let record = store.read(env, None).map_err(region::object_error)?;
        let snapshot = BindingSnapshot::decode(&record.data).map_err(region::object_error)?;
        let cached = self.volume_slots.with(|base| base.clone());
        let mut table = BindingTable::restore(snapshot, cached);
        // A saved ordinary reference may outlive a discarded trial and its deletion event.
        for reference in &record.data.references {
            if reference.target.kind == region::TRIAL_REGION_KIND {
                match store.latest_version(&reference.target) {
                    Ok(_) => {}
                    Err(ObjectError::NotFound) => {
                        table.reopen_object(&reference.target);
                    }
                    Err(e) => return Err(region::object_error(e)),
                }
            }
        }
        Ok(table)
    }

    /// Reuse any saved version as a new, independently editable environment.
    fn capture_files(
        &self, env: &ObjectId,
    ) -> Result<(BindingSnapshot, Vec<VersionHandle>, Arc<LiveTable>), EnvironmentError> {
        // Capturing may pause a mapped writer or publish an EOF back to this
        // table. No environment table lock can be held across the callback.
        let provider = self.shared_file_source.get().map(|p| p.upgrade().ok_or(EnvironmentError::Busy)).transpose()?;
        let active = provider.as_ref().map(|p| p.capture(env)).transpose()?.unwrap_or_default();
        let (mut snapshot, groups, closed, open_without_capture, membership, live) = self.with_live_table(env, |live, table, _| {
            let groups = table.shared_groups(&active);
            let mut missing = BTreeSet::new();
            let mut closed = Vec::new();
            for (region, _, index) in &groups {
                if index.is_none() {
                    if let Some(file) = table.open_file_identity(region) {
                        missing.insert(file);
                    }
                    closed.push(table.observe_shared(region));
                }
            }
            let membership = (!closed.is_empty()).then(|| live.generation.load(Ordering::Acquire));
            Ok((table.save(), groups, closed, missing, membership, live.clone()))
        })?;
        let mut pins = Vec::with_capacity(groups.len());
        for (window, slots, active_index) in groups {
            let (source, offset) = if let Some(index) = active_index {
                let file = &active[index];
                if file.eof > file.backing.length {
                    return Err(EnvironmentError::OutOfBounds);
                }
                for &slot in &slots {
                    let Target::Region(r) = &mut snapshot.entries[slot as usize].binding.target else {
                        return Err(EnvironmentError::TypeMismatch);
                    };
                    r.length = file.backing.length;
                    if file.eof == r.length {
                        snapshot.file_eofs.remove(&slot);
                    } else {
                        snapshot.file_eofs.insert(slot, file.eof);
                    }
                }
                (file.source.clone(), file.source_offset)
            } else {
                let revision = self.mapping_pin(&window.object)?.source;
                let pin = self.services.objects.retain_version(&revision).map_err(region::object_error)?;
                (pin, window.offset)
            };
            snapshot.shared_files.push(crate::table::SharedFileVersion {
                slots, source: source.revision().clone(), offset,
            });
            pins.push(source);
        }
        // A first open may have entered the table before its Linux file was
        // registered. A close may also publish new bytes and EOF between the
        // table read and the pin. Keep each closed-file pin paired with the
        // metadata from its own publication in either race.
        if !closed.is_empty() {
            if !open_without_capture.is_empty() && let Some(provider) = provider
                && provider.capture(env)?.iter().any(|f| open_without_capture.contains(&f.file))
            {
                return Err(EnvironmentError::Busy);
            }
            // A table removal also changes its generation. Re-enter only on
            // a membership change to distinguish unrelated edits from deletion.
            if let Some(observed) = membership
                && live.generation.load(Ordering::Acquire) != observed
            {
                self.with_table(env, |_, _| Ok(()))?;
            }
            if closed.iter().any(|(counter, value)| counter.load(Ordering::Acquire) != *value) {
                return Err(EnvironmentError::Busy);
            }
        }
        Ok((snapshot, pins, live))
    }

    // An ordinary fork and an explicit saved version expose writable identities
    // shared with this environment. Pin these sources before taking that capture.
    fn capture_for_copy(&self, env: &ObjectId, shared: bool)
        -> Result<(BindingSnapshot, Vec<VersionHandle>, Arc<LiveTable>), EnvironmentError> {
        loop {
            let (snapshot, pins, live) = self.capture_files(env)?;
            if shared && snapshot.trial_copies.is_some() {
                let sources: BTreeSet<_> = snapshot.entries.iter().filter_map(|e| match &e.binding.target {
                    Target::Region(r) if e.present && r.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND => Some(r.object.clone()),
                    _ => None,
                }).collect();
                if !sources.is_empty() {
                    self.capture_volume_targets(env, &sources, None)?;
                    continue;
                }
            }
            return Ok((snapshot, pins, live));
        }
    }

    pub fn restore_version(&self, version: &ObjectVersion) -> Result<ObjectId, EnvironmentError> {
        if version.id.kind != ENVIRONMENT_KIND {
            return Err(EnvironmentError::TypeMismatch);
        }
        let saved = if let Some(live) = self.tables.get(&version.id) {
            if live.closed.load(Ordering::Acquire) {
                return Err(EnvironmentError::Busy);
            }
            live.saves.with(|saves| saves.get(&version.version).cloned())
        } else {
            None
        };
        let handle = match saved {
            Some(handle) => handle,
            None => self.services.objects.retain_version(version).map_err(region::object_error)?,
        };
        let record = handle.read().map_err(region::object_error)?;
        BindingSnapshot::decode(&record.data).map_err(region::object_error)?
            .create_copy(self.services.objects.as_ref(), None)
    }

    fn add_builtin_docs(&self, entries: &mut [BindingInfo]) {
        self.state.with(|state| {
            for entry in entries {
                state.add_builtin_doc(entry);
            }
        });
    }

    fn declare_in_table(
        &self,
        env: &ObjectId,
        table: &mut BindingTable,
        effects: &mut Effects,
        name: &str,
        kind: TargetKind,
        path: Option<&str>,
    ) -> Result<Slot, EnvironmentError> {
        let old = table.find(name).ok();
        let attaching = old.is_some_and(|s| {
            path.is_some() && table.resolve(s).is_ok_and(|b| table.native_path(b).is_none())
        });
        let slot = table.declare(name, kind, path)?;
        if old.is_none() {
            self.change(effects, env, slot, name, "declared");
        } else if attaching {
            self.change(effects, env, slot, name, "path_added");
        }
        Ok(slot)
    }

    fn change(
        &self,
        effects: &mut Effects,
        env: &ObjectId,
        slot: Slot,
        name: &str,
        operation: &'static str,
    ) {
        let notice = Notice::Changed {
            environment: env.clone(),
            slot,
            name: name.into(),
            operation,
            transition: None,
        };
        effects.events.push_back(self.pending_notice(notice));
    }

    fn pending_notice(&self, notice: Notice) -> PendingEvent {
        PendingEvent::new(
            notice,
            self.services.clock.now_ns(),
            self.metrics.as_ref().map_or(0, |(_, cpu)| cpu()),
        )
    }

    fn bind_target(
        &self,
        env: &ObjectId,
        slot: Slot,
        target: Target,
        doc: Option<CallDoc>,
        fill_only: bool,
        initialize: Option<&dyn Fn(&Region)>,
    ) -> Result<(), EnvironmentError> {
        enum BindingResult {
            Applied,
            CopyRegion(ObjectId, Target, Option<CallDoc>),
        }

        let mut references = BTreeSet::new();
        let mut apply = |table: &mut BindingTable, effects: &mut Effects, target, doc, fresh: Option<&ObjectId>| {
            let fills_open = !matches!(target, Target::Open(_))
                && table.resolve(slot).ok().is_none_or(|b| matches!(b.target, Target::Open(_)));
            if let Target::Region(region) = &target {
                table.check_window(slot, region)?;
            }
            let (change, used) = table.bind_prepared(slot, target, fresh, doc, fill_only)?;
            if let Some(change) = change {
                if fills_open && let Some(init) = initialize
                    && let Target::Region(r) = &table.resolve(slot)?.target
                {
                    init(r);
                }
                self.applied(effects, table, env, change)?;
            } else if fills_open {
                effects.wake.push(condition(env, table.name_of(slot)?));
            }
            if self.deletion_reader.get().is_some() {
                references.extend(table.references(Some(&[slot])).cloned());
            }
            Ok(used)
        };
        // An ordinary binding needs only one admission to its live table.
        // A trial's first binding of an external region must pin it outside the lock.
        let result = self.with_table(env, |table, effects| {
            if let Some(source) = table.needs_copy(&target) {
                table.validate_target(slot, &target)?;
                return Ok(BindingResult::CopyRegion(source.clone(), target, doc));
            }
            apply(table, effects, target, doc, None)?;
            Ok(BindingResult::Applied)
        })?;
        if let BindingResult::CopyRegion(source, target, doc) = result {
            let objects = self.services.objects.as_ref();
            let copy = region::pin_latest(objects, &source)?;
            if let Err(e) = self.own_private(env, &copy, true) {
                objects.delete(&copy).map_err(region::object_error)?;
                return Err(e);
            }
            let bound = self.with_table(env, |table, effects| {
                apply(table, effects, target, doc, Some(&copy))
            });
            // A competing binder may have installed the private copy first.
            if bound != Ok(true) {
                if let Err(e) = self.own_private(env, &copy, false)
                    && e != EnvironmentError::Unknown
                {
                    return Err(e);
                }
                match objects.delete(&copy) {
                    Ok(()) | Err(ObjectError::NotFound) => {}
                    Err(e) => return Err(region::object_error(e)),
                }
            }
            bound?;
        }
        if !references.is_empty() {
            self.check_targets(references)?;
        }
        let _ = self.flush_events();
        Ok(())
    }

    fn own_private(
        &self,
        env: &ObjectId,
        private: &ObjectId,
        own: bool,
    ) -> Result<(), EnvironmentError> {
        self.own_private_set(env, &BTreeSet::from([private.clone()]), own)
    }

    fn own_private_set(
        &self, env: &ObjectId, private: &BTreeSet<ObjectId>, own: bool,
    ) -> Result<(), EnvironmentError> {
        fn edit(refs: &mut Vec<Reference>, targets: &BTreeSet<ObjectId>, own: bool) -> Result<bool, EnvironmentError> {
            if !own {
                let old = refs.len();
                refs.retain(|r| r.kind != ReferenceKind::Strong || !targets.contains(&r.target));
                return Ok(refs.len() != old);
            }
            let mut present = Vec::new();
            present.try_reserve_exact(targets.len()).map_err(|_| EnvironmentError::OutOfMemory)?;
            present.extend(targets.iter().map(|id| (id, false)));
            for link in refs.iter().filter(|r| r.kind == ReferenceKind::Strong) {
                if let Ok(i) = present.binary_search_by(|(id, _)| (*id).cmp(&link.target)) {
                    present[i].1 = true;
                }
            }
            let missing = present.iter().filter(|(_, found)| !found).count();
            refs.try_reserve_exact(missing).map_err(|_| EnvironmentError::OutOfMemory)?;
            for (id, found) in present {
                if !found {
                    refs.push(Reference { kind: ReferenceKind::Strong, target: id.try_clone().map_err(|_| EnvironmentError::OutOfMemory)? });
                }
            }
            Ok(missing != 0)
        }
        let objects = self.services.objects.as_ref();
        loop {
            // The snapshot decoder verifies that all binding links are ordinary.
            // Only the ownership suffix can contain a strong link to these files.
            let saved = self.state.with(|s| s.saved_bindings.get(env)
                .map(|head| (head.version, head.owners.clone())));
            if let Some((version, owners)) = saved
                && objects.current_version(env).map_err(region::object_error)? == version
            {
                let mut refs = ObjectData::try_copy_references(&owners).map_err(|_| EnvironmentError::OutOfMemory)?;
                if !edit(&mut refs, private, own)? { return Ok(()); }
                match objects.replace_reference_suffix(env, version, refs) {
                    Ok(_) => return Ok(()),
                    Err(ObjectError::Conflict) => continue,
                    Err(ObjectError::Unsupported) => {}
                    Err(error) => return Err(region::object_error(error)),
                }
            }
            let mut record = objects.read(env, None).map_err(region::object_error)?;
            if !edit(&mut record.data.references, private, own)? { return Ok(()); }
            match objects.update_if_version(env, record.revision.version, record.data) {
                Err(ObjectError::Conflict) => continue,
                result => return result.map(|_| ()).map_err(region::object_error),
            }
        }
    }

    /// Release the creator's ownership while keeping ordinary bindings live.
    pub fn retain_region(
        &self,
        env: &ObjectId,
        private: &ObjectId,
    ) -> Result<(), EnvironmentError> {
        if env.kind != ENVIRONMENT_KIND || private.kind != crate::TRIAL_REGION_KIND {
            return Err(EnvironmentError::TypeMismatch);
        }
        self.own_private(env, private, false)
    }

    pub fn object_deleted(&self, id: &ObjectId) {
        if id.kind == "agent" {
            self.recipient_deleted(id);
        }
        if id.kind == ENVIRONMENT_KIND {
            let _ = self.services.events.unsubscribe(&default_subscription(id));
        }
        let affected = self.mark_deleted(id);
        self.reopen_deleted(affected);
        let _ = self.flush_events();
    }

    fn mark_deleted(&self, id: &ObjectId) -> Vec<(ObjectId, Arc<LiveTable>)> {
        self.state.with(|s| {
            // A provider read begun before this notice cannot seed the positive cache.
            s.target_delete_epoch = s.target_delete_epoch.wrapping_add(1);
            s.live_targets.remove(id);
            if !s.by_target.contains_key(id) || !s.deleted.insert(id.clone()) {
                return Vec::new();
            }
            s.by_target
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(|env| {
                    let live = s.tables.get(env)?;
                    live.stale.store(true, Ordering::Release);
                    live.generation.fetch_add(1, Ordering::Release);
                    Some((env.clone(), live))
                })
                .collect()
        })
    }

    fn reopen_deleted(&self, affected: Vec<(ObjectId, Arc<LiveTable>)>) {
        for (env, live) in affected {
            if let Some(observer) = self.binding_observer.get() { observer(&env); }
            live.table.with(|table| {
                if live.stale.load(Ordering::Acquire) && !live.closed.load(Ordering::Acquire) {
                    self.reconcile_table(&env, &live, table, &mut Effects::default());
                }
            });
        }
    }

    pub(crate) fn observe_slot(&self, env: &ObjectId, slot: Slot) -> Result<Binding, EnvironmentError> {
        self.with_live_targets(env, Some(&[slot]), |table, _| table.native_binding(slot))
    }

    fn observe_path_entry(
        &self, env: &ObjectId, path: &str, include_waiting: bool,
    ) -> Result<iface_environment::FileEntry, EnvironmentError> {
        use iface_environment::FileEntry;
        let lookup = |table: &mut BindingTable, _: &mut Effects| {
            let entry = table.lookup_path(path);
            if include_waiting && entry == FileEntry::Absent && path.starts_with('/')
                && let Some(slot) = table.waiting.slot(path)
            {
                return table.native_binding(slot).map(FileEntry::File);
            }
            Ok(entry)
        };
        if self.deletion_reader.get().is_some() {
            return self.with_live_targets(env, None, lookup);
        }
        let entry = self.with_table(env, lookup)?;
        if let FileEntry::File(binding) = &entry && !matches!(binding.target, Target::Open(_)) {
            // Reconcile the observed slot and repeat the lookup in case the path changed.
            return self.with_live_targets(env, Some(&[binding.slot]), lookup);
        }
        Ok(entry)
    }

    fn with_live_targets<T>(
        &self,
        env: &ObjectId,
        slots: Option<&[Slot]>,
        f: impl FnOnce(&mut BindingTable, &mut Effects) -> Result<T, EnvironmentError>,
    ) -> Result<T, EnvironmentError> {
        let watched = self.deletion_reader.get().is_some();
        let mut f = Some(f);
        loop {
            let mut references = BTreeSet::new();
            let mut generation = 0;
            let result = self.with_live_table(env, |live, table, effects| {
                generation = live.generation.load(Ordering::Acquire);
                if table.check_restored_targets {
                    references = table.indexed_targets();
                } else if !watched && table.has_object_targets {
                    references.extend(table.references(slots).cloned());
                }
                if references.is_empty() {
                    table.check_restored_targets = false;
                    return f.take().unwrap()(table, effects).map(Some);
                }
                Ok(None)
            })?;
            if let Some(result) = result {
                return Ok(result);
            }
            self.check_targets(references)?;
            let result = self.with_live_table(env, |live, table, effects| {
                if live.generation.load(Ordering::Acquire) != generation {
                    return Ok(None);
                }
                table.check_restored_targets = false;
                f.take().unwrap()(table, effects).map(Some)
            })?;
            if let Some(result) = result {
                return Ok(result);
            }
        }
    }

    fn check_targets(&self, references: BTreeSet<ObjectId>) -> Result<(), EnvironmentError> {
        let _phase = phase_scope(Phase::Reconcile, || self.services.clock.now_ns());
        for id in references {
            let stored = id.kind == ENVIRONMENT_KIND || id.kind == region::TRIAL_REGION_KIND;
            let epoch = if stored {
                None
            } else {
                let Some(epoch) = self
                    .state
                    .with(|s| (!s.live_targets.contains(&id)).then_some(s.target_delete_epoch))
                else {
                    continue;
                };
                Some(epoch)
            };
            let result = if stored {
                self.services.store.latest_version(&id).map(|_| ())
            } else {
                self.services.objects.current_version(&id).map(|_| ())
            };
            match result {
                Ok(()) if !stored => self.state.with(|s| {
                    // A delete can arrive while the provider read is in flight.
                    // Only a subscribed environment can retain positive answers.
                    if self.deletion_reader.get().is_some()
                        && epoch == Some(s.target_delete_epoch)
                        && s.by_target.contains_key(&id)
                        && !s.deleted.contains(&id)
                    {
                        if s.live_targets.len() >= 1024 {
                            s.live_targets.pop_first();
                        }
                        s.live_targets.insert(id);
                    }
                }),
                Ok(()) | Err(ObjectError::UnknownType | ObjectError::Unsupported) => {}
                Err(ObjectError::NotFound) => self.object_deleted(&id),
                Err(error) => return Err(region::object_error(error)),
            }
        }
        Ok(())
    }

    fn applied(
        &self,
        effects: &mut Effects,
        table: &BindingTable,
        env: &ObjectId,
        change: BindingChange,
    ) -> Result<(), EnvironmentError> {
        let slot = change.slot;
        let operation = change.operation();
        let name = table.name_of(slot)?;
        if operation == "filled"
            && table
                .resolve(slot)
                .is_ok_and(|b| !matches!(b.target, Target::Open(_)))
        {
            effects.wake.push(condition(env, name));
        }
        effects.events.push_back(self.pending_notice(Notice::Changed {
            environment: env.clone(),
            slot,
            name: name.into(),
            operation,
            transition: Some((change.before, change.after)),
        }));
        Ok(())
    }

    fn publish_file_updates(
        &self,
        env: &ObjectId,
        writer: &ObjectId,
        files: &[iface_environment::LocalFileUpdate],
        modified: &[Option<iface_environment::FileTime>],
        promote: Option<iface_environment::LocalFileId>,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, effects| {
            match table.publish_eofs(writer, files, modified) {
                Ok(changes) => {
                    if let Some(file) = promote && let Err(err) = table.mark_local_shared(file) {
                        return Ok(Err(err));
                    }
                    for change in changes {
                        self.applied(effects, table, env, change)?;
                    }
                    Ok(Ok(()))
                }
                Err(error) => Ok(Err(error)),
            }
        })
        .map_err(iface_environment::FilePathError::Environment)?
    }
    fn publish_local_backing(
        &self,
        env: &ObjectId,
        slot: Slot,
        expected: &Region,
        next: Region,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, effects| {
            table.check_window(slot, &next)?;
            match table.publish_local_backing(slot, expected, next) {
                Ok(Some(change)) => self.applied(effects, table, env, change)?,
                Ok(None) => (),
                Err(error) => return Ok(Err(error)),
            }
            Ok(Ok(()))
        })
        .map_err(iface_environment::FilePathError::Environment)?
    }

    fn new_id(&self, kind: &str) -> Result<ObjectId, EnvironmentError> {
        ObjectId::generate(kind, self.services.entropy.as_ref()).map_err(|_| EnvironmentError::Exhausted)
    }
    fn listen(
        &self,
        id: ObjectId,
        owner: &ObjectId,
        scope: ObjectScope,
        kind: &str,
        delivery: Delivery,
    ) -> Result<(), EnvironmentError> {
        self.services
            .events
            .subscribe(Subscription {
                id,
                owner: owner.clone(),
                delivery,
                coalesce: false,
                filter: Filter {
                    kind: Some(kind.into()),
                    scope,
                    attributes: Vec::new(),
                    semantic: None,
                },
            })
            .map_err(|_| EnvironmentError::Exhausted)
    }
    pub fn watch_deletions(&self) -> Result<(), EnvironmentError> {
        // Each assembly uses one private inbox for backing-object deletions.
        let reader = environment_inbox();
        if self.services.events.subscriptions(&reader).is_empty() {
            self.listen(
                self.new_id("subscription")?,
                &reader,
                ObjectScope::Any,
                "object.deleted",
                Delivery::Inbox,
            )?;
        }
        self.deletion_reader.call_once(|| reader);
        self.sync_inbox(true);
        Ok(())
    }
    pub(crate) fn watch_new_environment(
        &self,
        env: ObjectId,
        creator: &ObjectId,
    ) -> Result<ObjectId, EnvironmentError> {
        match self.listen(
            default_subscription(&env),
            creator,
            ObjectScope::Source(env.clone()),
            crate::ENVIRONMENT_MISSING,
            Delivery::Wake,
        ) {
            Ok(()) => Ok(env),
            Err(e) => {
                self.destroy(&env)?;
                Err(e)
            }
        }
    }
    // Return the lock count for an idle deletion-inbox check.
    fn sync_inbox(&self, force: bool) -> Option<u64> {
        let Some(reader) = self.deletion_reader.get() else {
            return Some(0);
        };
        if !force
            && !self.services.events.has_pending_delivery(reader)
            && !self.draining.load(Ordering::Acquire)
        {
            return Some(1);
        }
        loop {
            let mut overflow_invalidated = Vec::new();
            let (count, removed, affected) = self.deletion_drain.with(|_| {
                // Mark stale before another thread can observe an empty queue
                // and use a table admitted before this deletion.
                self.draining.store(true, Ordering::Release);
                let (events, overflow) = self.services.events.drain_with_overflow(
                    reader, Delivery::Inbox, 64,
                );
                let count = events.len();
                let mut removed = Vec::new();
                let mut affected = Vec::new();
                for event in events {
                    if event.kind == "object.deleted" {
                        affected.extend(self.mark_deleted(&event.source));
                        if event.source.kind == ENVIRONMENT_KIND || event.source.kind == "agent" {
                            removed.push(event.source);
                        }
                    }
                }
                if overflow {
                    // An inbox batch can be the surviving suffix of a deletion burst.
                    // Invalidate positive lookups and check indexed bindings on next use.
                    self.state.with(|s| {
                        s.target_delete_epoch = s.target_delete_epoch.wrapping_add(1);
                        s.live_targets.clear();
                        for env in s.by_environment.keys() {
                            if let Some(live) = s.tables.get(env) {
                                overflow_invalidated.push(env.clone());
                                live.recheck_targets.store(true, Ordering::Release);
                                live.generation.fetch_add(1, Ordering::Release);
                            }
                        }
                    });
                }
                self.draining.store(false, Ordering::Release);
                (count, removed, affected)
            });
            if let Some(observer) = self.binding_observer.get() {
                for env in overflow_invalidated { observer(&env); }
            }
            self.reopen_deleted(affected);
            for id in removed {
                if id.kind == "agent" {
                    self.recipient_deleted(&id);
                } else {
                    let _ = self.services.events.unsubscribe(&default_subscription(&id));
                }
            }
            if count != 0 {
                let _ = self.flush_outgoing();
            }
            if count != 64 {
                return None;
            }
        }
    }
    pub fn builtins(self: &Arc<Self>) -> Arc<dyn Builtins> {
        Arc::new(Catalog(self.clone()))
    }
    fn call_kernel(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let timing = self
            .metrics
            .as_ref()
            .filter(|(m, _)| m.enabled())
            .map(|(m, cpu)| {
                (
                    m,
                    cpu(),
                    self.services.clock.now_ns(),
                    iface_measure::names::register(&alloc::format!("kernel.call.{}", call.name)),
                )
            });
        let handler = self
            .state
            .with(|s| s.builtins.get(&call.name).map(|b| b.handler.clone()));
        let result = handler
            .as_ref()
            .unwrap_or(&self.services.kernel)
            .invoke(caller, call);
        if let Some((m, cpu, start, kind)) = timing {
            let time_ns = self.services.clock.now_ns();
            m.record(Record {
                time_ns,
                cpu,
                kind,
                object: Some(caller.agent.clone()),
                activity: Some(caller.activity.clone()),
                cause: None,
                value: time_ns.saturating_sub(start),
            });
        }
        result
    }

    /// Drain queued changes in mutation order, without calling the event or
    /// activity service under the table lock. On delivery failure the next
    /// operation (or an explicit retry here) continues at the same event.
    pub fn flush_events(&self) -> Result<(), EnvironmentError> {
        self.flush_outgoing()
    }

    fn flush_outgoing(&self) -> Result<(), EnvironmentError> {
        if !self.pending_effects.load(Ordering::Acquire) {
            return Ok(());
        }
        let (wake, drain) = self.state.with(|state| {
            let effects = &mut state.effects;
            let drain = !effects.delivering && !effects.events.is_empty();
            if drain {
                effects.delivering = true;
            }
            let wake = mem::take(&mut effects.wake);
            if effects.events.is_empty() {
                self.pending_effects.store(false, Ordering::Release);
            }
            (wake, drain)
        });
        for wait in wake {
            let _phase = phase_scope(Phase::Signal, || self.services.clock.now_ns());
            self.services.activities.signal(&wait);
        }
        if !drain {
            return Ok(());
        }
        loop {
            let next = self.state.with(|state| {
                let next = state.effects.events.pop_front();
                if next.is_none() {
                    state.effects.delivering = false;
                    self.pending_effects
                        .store(!state.effects.wake.is_empty(), Ordering::Release);
                }
                next
            });
            let Some(mut pending) = next else {
                return Ok(());
            };
            let delivery = phase_scope(Phase::EventDelivery, || self.services.clock.now_ns());
            let result = pending
                .event(self.services.entropy.as_ref())
                .map_err(|_| EnvironmentError::Exhausted)
                .and_then(|event| match self.services.events.publish(event) {
                    Ok(_) | Err(EventError::Duplicate) => Ok(()),
                    Err(_) => Err(EnvironmentError::Exhausted),
                });
            drop(delivery);
            if let Err(error) = result {
                self.state.with(|state| {
                    state.effects.events.push_front(pending);
                    self.pending_effects.store(true, Ordering::Release);
                    state.effects.delivering = false;
                });
                return Err(error);
            }
            if let Some((measurements, _)) = &self.metrics
                && let Some(record) = pending.measurement()
            {
                let _phase = phase_scope(Phase::Measurement, || self.services.clock.now_ns());
                measurements.record(record);
            }
        }
    }

    fn call_slot(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
        resume: Option<ResumeState>,
        before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
    ) -> Result<CallOutcome, CallError> {
        match self.resolve(env, slot).map(|b| b.target) {
            Ok(Target::Interface(i)) => return self.invoke_bound(caller, i, args),
            Ok(Target::Region(_) | Target::Open(TargetKind::Region)) => {
                return Err(CallError::InvalidArguments);
            }
            _ => {}
        }
        let resume = match resume {
            Some(resume) => resume,
            None => {
                self.services
                    .activities
                    .get(&caller.activity)
                    .map_err(|_| CallError::UnknownInterface)?
                    .resume
            }
        };
        match self
            .access_before_wait(
                env,
                slot,
                &caller.activity,
                resume,
                Access::Call(args.clone()),
                None,
                before,
            )
            .map_err(|_| CallError::UnknownInterface)?
        {
            BindingAccess::Waiting(_) => Ok(CallOutcome::Pending(caller.activity.clone())),
            BindingAccess::Bound(Binding {
                target: Target::Interface(i),
                ..
            }) => self.invoke_bound(caller, i, args),
            _ => Err(CallError::InvalidArguments),
        }
    }

    fn invoke_bound(
        &self,
        caller: &CallContext,
        interface: Interface,
        args: Vec<Value>,
    ) -> Result<CallOutcome, CallError> {
        match self.dispatch_call(caller, interface, args)? {
            iface_environment::Invocation::Outcome(outcome) => Ok(outcome),
            iface_environment::Invocation::Stream(call) => self.start_external(caller, call),
        }
    }
}

fn value_type(value: &Value) -> ValueType {
    match value {
        Value::Unit => ValueType::Unit,
        Value::Bool(_) => ValueType::Bool,
        Value::U64(_) => ValueType::U64,
        Value::I64(_) => ValueType::I64,
        Value::Text(_) => ValueType::Text,
        Value::Bytes(_) => ValueType::Bytes,
        Value::Object(_) => ValueType::Object,
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> ChangeSink for EnvironmentComponent<L> {
    fn changed(&self, change: ObjectChange) {
        if change.kind == ChangeKind::Deleted {
            self.object_deleted(&change.revision.id);
        }
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    // Page leases retain their targets in the object manager. The byte-borrow
    // protocol instead scopes its callback here, including COW materialization.
    fn retain_descriptors(&self, pins: &[BytePin]) -> Result<Vec<VersionHandle>, EnvironmentError> {
        pins.iter().filter(|p| p.target != p.source)
            .map(|p| self.services.objects.retain_version(&p.target).map_err(pin_error))
            .collect()
    }

    fn run_tracked_pins(
        &self,
        pins: &[BytePin],
        order: &[usize],
        run: &mut dyn FnMut(&mut [&mut [u8]], &mut [bool]),
    ) -> Result<(), EnvironmentError> {
        let _borrow = phase_scope(Phase::BorrowBytes, || self.services.clock.now_ns());
        let _descriptors = self.retain_descriptors(pins)?;
        let mut snapshots = Vec::new();
        let mut budget = crate::cache::BODY_BUDGET;
        self.services
            .objects
            .with_bytes_tracked(pins, &mut |sorted, marks| {
                let _compute = phase_scope(Phase::PinnedCompute, || self.services.clock.now_ns());
                if order.iter().copied().eq(0..order.len()) {
                    marks.fill(false);
                    run(sorted, marks);
                } else {
                    let mut written = alloc::vec![false; order.len()];
                    run(&mut request_buffers(sorted, order), &mut written);
                    for (mark, &i) in marks.iter_mut().zip(order) {
                        *mark = written[i];
                    }
                }
                let _copy = iface_object::CommitSpan::new(
                    self.services.store.commit_probe(),
                    "env_snapshot",
                    sorted.len(),
                );
                for (index, mark) in marks.iter().enumerate() {
                    let pin = &pins[index];
                    if *mark
                        && pin.write
                        && pin.target.id.kind == region::TRIAL_REGION_KIND
                        && let Some(version) = pin.target.version.checked_add(1)
                    {
                        let bytes = &*sorted[index];
                        let body = crate::cache::RegionEntry::pinned(
                            &pin.target,
                            bytes,
                            &mut budget,
                            || {
                                self.state
                                    .with(|s| s.regions.reusable_body(&pin.target, bytes.len()))
                            },
                        );
                        snapshots.push((body, version));
                    }
                }
            })
            .map_err(pin_error)?;
        // Expose a snapshot only after the object manager has published the
        // entire batch. A concurrent newer head always selects its own version.
        if !snapshots.is_empty() {
            let _cache = iface_object::CommitSpan::new(
                self.services.store.commit_probe(),
                "env_cache",
                snapshots.len(),
            );
            self.state.with(|s| {
                for (entry, version) in snapshots {
                    s.regions.remember(entry, version);
                }
            });
        }
        Ok(())
    }

    fn ordered_pins(
        &self,
        env: &ObjectId,
        requests: &[PinRequest],
    ) -> Result<(Vec<BytePin>, Vec<usize>), EnvironmentError> {
        let _phase = phase_scope(Phase::Pin, || self.services.clock.now_ns());
        // Slots have already been resolved by the fragment. An activity can
        // still use that snapshot after another activity has crossed a boundary.
        let writes = requests.iter().filter(|p| p.write && p.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND)
            .map(|p| p.object.clone()).collect();
        self.capture_volume_targets(env, &writes, None)?;
        let mut ordered = self.with_table(env, |table, _| {
            requests
                .iter()
                .enumerate()
                .map(|(index, p)| {
                    let id = table
                        .effective_object(&p.object)
                        .ok_or(EnvironmentError::Unknown)?;
                    Ok((id.clone(), index, p.write))
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if ordered.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(EnvironmentError::TypeMismatch);
        }
        ordered
            .into_iter()
            .map(|(id, index, write)| {
                let mut pin = self.mapping_pin(&id)?;
                if write && !pin.write {
                    return Err(EnvironmentError::Busy);
                }
                pin.write = write;
                Ok((pin, index))
            })
            .collect()
    }
}

fn request_buffers<'a>(sorted: &'a mut [&mut [u8]], order: &[usize]) -> Vec<&'a mut [u8]> {
    let mut indexed: Vec<_> = order.iter().copied().zip(sorted.iter_mut()).collect();
    indexed.sort_unstable_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, buf)| &mut **buf).collect()
}

fn pin_error(e: ObjectError) -> EnvironmentError {
    match e {
        ObjectError::Conflict => EnvironmentError::Busy,
        e => region::object_error(e),
    }
}

struct AtomicStep(Arc<dyn iface_object::AtomicPageStep>);

impl iface_environment::AtomicRegionStep for AtomicStep {
    fn byte_len(&self, operand: usize) -> usize {
        self.0.byte_len(operand)
    }

    fn with_words(&self, run: &mut dyn FnMut(&[&[AtomicU64]])) -> Result<(), EnvironmentError> {
        let mut result = None;
        self.0.with_operands(&mut |ops| {
            result = iface_object::AtomicOperand::with_writable(ops, &mut *run);
        });
        result.ok_or(EnvironmentError::TypeMismatch)
    }

    fn with_operands(
        &self,
        run: &mut dyn FnMut(&[iface_object::AtomicOperand<'_>]),
    ) -> Result<(), EnvironmentError> {
        self.0.with_operands(run);
        Ok(())
    }

    fn publish(&self, written: &[iface_environment::WrittenPages]) -> Result<(), EnvironmentError> {
        self.0.publish(written).map_err(pin_error)
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> RegionPins for EnvironmentComponent<L> {
    fn begin_atomic_step(
        &self, env: &ObjectId, requests: &[PinRequest], holder: Option<&ObjectId>,
    ) -> Result<iface_environment::AtomicAdmission, EnvironmentError> {
        use iface_environment::AtomicAdmission;
        use iface_object::AtomicPageAdmission;
        let (pins, order) = self.ordered_pins(env, requests)?;
        let mut indexed: Vec<_> = order.into_iter().zip(pins).collect();
        indexed.sort_unstable_by_key(|(index, _)| *index);
        let operands: Vec<_> = indexed.into_iter().map(|(_, pin)| pin).collect();
        match self.services.objects.clone().begin_atomic_pages(&operands, holder) {
            Ok(AtomicPageAdmission::Granted(step)) => Ok(AtomicAdmission::Granted(Arc::new(AtomicStep(step)))),
            Ok(AtomicPageAdmission::Contended(pin)) => Ok(AtomicAdmission::Contended(pin)),
            Err(ObjectError::Unsupported) => Ok(AtomicAdmission::Unsupported),
            Err(error) => Err(pin_error(error)),
        }
    }

    fn same_page_targets(
        &self,
        left: &ObjectId,
        right: &ObjectId,
        requests: &[PinRequest],
    ) -> bool {
        if left == right || requests.is_empty() {
            return true;
        }
        // Trial mode is fixed at publication. Read each table separately so
        // comparing two environments never holds their locks simultaneously.
        if [left, right].iter().all(|id| {
            self.tables.get(id).is_some_and(|live| {
                !live.closed.load(Ordering::Acquire)
                    && live.table.with(|table| !table.redirects_pins())
            })
        }) {
            return true;
        }
        // Ordinary environments use the requested object IDs directly. Keep
        // transformed IDs only when the left view actually redirects a pin.
        let Ok(overrides) = self.with_table(left, |table, _| {
            let mut changed = Vec::new();
            for (i, request) in requests.iter().enumerate() {
                let target = table.comparable_page_target(&request.object).ok_or(EnvironmentError::Unknown)?;
                if target != &request.object {
                    changed.push((i, target.clone()));
                }
            }
            Ok(changed)
        }) else { return false };
        self.with_table(right, |table, _| {
            let mut changed = overrides.iter().peekable();
            Ok(requests.iter().enumerate().all(|(i, request)| {
                let expected = changed.next_if(|(index, _)| *index == i)
                    .map_or(&request.object, |(_, target)| target);
                table.comparable_page_target(&request.object) == Some(expected)
            }))
        }).unwrap_or(false)
    }

    fn with_region_pages(
        &self,
        env: &ObjectId,
        requests: &[PinRequest],
        holder: Option<&ObjectId>,
        run: &mut iface_environment::PagedAccess<'_>,
    ) -> Result<iface_environment::PageAdmission, EnvironmentError> {
        use iface_environment::PageAdmission;
        let (pins, order) = self.ordered_pins(env, requests)?;
        let mut leases = Vec::with_capacity(pins.len());
        for (pin, index) in pins.iter().zip(order) {
            let objects = self.services.objects.clone();
            let acquired = match holder {
                Some(id) => objects.borrow_pages_for(pin, id),
                None => objects.borrow_pages(pin),
            };
            match acquired {
                Ok(lease) => leases.push((index, lease)),
                Err(ObjectError::Unsupported) => return Ok(PageAdmission::Unsupported),
                Err(ObjectError::Conflict) => return Ok(PageAdmission::Contended(pin.clone())),
                Err(error) => return Err(pin_error(error)),
            }
        }
        // Older providers can still execute a multi-object step using their
        // contiguous atomic transaction. Select the path before running code.
        if requests.iter().filter(|p| p.write).count() > 1
            && leases
                .iter_mut()
                .any(|(i, l)| requests[*i].write && l.group_member().is_none())
        {
            return Ok(PageAdmission::Unsupported);
        }
        leases.sort_unstable_by_key(|(index, _)| *index);
        let (views, revisions): (Vec<_>, Vec<_>) = leases
            .iter()
            .map(|(_, l)| (l.view().clone(), l.revision().clone()))
            .unzip();
        let changed = run(&views, &revisions);
        if changed.is_empty() {
            return Ok(PageAdmission::Completed);
        }
        let returned = agent_base::timing::now();
        if changed.len() != requests.len()
            || changed
                .iter()
                .zip(requests)
                .any(|(dirty, p)| !dirty.is_empty() && !p.write)
        {
            return Err(EnvironmentError::TypeMismatch);
        }
        // Release unchanged reads before publishing the write set.
        leases.retain(|(index, _)| !changed[*index].is_empty());
        if leases.is_empty() {
            return Ok(PageAdmission::Completed);
        }
        leases.sort_unstable_by(|(_, a), (_, b)| a.revision().id.cmp(&b.revision().id));
        let mut writes: Vec<_> = leases
            .iter_mut()
            .map(|(i, lease)| iface_object::LeaseWrite {
                lease: lease.as_mut(),
                pages: &changed[*i],
            })
            .collect();
        let _commit = iface_object::CommitSpan::new(
            self.services.store.commit_probe(),
            "stream_publish_pages",
            writes.iter().map(|w| w.pages.len()).sum(),
        );
        let publish = agent_base::timing::now();
        self.services
            .objects
            .commit_page_leases(&mut writes)
            .map_err(pin_error)?;
        if publish != 0 {
            let end = agent_base::timing::now();
            agent_base::timing::at(end, agent_base::timing::tracepoint::env::DIRTY_PUBLICATIONS, 1, writes.len() as u64);
            agent_base::timing::at(
                end,
                agent_base::timing::tracepoint::env::DIRTY_PUBLISH_WAIT_NS,
                end.saturating_sub(publish),
                0,
            );
            agent_base::timing::at(
                end,
                agent_base::timing::tracepoint::env::DIRTY_PUBLISH_SETUP_NS,
                publish.saturating_sub(returned),
                0,
            );
        }
        drop(writes);
        let mut published = leases.iter().filter_map(|(index, lease)| {
            let next = lease.revision();
            (next.id.kind == region::TRIAL_REGION_KIND && next.id == revisions[*index].id
                && next.version > revisions[*index].version).then_some(next)
        }).peekable();
        if published.peek().is_some() {
            self.state.with(|s| {
                for next in published {
                    s.regions.remember_direct(next);
                }
            });
        }
        Ok(PageAdmission::Completed)
    }

    fn with_fragment_pages(
        &self,
        env: &ObjectId,
        requests: &[PinRequest],
        run: &mut iface_environment::FragmentAccess<'_>,
    ) -> Result<(), EnvironmentError> {
        use iface_object::{PAGE_SIZE, RegionPages};
        // A page lease publishes one target. Byte transactions provide atomic
        // publication when a fragment can write several objects together.
        let (pins, order) = self.ordered_pins(env, requests)?;
        let snapshot = || {
            let mut revisions: Vec<_> = order.iter().copied().zip(&pins).collect();
            revisions.sort_unstable_by_key(|(index, _)| *index);
            revisions.into_iter().map(|(_, pin)| pin.target.clone()).collect()
        };
        if requests.iter().filter(|p| p.write).count() == 1 {
            let mut leases = Vec::with_capacity(pins.len());
            for pin in &pins {
                match self.services.objects.clone().borrow_pages(pin) {
                    Ok(lease) => leases.push(lease),
                    Err(ObjectError::Unsupported) => break,
                    Err(e) => return Err(pin_error(e)),
                }
            }
            if leases.len() == pins.len() {
                let mut bodies: Vec<_> = leases.iter().map(|l| l.view().to_bytes()).collect();
                let mut sorted: Vec<_> = bodies.iter_mut().map(Vec::as_mut_slice).collect();
                let mut pages = alloc::vec![iface_environment::WrittenPages::new(); pins.len()];
                run(
                    &mut request_buffers(&mut sorted, &order),
                    &mut pages,
                    &snapshot,
                );
                for (i, lease) in leases.iter_mut().enumerate() {
                    let marked = &pages[order[i]];
                    if marked.is_empty() {
                        continue;
                    }
                    if !pins[i].write {
                        return Err(EnvironmentError::TypeMismatch);
                    }
                    let mut changed = BTreeMap::new();
                    for &page in marked {
                        let from = page
                            .checked_mul(PAGE_SIZE)
                            .ok_or(EnvironmentError::OutOfBounds)?;
                        let end = from.saturating_add(PAGE_SIZE).min(bodies[i].len());
                        let bytes = bodies[i]
                            .get(from..end)
                            .filter(|b| !b.is_empty())
                            .ok_or(EnvironmentError::OutOfBounds)?;
                        changed.insert(
                            page,
                            RegionPages::page_from_bytes(bytes).map_err(pin_error)?,
                        );
                    }
                    lease.commit(&changed).map_err(pin_error)?;
                }
                return Ok(());
            }
        }
        self.run_tracked_pins(&pins, &order, &mut |buffers, marks| {
            let mut pages = alloc::vec![iface_environment::WrittenPages::new(); requests.len()];
            run(buffers, &mut pages, &snapshot);
            for (mark, written) in marks.iter_mut().zip(pages) {
                *mark = !written.is_empty();
            }
        })
    }
}

fn arguments_match(interface: &Interface, args: &[Value]) -> bool {
    args.iter()
        .map(value_type)
        .eq(interface.signature.parameters.iter().map(|p| p.kind))
}

fn inspect(
    table: &BindingTable,
    env: &ObjectId,
    slot: Slot,
    activity: &ObjectId,
    access: Access,
    first: Option<&Binding>,
) -> Result<BindingAccess, EnvironmentError> {
    if let Some(b) = first.or_else(|| table.resolve(slot).ok()) {
        match (&b.target, &access) {
            (_, Access::OpenPath(path)) if b.path.as_ref() != Some(path) && table.waiting.slot(path) != Some(slot) => {
                return Err(EnvironmentError::InvalidPath);
            }
            (Target::Open(_), _) => {}
            (Target::Region(r), Access::Memory { offset, length, .. }) => {
                if offset.checked_add(*length).is_none_or(|end| end > r.length) {
                    return Err(EnvironmentError::OutOfBounds);
                }
                return Ok(BindingAccess::Bound(b.clone()));
            }
            (Target::Interface(i), Access::Call(args)) if arguments_match(i, args) => {
                return Ok(BindingAccess::Bound(b.clone()));
            }
            (_, Access::OpenPath(_)) => {
                return Ok(BindingAccess::Bound(b.clone()));
            }
            _ => return Err(EnvironmentError::TypeMismatch),
        }
    }
    table
        .missing(env, activity, slot, access)?
        .map(BindingAccess::Waiting)
        .ok_or(EnvironmentError::Unknown)
}

fn activity_error(error: ActivityError) -> EnvironmentError {
    match error {
        ActivityError::Unknown => EnvironmentError::Unknown,
        ActivityError::Exhausted => EnvironmentError::Exhausted,
        ActivityError::InvalidTransition | ActivityError::DependencyCycle => {
            EnvironmentError::TypeMismatch
        }
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> Environments for EnvironmentComponent<L> {
    fn reap_ended_callers(&self) {
        self.sweep_requests();
    }
    fn tool_execution(&self, kernel_name: &str) -> ToolExecution {
        self.state.with(|state| {
            state.builtins
                .get(kernel_name)
                .map_or(ToolExecution::Caller, |builtin| builtin.tool_execution)
        })
    }
    fn prepare_builtin(&self, interface: &Interface) -> Option<iface_environment::PreparedBuiltin> {
        let Implementor::Kernel { name } = &interface.implementor else {
            return None;
        };
        self.state.with(|state| {
            let builtin = state.builtins.get(name)?;
            let words = builtin
                .words
                .as_ref()
                .filter(|_| {
                    builtin.signature.returns == interface.signature.returns
                        && builtin
                            .signature
                            .parameters
                            .iter()
                            .map(|p| p.kind)
                            .eq(interface.signature.parameters.iter().map(|p| p.kind))
                })
                .cloned();
            Some(iface_environment::PreparedBuiltin {
                name: name.clone(),
                handler: builtin.handler.clone(),
                words,
            })
        })
    }

    fn measuring_kernel_calls(&self) -> bool {
        self.metrics.as_ref().is_some_and(|(m, _)| m.enabled())
    }
    fn prepare_call(
        &self,
        caller: &CallContext,
        interface: Interface,
        args: Vec<Value>,
    ) -> Result<iface_environment::Invocation, CallError> {
        self.dispatch_call(caller, interface, args)
    }
    fn prepare_bound_call(
        &self,
        caller: &CallContext,
        interface: &Interface,
        args: &mut dyn ExactSizeIterator<Item = Value>,
    ) -> Result<iface_environment::Invocation, CallError> {
        if let Implementor::Agent(agent) = &interface.implementor {
            return self.agent_call(caller, agent, &interface.signature.parameters, interface.signature.returns.clone(), args);
        }
        self.dispatch_call(caller, interface.clone(), args.collect())
    }
    fn observe_binding_changes(&self, observer: iface_environment::BindingInvalidation) {
        self.binding_observer.call_once(|| observer);
    }

    fn install_shared_file_snapshots(
        &self, source: alloc::sync::Weak<dyn iface_environment::SharedFileSnapshots>,
    ) -> Result<(), EnvironmentError> {
        if self.shared_file_source.call_once(|| source.clone()).ptr_eq(&source) {
            Ok(())
        } else {
            Err(EnvironmentError::Busy)
        }
    }
    fn install_stream_calls(
        &self,
        calls: Arc<dyn iface_environment::StreamCalls>,
    ) -> Result<(), EnvironmentError> {
        self.state.with(|s| {
            if s.stream_calls.is_some() {
                return Err(EnvironmentError::Busy);
            }
            s.stream_calls = Some(calls);
            Ok(())
        })
    }
    fn reply(
        &self,
        activity: &ObjectId,
        request: &ObjectId,
        agent: &ObjectId,
        values: &[Value],
    ) -> Result<(), CallError> {
        self.complete_agent(activity, request, agent, values)
    }
    fn recipient_deleted(&self, recipient: &ObjectId) {
        EnvironmentComponent::recipient_deleted(self, recipient);
    }

    fn reply_ready(&self, activity: &ObjectId, request: &ObjectId) -> bool {
        self.check_reply_caller(activity, request);
        if let Some(child) = stream_reply_child(request) {
            return self
                .state
                .with(|s| s.stream_calls.clone())
                .is_some_and(|backend| backend.reply_ready(activity, &child));
        }
        self.state.with(|s| {
            s.requests
                .get(request)
                .is_some_and(|r| &r.caller == activity && r.result.is_some())
        })
    }
    fn take_reply_result(
        &self,
        activity: &ObjectId,
        request: &ObjectId,
    ) -> Option<Result<Vec<Value>, CallError>> {
        self.check_reply_caller(activity, request);
        if let Some(child) = stream_reply_child(request) {
            let activities = self.services.activities.as_ref();
            let backend = self.state.with(|s| s.stream_calls.clone())?;
            let reply = backend.take_reply(activity, &child)?;
            // Concurrent parent termination can already have reclaimed the record.
            let _ = activities.release(&child, ReleaseWhen::Now);
            return Some(reply);
        }
        self.remove_request(activity, request, true)?.result
    }
    fn access(
        &self,
        env: &ObjectId,
        slot: Slot,
        activity: &ObjectId,
        resume: ResumeState,
        access: Access,
    ) -> Result<BindingAccess, EnvironmentError> {
        self.access_with_summary(env, slot, activity, resume, access, None)
    }
    fn fragment_binding_wait(
        self: Arc<Self>, env: &ObjectId, slot: Slot,
    ) -> Result<Option<Arc<dyn iface_environment::FragmentBindingWait>>, EnvironmentError> {
        let first = self.with_live_table(env, |live, table, _| {
            fragment_wait::FirstFill::arm(live, table, slot)
        })?;
        Ok(Some(Arc::new(fragment_wait::FragmentWait {
            provider: self, environment: env.clone(), slot, first,
        })))
    }
    fn access_with_summary(
        &self,
        env: &ObjectId,
        slot: Slot,
        activity: &ObjectId,
        resume: ResumeState,
        access: Access,
        summary: Option<&str>,
    ) -> Result<BindingAccess, EnvironmentError> {
        self.access_before_wait(env, slot, activity, resume, access, summary, &mut || Ok(()))
    }
    fn access_before_wait(
        &self,
        env: &ObjectId,
        slot: Slot,
        activity: &ObjectId,
        resume: ResumeState,
        access: Access,
        summary: Option<&str>,
        before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
    ) -> Result<BindingAccess, EnvironmentError> {
        self.access_slot(env, slot, activity, resume, access, summary, before, None)
    }

    fn create(&self) -> Result<ObjectId, EnvironmentError> {
        let assemble = phase_scope(Phase::Table, || self.services.clock.now_ns());
        let data = self.state.with(|s| {
            if let Some((_, data)) = &s.prototype {
                return Ok(data.clone());
            }
            let mut table = BindingTable::default();
            for (name, builtin) in &s.builtins {
                let slot = table.declare(name, TargetKind::Interface, None)?;
                table.bind(
                    slot,
                    Target::Interface(Interface {
                        signature: builtin.signature.clone(),
                        implementor: Implementor::Kernel { name: name.clone() },
                    }),
                )?;
            }
            let data = table.save().encode().map_err(region::object_error)?;
            s.prototype = Some((table.into_builtin_slots(), data.clone()));
            Ok::<_, EnvironmentError>(data)
        })?;
        drop(assemble);
        if iface_environment::timing::ENABLED {
            // Time the complete publication separately from provider admission.
            let _commit = phase_scope(Phase::CommitAndDeliver, || self.services.clock.now_ns());
            let mut data = Some(data);
            let mut created = Err(ObjectError::Storage);
            self.services
                .objects
                .try_batch_changes(&mut || {
                    let _create = phase_scope(Phase::CreateObject, || self.services.clock.now_ns());
                    created = self
                        .services
                        .objects
                        .create(ENVIRONMENT_KIND, data.take().unwrap());
                })
                .map_err(region::object_error)?;
            return Ok(created.map_err(region::object_error)?.id);
        }
        let _phase = phase_scope(Phase::CreateObject, || self.services.clock.now_ns());
        Ok(self
            .services
            .objects
            .create(ENVIRONMENT_KIND, data)
            .map_err(region::object_error)?
            .id)
    }
    fn create_for(&self, creator: &ObjectId) -> Result<ObjectId, EnvironmentError> {
        self.watch_new_environment(self.create()?, creator)
    }

    fn declare(
        &self,
        env: &ObjectId,
        name: &str,
        kind: TargetKind,
        path: Option<&str>,
    ) -> Result<Slot, EnvironmentError> {
        let slot = self.with_table(env, |table, effects| {
            self.declare_in_table(env, table, effects, name, kind, path)
        })?;
        let _ = self.flush_events();
        Ok(slot)
    }

    fn find(&self, env: &ObjectId, name: &str) -> Result<Slot, EnvironmentError> {
        self.with_table(env, |table, _| table.find(name))
    }
    fn resolve(&self, env: &ObjectId, slot: Slot) -> Result<Binding, EnvironmentError> {
        let mut binding = self.observe_slot(env, slot)?;
        self.capture_bindings(env, core::iter::once(&mut binding))?;
        Ok(binding)
    }
    fn list(&self, env: &ObjectId) -> Result<Vec<BindingInfo>, EnvironmentError> {
        let mut entries: Vec<_> = self.with_live_targets(env, None, |table, _| {
            let mut items: Vec<_> = table.entries().map(binding_info).collect();
            for (slot, path, _) in table.waiting.iter() {
                let index = items.binary_search_by_key(&slot, |item| item.binding.slot)
                    .expect("waiting slot is a live native binding");
                items[index].binding.path = Some(path.into());
            }
            Ok(items)
        })?;
        self.add_builtin_docs(&mut entries);
        self.capture_bindings(env, entries.iter_mut().map(|e| &mut e.binding))?;
        Ok(entries)
    }
    fn interface_bindings(&self, env: &ObjectId) -> Result<Vec<BindingInfo>, EnvironmentError> {
        let mut entries: Vec<_> = self.with_live_targets(env, None, |table, _| {
            Ok(table.entries()
                .filter(|entry| matches!(entry.binding.target, Target::Interface(_)))
                .map(binding_info)
                .collect())
        })?;
        self.add_builtin_docs(&mut entries);
        Ok(entries)
    }
    fn region_bindings(&self, env: &ObjectId) -> Result<Vec<(Slot, Region)>, EnvironmentError> {
        let mut observed = self.observe_region_mappings(env)?;
        self.capture_regions(env, observed.entries.iter_mut().map(|(_, region)| region), observed.trial_volume_epoch)?;
        Ok(observed.entries)
    }
    fn observe_region_mappings(&self, env: &ObjectId) -> Result<iface_environment::RegionMappings, EnvironmentError> {
        let snapshot = self.image_region_mappings(env)?;
        let mut entries = Vec::new();
        entries.try_reserve_exact(snapshot.entries().count()).map_err(|_| EnvironmentError::OutOfMemory)?;
        for (slot, region, _) in snapshot.entries() {
            entries.push((slot, region.try_clone()?));
        }
        Ok(iface_environment::RegionMappings { entries, trial_volume_epoch: snapshot.trial_volume_epoch })
    }
    fn image_region_mappings(&self, env: &ObjectId) -> Result<iface_environment::ImageRegionMappings, EnvironmentError> {
        self.with_live_targets(env, None, |table, _| table.image_regions())
    }
    fn capture_writable_region(&self, env: &ObjectId, region: &Region, mapped_epoch: Option<u64>) -> Result<Region, EnvironmentError> {
        let mut result = region.clone();
        self.capture_regions(env, core::iter::once(&mut result), mapped_epoch)?;
        if result.object.kind == region::TRIAL_REGION_KIND && self.state.with(|s| s.sealed_input(&result.object)) {
            return Err(EnvironmentError::Busy);
        }
        Ok(result)
    }
    fn describe_binding(
        &self,
        env: &ObjectId,
        slot: Slot,
    ) -> Result<BindingInfo, EnvironmentError> {
        let mut info = self.with_live_targets(env, Some(&[slot]), |table, _| {
            let mut info = binding_info(table.entry(slot)?);
            table.restore_native_path(&mut info.binding);
            Ok(info)
        })?;
        self.capture_bindings(env, core::iter::once(&mut info.binding))?;
        self.state.with(|s| s.add_builtin_doc(&mut info));
        Ok(info)
    }
    fn remember_fragment_slots(
        &self,
        env: &ObjectId,
        hash: iface_object::ContentHash,
        slots: Vec<Slot>,
    ) -> Result<(), EnvironmentError> {
        self.with_table(env, |table, _| {
            table.fragment_slots.entry(hash).or_insert(slots);
            Ok(())
        })
    }

    fn fragment_bindings(
        &self,
        env: &ObjectId,
        hash: iface_object::ContentHash,
    ) -> Result<Option<Vec<Binding>>, EnvironmentError> {
        let mut bindings: Option<Vec<Binding>> = self.with_live_targets(env, None, |table, _| {
            let Some(slots) = table.fragment_slots.get(&hash) else {
                return Ok(None);
            };
            // A removed name keeps its number. First use after removal must
            // redeclare it open, just as a cold submission would.
            Ok(slots
                .iter()
                .map(|&slot| table.native_binding(slot).ok())
                .collect())
        })?;
        if let Some(rows) = &mut bindings { self.capture_bindings(env, rows)?; }
        Ok(bindings)
    }

    fn load_fragment_bindings(
        &self,
        env: &ObjectId,
        hash: iface_object::ContentHash,
        names: &mut dyn ExactSizeIterator<Item = (&str, TargetKind)>,
    ) -> Result<Vec<Binding>, EnvironmentError> {
        let mut declared = false;
        let result = self.with_live_targets(env, None, |table, effects| {
            let read = |table: &BindingTable, slot| {
                let binding = {
                    let _lookup = phase_scope(Phase::SlotRead, || self.services.clock.now_ns());
                    table.resolve(slot)?
                };
                let mut native = binding.clone();
                table.restore_native_path(&mut native);
                Ok::<_, EnvironmentError>(native)
            };
            if let Some(slots) = table.fragment_slots.get(&hash)
                && let Some(bindings) = slots.iter().map(|slot| read(table, *slot).ok()).collect()
            {
                return Ok(bindings);
            }
            let mut slots = Vec::with_capacity(names.len());
            let mut bindings = Vec::with_capacity(names.len());
            for (name, kind) in names {
                let existing = table.find(name).ok();
                let slot = table.declare(name, kind, None)?;
                if existing.is_none() {
                    declared = true;
                    self.change(effects, env, slot, name, "declared");
                }
                slots.push(slot);
                bindings.push(read(table, slot)?);
            }
            table.fragment_slots.insert(hash, slots);
            Ok(bindings)
        });
        if declared {
            let _ = self.flush_events();
        }
        let mut bindings = result?;
        self.capture_bindings(env, &mut bindings)?;
        Ok(bindings)
    }

    fn resolve_many(
        &self,
        env: &ObjectId,
        slots: &[Slot],
    ) -> Result<Vec<Binding>, EnvironmentError> {
        let mut bindings: Vec<_> = self.with_live_targets(env, Some(slots), |table, _| {
            slots.iter().map(|slot| table.native_binding(*slot)).collect()
        })?;
        self.capture_bindings(env, &mut bindings)?;
        Ok(bindings)
    }
    fn bind(&self, env: &ObjectId, slot: Slot, target: Target) -> Result<(), EnvironmentError> {
        self.bind_documented(env, slot, target, None)
    }
    fn bind_documented(
        &self,
        env: &ObjectId,
        slot: Slot,
        target: Target,
        doc: Option<CallDoc>,
    ) -> Result<(), EnvironmentError> {
        self.bind_target(env, slot, target, doc, false, None)
    }
    fn fill_if_open(
        &self,
        env: &ObjectId,
        slot: Slot,
        target: Target,
    ) -> Result<(), EnvironmentError> {
        self.bind_target(env, slot, target, None, true, None)
    }
    fn fill_new_file(
        &self,
        env: &ObjectId,
        slot: Slot,
        region: Region,
        initialize: &dyn Fn(&Region),
    ) -> Result<(), EnvironmentError> {
        self.bind_target(env, slot, Target::Region(region), None, true, Some(initialize))
    }
    fn remove(&self, env: &ObjectId, slot: Slot) -> Result<(), EnvironmentError> {
        self.with_table(env, |table, _| table.remove(slot))
    }
    fn boundary_revision(&self, env: &ObjectId) -> Option<iface_environment::BoundaryRevision> {
        let watched = self.deletion_reader.get().is_some();
        self.with_live_table(env, |live, table, _| {
            let revision = iface_environment::BoundaryRevision::capture(&live.generation);
            Ok((!live.stale.load(Ordering::Acquire)
                && !live.closed.load(Ordering::Acquire)
                && !table.has_pending()
                && !table.check_restored_targets
                && (watched || !table.has_object_targets))
                .then_some(revision))
        })
        .ok()
        .flatten()
    }

    fn boundary(&self, env: &ObjectId) -> Result<(), EnvironmentError> {
        self.with_live_targets(env, None, |table, effects| {
            for change in table.boundary() {
                self.applied(effects, table, env, change)?;
            }
            Ok(())
        })?;
        let _ = self.flush_events();
        Ok(())
    }
    fn fork(&self, env: &ObjectId, mode: ForkMode) -> Result<ObjectId, EnvironmentError> {
        let (snapshot, _pins, _live) = self.capture_for_copy(env, mode == ForkMode::Shared)?;
        snapshot.create_copy(self.services.objects.as_ref(), Some(mode))
    }
    fn save(&self, env: &ObjectId) -> Result<ObjectVersion, EnvironmentError> {
        let objects = self.services.objects.as_ref();
        loop {
            let previous = objects.read(env, None).map_err(region::object_error)?;
            let expected = previous.revision.version;
            let (snapshot, pins, live) = self.capture_for_copy(env, true)?;
            let mut data = snapshot.encode().map_err(region::object_error)?;
            let pins = if pins.is_empty() {
                None
            } else {
                let pins: Arc<[VersionHandle]> = pins.into();
                live.captured_sources.with(|slot| *slot = Some(Arc::downgrade(&pins)));
                Some(pins)
            };
            data.references.extend(
                previous
                    .data
                    .references
                    .into_iter()
                    .filter(|r| r.kind == ReferenceKind::Strong),
            );
            // A newer save must not be overwritten with the stale capture.
            let version = match objects.update_if_version(env, expected, data) {
                Err(ObjectError::Conflict) => continue,
                result => result.map_err(region::object_error)?,
            };
            let revision = ObjectVersion { id: env.clone(), version };
            // This capture already holds every shared source. Attach them
            // to the exact stored row without decoding the row a second time.
            let handle = match self.services.store.retain_version(&revision) {
                // Concurrent saves can advance past the retention window before admission.
                // The next head read also detects a concurrent destruction.
                Err(ObjectError::NotFound) if objects.read(env, None)
                    .map_err(region::object_error)?.revision.version > version => continue,
                result => result.map_err(region::object_error)?,
            };
            let handle = match pins {
                Some(pins) => handle.with_lease(Arc::new(pins)),
                None => handle,
            };
            // The captured table stays alive during publication. Destruction
            // closes it before removing either its stored row or its saved pins.
            live.saves.with(|saves| {
                if live.closed.load(Ordering::Acquire) {
                    return Err(EnvironmentError::Unknown);
                }
                saves.insert(version, handle);
                Ok(())
            })?;
            return Ok(revision);
        }
    }
    fn release_save(&self, revision: &ObjectVersion) -> Result<(), EnvironmentError> {
        let pin = self.with_live_table(&revision.id, |live, _, _| {
            Ok(live.saves.with(|saves| saves.remove(&revision.version)))
        })?;
        drop(pin);
        Ok(())
    }

    fn destroy(&self, env: &ObjectId) -> Result<(), EnvironmentError> {
        if env.kind != ENVIRONMENT_KIND {
            return Err(EnvironmentError::TypeMismatch);
        }
        self.services
            .objects
            .delete(env)
            .map_err(region::object_error)?;
        let _ = self.flush_events();
        Ok(())
    }
    fn mapping_pin(&self, id: &ObjectId) -> Result<BytePin, EnvironmentError> {
        let target = if id.kind == region::TRIAL_REGION_KIND {
            // The registered region provider stores its authoritative head here.
            ObjectVersion {
                id: id.clone(),
                version: crate::provider::region_head(
                    self.services.store.as_ref(),
                    self.state.as_ref(),
                    id,
                )
                .map_err(pin_error)?,
            }
        } else {
            ObjectVersion {
                id: id.clone(),
                version: self.services.objects.current_version(id).map_err(pin_error)?,
            }
        };
        let mut source = target.clone();
        let mut write = true;
        let mut _descriptor = None;
        let mut seen = BTreeSet::new();
        while source.id.kind == region::TRIAL_REGION_KIND {
            if source == target && self.state.with(|s| {
                write = !s.sealed_input(id);
                s.regions.direct(id, target.version)
            }) {
                break;
            }
            if !seen.insert((source.id.clone(), source.version)) {
                return Err(EnvironmentError::TypeMismatch);
            }
            let next = self.services.store.region_source(&source).map_err(pin_error)?;
            let Some(next) = next else {
                if source == target {
                    self.state.with(|s| s.regions.remember_direct(&target));
                }
                break;
            };
            if source == target {
                _descriptor = Some(self.services.objects.retain_version(&target).map_err(pin_error)?);
            }
            source = next;
        }
        Ok(BytePin { target, source, write })
    }
    fn finish_tool_volume_mount(&self, env: &ObjectId) -> Result<(), EnvironmentError> {
        self.with_table(env, |table, _| {
            self.volume_slots.with(|cache| {
                if let Some(shared) = table.share_volume(cache.as_ref()) {
                    *cache = Some(shared);
                }
            });
            Ok(())
        })
    }
    fn file_view(&self, env: &ObjectId) -> Result<Vec<Binding>, EnvironmentError> {
        let mut bindings = self.observe_file_view(env)?;
        self.capture_bindings(env, &mut bindings)?;
        Ok(bindings)
    }
    fn observe_file_view(&self, env: &ObjectId) -> Result<Vec<Binding>, EnvironmentError> {
        self.with_live_targets(env, None, |table, _| Ok(table.file_view().cloned().collect()))
    }
    fn observe_directory_children(
        &self, env: &ObjectId, prefix: &str,
    ) -> Result<BTreeMap<String, iface_environment::DirectoryChild>, EnvironmentError> {
        self.with_live_targets(env, None, |table, _| table.directory_children(prefix))
    }
    fn visit_directory_children(
        &self, env: &ObjectId, prefix: &str,
        visit: &mut dyn FnMut(&str, Option<&Binding>) -> Result<(), EnvironmentError>,
    ) -> Result<(), EnvironmentError> {
        self.with_live_targets(env, None, |table, _| table.visit_directory_children(prefix, visit))
    }
    fn probe_file_path(
        &self, env: &ObjectId, path: &str, missing_name: Option<&str>,
    ) -> Result<iface_environment::FileEntry, iface_environment::FilePathError> {
        let probe = match missing_name {
            Some(name) => PathProbe::Reserve { name: MissingName::Explicit(name), create_mode: None },
            None => PathProbe::Lookup,
        };
        self.probe_linux_path(env, path, probe).map(|observation| observation.entry)
    }

    fn observe_file_path(
        &self, env: &ObjectId, path: &str,
    ) -> Result<iface_environment::FileObservation, iface_environment::FilePathError> {
        self.probe_linux_path(env, path, PathProbe::Observe)
    }

    fn probe_open_path(
        &self, env: &ObjectId, path: &str, name: &str, create_mode: Option<u16>,
    ) -> Result<iface_environment::FileEntry, iface_environment::FilePathError> {
        self.probe_linux_path(env, path, PathProbe::Reserve { name: MissingName::Explicit(name), create_mode })
            .map(|observation| observation.entry)
    }

    fn probe_external_open(
        &self, env: &ObjectId, path: &str, create_mode: Option<u16>,
    ) -> Result<iface_environment::FileEntry, iface_environment::FilePathError> {
        self.probe_linux_path(env, path, PathProbe::Reserve { name: MissingName::ExternalOpen, create_mode })
            .map(|observation| observation.entry)
    }

    fn lookup_file(
        &self,
        env: &ObjectId,
        path: &str,
    ) -> Result<iface_environment::FileEntry, EnvironmentError> {
        self.capture_entry(env, self.observe_path_entry(env, path, false)?)
    }
    fn observe_native_file(&self, env: &ObjectId, path: &str) -> Result<iface_environment::FileEntry, EnvironmentError> {
        self.observe_path_entry(env, path, true)
    }
    fn file_time_origin(&self) -> Option<(u64, u64)> {
        self.file_clock
    }

    fn file_times(
        &self,
        env: &ObjectId,
        target: iface_environment::FileTimeTarget<'_>,
    ) -> Result<iface_environment::FileTimes, iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.file_times(target)))
            .map_err(iface_environment::FilePathError::Environment)?
    }

    fn set_file_times(
        &self,
        env: &ObjectId,
        target: iface_environment::FileTimeTarget<'_>,
        times: iface_environment::FileTimeEdit,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.set_times(target, times)))
            .map_err(iface_environment::FilePathError::Environment)?
    }

    fn file_mode(&self, env: &ObjectId, path: &str) -> Result<Option<u16>, EnvironmentError> {
        self.with_table(env, |t, _| Ok(t.modes.get(path).map(|m| m & !crate::table::DIRECTORY)))
    }
    fn parents_searchable(&self, env: &ObjectId, path: &str) -> Result<bool, EnvironmentError> {
        self.with_table(env, |table, _| {
            Ok(iface_environment::path_ancestors(path)
                .all(|dir| table.modes.get(dir).is_none_or(|mode| mode & 0o100 != 0)))
        })
    }
    fn chmod(&self, env: &ObjectId, path: &str, mode: u16) -> Result<(), EnvironmentError> {
        use iface_environment::FileEntry;
        self.with_table(env, |t, _| {
            let entry = t.lookup_path(path);
            if !crate::table::valid_mode(mode, matches!(entry, FileEntry::Directory)) {
                return Err(EnvironmentError::OutOfBounds);
            }
            let tag = match entry {
                FileEntry::Directory => crate::table::DIRECTORY,
                FileEntry::File(b) => {
                    if let Target::Region(region) = &b.target {
                        t.chmod_file(path, region, mode)?;
                        if let Some(now) = self.file_now() { t.stamp_entry(path, now, false); }
                        return Ok(());
                    }
                    0
                }
                FileEntry::Absent => return Err(EnvironmentError::Unknown),
            };
            t.modes.insert(path.into(), tag | mode);
            if let Some(now) = self.file_now() { t.stamp_entry(path, now, false); }
            Ok(())
        })
    }
    fn mkdir(&self, env: &ObjectId, path: &str, mode: u16) -> Result<(), EnvironmentError> {
        use iface_environment::FileEntry;
        self.with_table(env, |t, _| {
            if !crate::table::valid_mode(mode, true)
                || !path.starts_with('/')
                || path[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | "..") || part.contains('\0'))
            {
                return Err(EnvironmentError::InvalidPath);
            }
            if t.is_symlink(path) || t.lookup_path(path) != FileEntry::Absent {
                return Err(EnvironmentError::Busy);
            }
            let (parent, _) = path.rsplit_once('/').ok_or(EnvironmentError::InvalidPath)?;
            let parent = if parent.is_empty() { "/" } else { parent };
            match t.lookup_path(parent) {
                FileEntry::Directory => (),
                FileEntry::Absent => return Err(EnvironmentError::Unknown),
                FileEntry::File(_) => return Err(EnvironmentError::TypeMismatch),
            }
            t.nodes.introduce(path, true)?;
            t.claim_file_name(path);
            // Sample inheritance under the same table lock that publishes the child.
            let inherited = t.modes.get(parent).copied().unwrap_or(0) & crate::table::SETGID;
            t.modes.insert(path.into(), crate::table::DIRECTORY | inherited | mode);
            if let Some(now) = self.file_now() { t.stamp_created(path, now); }
            Ok(())
        })
    }
    fn grant_workspace(
        &self,
        env: &ObjectId,
        writable: u64,
        capacity: u64,
        inputs: &[(Slot, ObjectVersion)],
    ) -> Result<(), EnvironmentError> {
        // The owner calls this before exposing the private view. Check the
        // immutable descriptor chain without holding a table lock or reading
        // file bodies, then revalidate every live slot together.
        let grants = self.with_table(env, |table, _| {
            inputs.iter().map(|(slot, _)| Ok((*slot, table.region(*slot)?.clone())))
                .collect::<Result<Vec<_>, EnvironmentError>>()
        })?;
        for ((_, r), (_, revision)) in grants.iter().zip(inputs) {
            if r.object.kind != region::TRIAL_REGION_KIND {
                return Err(EnvironmentError::TypeMismatch);
            }
            let pin = self.mapping_pin(&r.object)?;
            if !pin.write || pin.source != *revision || pin.source == pin.target {
                return Err(EnvironmentError::TypeMismatch);
            }
        }
        let guards = self.with_table(env, |table, _| {
            table.grant_workspace(writable, capacity, &grants)
        })?;
        if !guards.is_empty() {
            self.state.with(|s| s.input_guards.extend(guards));
        }
        Ok(())
    }
    fn set_local_directory(
        &self,
        env: &ObjectId,
        path: &str,
        policy: Option<iface_environment::LocalDirectory>,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |t, _| Ok(t.set_local_dir(path, policy)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn local_directory(
        &self,
        env: &ObjectId,
        path: &str,
    ) -> Result<Option<iface_environment::LocalDirectory>, iface_environment::FilePathError> {
        self.with_table(env, |t, _| Ok(t.local_policy(path)))
            .map_err(iface_environment::FilePathError::Environment)
    }
    fn directory_inode(
        &self, env: &ObjectId, path: &str,
    ) -> Result<Option<u64>, iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(if table.is_symlink(path) { None } else { table.nodes.inode(path) }))
            .map_err(iface_environment::FilePathError::Environment)
    }

    fn file_link_state(&self, env: &ObjectId) -> Option<iface_environment::FileLinkState> {
        self.with_live_table(env, |live, table, _| {
            let state = live.link_observer.call_once(|| table.symlinks.is_none().then(|| Arc::new(AtomicBool::new(false))));
            Ok(state.clone().map(iface_environment::FileLinkState::observe))
        }).ok().flatten()
    }

    fn file_symlinks(
        &self, env: &ObjectId,
    ) -> Result<Option<Arc<BTreeMap<String, iface_environment::FileSymlink>>>, EnvironmentError> {
        self.with_table(env, |table, _| Ok(table.symlinks.clone()))
    }

    fn create_symlink(
        &self, env: &ObjectId, path: &str, target: &[u8],
    ) -> Result<bool, iface_environment::FilePathError> {
        self.with_live_table(env, |live, table, _| {
            let result = table.create_symlink(path, target);
            if result == Ok(true) {
                if let Some(now) = self.file_now() { table.stamp_created(path, now); }
                live.invalidate_link_observer();
            }
            Ok(result)
        }).map_err(iface_environment::FilePathError::Environment)?
    }

    fn bind_file_device(
        &self,
        env: &ObjectId,
        path: &str,
        kernel_call: &str,
    ) -> Result<bool, iface_environment::FilePathError> {
        use iface_environment::FilePathError;
        let signature = self.state.with(|s| s.builtins.get(kernel_call).map(|b| b.signature.clone()))
            .ok_or(FilePathError::Unsupported)?;
        let interface = Interface {
            signature,
            implementor: Implementor::Kernel { name: kernel_call.into() },
        };
        let created = self.with_table(env, |table, effects| {
            let (created, change) = match table.bind_device(path, interface) {
                Ok(result) => result,
                Err(error) => return Ok(Err(error)),
            };
            if let Some(change) = change {
                self.applied(effects, table, env, change)?;
            }
            if created && let Some(now) = self.file_now() {
                table.stamp_created(path, now);
            }
            Ok(Ok(created))
        }).map_err(FilePathError::Environment)??;
        if created { let _ = self.flush_events(); }
        Ok(created)
    }

    fn create_local_file(
        &self,
        env: &ObjectId,
        path: &str,
        mode: u16,
        prepared: Region,
    ) -> Result<iface_environment::LocalCreate, iface_environment::FilePathError> {
        self.with_table(env, |t, effects| {
            let (created, change) = match t.create_local(path, mode, prepared) {
                Ok(result) => result,
                Err(e) => return Ok(Err(e)),
            };
            if let Some(change) = change {
                self.applied(effects, t, env, change)?;
            }
            if matches!(created, iface_environment::LocalCreate::Created(_)) && let Some(now) = self.file_now() {
                t.stamp_created(path, now);
            }
            Ok(Ok(created))
        })
        .map_err(iface_environment::FilePathError::Environment)?
    }
    fn grow_local_file(
        &self,
        env: &ObjectId,
        slot: Slot,
        expected: &Region,
        capacity: u64,
    ) -> Result<(), iface_environment::FilePathError> {
        if expected.offset != 0 {
            return Err(iface_environment::FilePathError::InvalidPath);
        }
        self.publish_local_backing(env, slot, expected, Region {
            object: expected.object.clone(),
            offset: 0,
            length: capacity,
        })
    }
    fn replace_local_file_backing(
        &self,
        env: &ObjectId,
        slot: Slot,
        expected: &Region,
        dedicated: Region,
    ) -> Result<(), iface_environment::FilePathError> {
        if expected.object == dedicated.object {
            return Err(iface_environment::FilePathError::InvalidPath);
        }
        self.publish_local_backing(env, slot, expected, dedicated)
    }
    fn open_local_file(
        &self, env: &ObjectId, slot: Slot, expected: &Region,
    ) -> Result<Option<iface_environment::OpenLocalFile>, iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.open_local(slot, expected)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn open_local_file_with_sharing(
        &self, env: &ObjectId, slot: Slot, expected: &Region,
    ) -> Result<Option<(iface_environment::OpenLocalFile, bool)>, iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.open_local_with_sharing(slot, expected)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn promote_local_file(
        &self, env: &ObjectId, file: iface_environment::LocalFileId,
        rebind: Option<(&ObjectId, &iface_environment::LocalFileUpdate, Option<iface_environment::FileTime>)>,
    ) -> Result<(), iface_environment::FilePathError> {
        if let Some((writer, update, modified)) = rebind {
            if file != update.file { return Err(iface_environment::FilePathError::InvalidPath) }
            return self.publish_file_updates(env, writer, core::slice::from_ref(update), &[modified], Some(file));
        }
        self.with_table(env, |table, _| Ok(table.mark_local_shared(file)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn close_local_file(&self, env: &ObjectId, file: iface_environment::LocalFileId) {
        let _ = self.with_table(env, |table, _| { table.close_local(file); Ok(()) });
    }
    fn reserve_local_eof(
        &self, env: &ObjectId, file: iface_environment::LocalFileId, writer: &ObjectId, eof: u64,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.reserve_eof(file, writer, eof)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn cancel_local_eof(&self, env: &ObjectId, file: iface_environment::LocalFileId, writer: &ObjectId) {
        let _ = self.with_table(env, |table, _| { table.cancel_eof(file, writer); Ok(()) });
    }
    fn reserve_local_output(
        &self, env: &ObjectId, writer: &ObjectId, path: &str, bytes: u64,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |t, _| Ok(t.reserve_output(writer, path, bytes)))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn cancel_local_outputs(&self, env: &ObjectId, writer: &ObjectId, path: Option<&str>) {
        let _ = self.with_table(env, |t, _| Ok(t.cancel_outputs(writer, path)));
    }
    fn publish_local_outputs(
        &self, env: &ObjectId, writer: &ObjectId, files: &BTreeMap<String, (u16, Region)>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |t, effects| {
            let changes = match t.publish_outputs(writer, files, stopped) {
                Ok(changes) => changes,
                Err(e) => return Ok(Err(e)),
            };
            if let Some(now) = self.file_now() {
                for path in files.keys() { t.stamp_created(path, now); }
            }
            for change in changes {
                self.applied(effects, t, env, change).expect("newly published slot");
            }
            Ok(Ok(()))
        }).map_err(iface_environment::FilePathError::Environment)?
    }
    fn publish_local_files(
        &self,
        env: &ObjectId,
        writer: &ObjectId,
        files: &[iface_environment::LocalFileUpdate],
    ) -> Result<(), iface_environment::FilePathError> {
        self.publish_file_updates(env, writer, files, &[], None)
    }
    fn publish_local_files_at(
        &self,
        env: &ObjectId,
        writer: &ObjectId,
        files: &[iface_environment::LocalFileUpdate],
        modified: &[Option<iface_environment::FileTime>],
    ) -> Result<(), iface_environment::FilePathError> {
        if modified.len() != files.len() {
            return Err(iface_environment::FilePathError::InvalidPath);
        }
        self.publish_file_updates(env, writer, files, modified, None)
    }
    fn link_local_file(
        &self,
        env: &ObjectId,
        from: &str,
        to: &str,
    ) -> Result<iface_environment::LocalLink, iface_environment::FilePathError> {
        self.with_table(env, |table, effects| {
            let (outcome, change) = match table.link_local(from, to) {
                Ok(result) => result,
                Err(error) => return Ok(Err(error)),
            };
            if let Some(change) = change {
                self.applied(effects, table, env, change)?;
            }
            if outcome == iface_environment::LocalLink::Linked && let Some(now) = self.file_now() {
                table.stamp_entry(from, now, false);
                table.stamp_parent(to, now);
            }
            Ok(Ok(outcome))
        }).map_err(iface_environment::FilePathError::Environment)?
    }
    fn local_file_links(
        &self, env: &ObjectId, file: iface_environment::LocalFileId,
    ) -> Result<Option<iface_environment::LocalFileLinks>, iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.local_links(file)))
            .map_err(iface_environment::FilePathError::Environment)
    }
    fn unlink_file(
        &self,
        env: &ObjectId,
        path: &str,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.unlink_file(path, self.file_now())))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn rmdir(&self, env: &ObjectId, path: &str) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.rmdir(path, self.file_now())))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn rename_path(
        &self,
        env: &ObjectId,
        from: &str,
        to: &str,
    ) -> Result<(), iface_environment::FilePathError> {
        self.with_table(env, |table, _| Ok(table.rename_path(from, to, self.file_now())))
            .map_err(iface_environment::FilePathError::Environment)?
    }
    fn directories(&self, env: &ObjectId) -> Result<Vec<String>, EnvironmentError> {
        self.with_table(env, |t, _| {
            Ok(t.modes
                .iter()
                .filter(|(_, m)| **m & crate::table::DIRECTORY != 0)
                .map(|(p, _)| p.clone())
                .collect())
        })
    }
    fn read_resolved_region(
        &self,
        region: &Region,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), EnvironmentError> {
        region::read_region(self.services.objects.as_ref(), region, offset, dst)
    }
    fn write_resolved_region(
        &self,
        region: &Region,
        offset: u64,
        src: &[u8],
    ) -> Result<(), EnvironmentError> {
        if region.object.kind == region::TRIAL_REGION_KIND && self.state.with(|s| s.sealed_input(&region.object)) {
            return Err(EnvironmentError::Busy);
        }
        region::write_region(self.services.objects.as_ref(), region, offset, src)
    }
    fn read_region(
        &self,
        env: &ObjectId,
        slot: Slot,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), EnvironmentError> {
        let region = self.with_table(env, |table, _| table.region(slot).cloned())?;
        self.read_resolved_region(&region, offset, dst)
    }
    fn write_region(
        &self,
        env: &ObjectId,
        slot: Slot,
        offset: u64,
        src: &[u8],
    ) -> Result<(), EnvironmentError> {
        let region = self.with_table(env, |table, _| table.region(slot).cloned())?;
        self.write_resolved_region(&self.capture_writable_region(env, &region, None)?, offset, src)
    }
    fn invoke(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
    ) -> Result<CallOutcome, CallError> {
        self.call_slot(caller, env, slot, args, None, &mut || Ok(()))
    }
    fn invoke_with_resume(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
        resume: ResumeState,
    ) -> Result<CallOutcome, CallError> {
        self.call_slot(caller, env, slot, args, Some(resume), &mut || Ok(()))
    }
    fn invoke_before_wait(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
        resume: ResumeState,
        before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
    ) -> Result<CallOutcome, CallError> {
        self.call_slot(caller, env, slot, args, Some(resume), before)
    }
}

#[cfg(test)]
#[test]
fn reindex_reuses_surviving_targets_and_retires_only_the_last_reverse_edge() {
    let id = |kind: &str, random| ObjectId { kind: kind.into(), random };
    let a = id("environment", 1);
    let b = id("environment", 2);
    let shared = id("file", 3);
    let old = id("file", 4);
    let new = id("file", 5);
    let mut state = EnvironmentState::default();
    state.index(&a, [&old, &shared, &shared].into_iter());
    state.index(&b, core::iter::once(&old));
    state.deleted.insert(old.clone());
    state.live_targets.insert(old.clone());
    let owned_key = state.by_environment[&a].get_key_value(&shared).unwrap().0.kind.as_ptr();
    state.index(&a, [&new, &shared, &new].into_iter());
    assert_eq!(state.by_environment[&a].len(), 2);
    assert_eq!(state.by_environment[&a].get_key_value(&shared).unwrap().0.kind.as_ptr(), owned_key);
    assert_eq!(state.by_target[&old].len(), 1);
    assert!(state.by_target[&old].contains(&b));
    assert!(state.deleted.contains(&old));
    assert!(state.live_targets.contains(&old));
    state.index(&b, core::iter::empty());
    assert!(!state.by_environment.contains_key(&b));
    assert!(!state.by_target.contains_key(&old));
    assert!(!state.deleted.contains(&old));
    assert!(!state.live_targets.contains(&old));
    state.index(&a, [&shared, &new].into_iter());
    assert!(state.by_target[&new].contains(&a));
}
