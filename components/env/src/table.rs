mod file_paths;
mod file_times;
mod local_files;
pub(crate) mod nodes;
mod waiting_paths;
pub(crate) use waiting_paths::WaitingPaths;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::mem;
use iface_environment::{
    Access, Binding, BindingMissing, CallDoc, EnvironmentError, Implementor, Region, Slot, Target,
    TargetKind,
};
use iface_object::ObjectId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingChange {
    pub(crate) slot: Slot,
    pub(crate) before: Option<Target>,
    pub(crate) after: Option<Target>,
}

impl BindingChange {
    pub(crate) fn operation(&self) -> &'static str {
        match (&self.before, &self.after) {
            (_, None) => "removed",
            (None | Some(Target::Open(_)), Some(Target::Region(_) | Target::Interface(_))) => "filled",
            _ => "rebound",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Entry {
    pub(crate) binding: Binding,
    pub(crate) present: bool,
    pub(crate) doc: Option<CallDoc>,
}

/// Only published bindings are saved or inherited. Deleted names retain their
/// slots so a previously submitted fragment can still identify what is missing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BindingSnapshot {
    pub(crate) nodes: nodes::NamedNodes,
    pub(crate) waiting: WaitingPaths,
    pub(crate) symlinks: Option<Arc<BTreeMap<String, iface_environment::FileSymlink>>>,
    pub(crate) shared_files: Vec<SharedFileVersion>,
    pub(crate) file_times: BTreeMap<Slot, iface_environment::FileTimes>,
    pub(crate) file_eofs: BTreeMap<Slot, u64>,
    pub(crate) local_dirs: BTreeMap<String, iface_environment::LocalDirectory>,
    pub(crate) modes: BTreeMap<String, u16>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) trial_copies: Option<BTreeMap<ObjectId, ObjectId>>,
}

/// One logical file can have several names. Its immutable source may be a
/// subrange of an object which also backs unrelated files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SharedFileVersion {
    pub(crate) slots: Vec<Slot>,
    pub(crate) source: iface_object::ObjectVersion,
    pub(crate) offset: u64,
}

#[derive(Clone, Eq, PartialEq)]
struct SlotState {
    entry: Entry,
    queued: Option<usize>,
}

struct PendingEdit {
    slot: Slot,
    before: Option<Target>,
    doc: Option<CallDoc>,
    removed_path: Option<(String, Option<u16>)>,
}

// Bindings carry file identity. This tag distinguishes explicit (including empty)
// directories from permission overrides on named file bindings.
pub(crate) const DIRECTORY: u16 = 0o1000;
// DIRECTORY is a private snapshot tag, not the sticky bit. This view has
// one owning group. Setgid propagates to new directories, never to files.
pub(crate) const SETGID: u16 = 0o2000;
pub(crate) fn valid_mode(mode: u16, directory: bool) -> bool {
    let allowed = if directory { SETGID | 0o777 } else { 0o777 };
    mode & !allowed == 0
}

/// Kernel-only, pathless slots installed at creation. Their slot numbers are
/// stable even after the component registers another set of builtins.
pub(crate) struct BuiltinSlots {
    slots: Vec<SlotState>,
    names: BTreeMap<String, Slot>,
}

/// A contiguous set of published slots from the immutable tool catalog.
/// Edits to an inherited slot use the same sparse overrides as kernel builtins.
pub(crate) struct VolumeSlots {
    first: Slot,
    rows: Vec<SlotState>,
    names: BTreeMap<String, Slot>,
    paths: BTreeMap<String, Slot>,
    aliases: BTreeMap<ObjectId, Vec<Slot>>,
}

impl VolumeSlots {
    fn get(&self, slot: Slot) -> Option<&SlotState> {
        self.rows.get(slot.checked_sub(self.first)? as usize)
    }

    fn matches_snapshot(&self, entries: &[Entry]) -> bool {
        let Some(rows) = entries.get(self.first as usize..)
            .and_then(|tail| tail.get(..self.rows.len())) else { return false };
        rows.iter().zip(&self.rows).all(|(entry, template)| {
            entry.binding.slot == template.entry.binding.slot
                && entry.binding.name == template.entry.binding.name
        })
    }
}

impl iface_environment::MountedRegionRows for VolumeSlots {
    fn len(&self) -> usize { self.rows.len() }

    fn row(&self, index: usize) -> (Slot, &Region) {
        let binding = &self.rows[index].entry.binding;
        let Target::Region(region) = &binding.target else { unreachable!("validated mount") };
        (binding.slot, region)
    }
}

#[derive(Default)]
pub struct BindingTable {
    pub(crate) fragment_waits: BTreeMap<Slot, alloc::sync::Weak<crate::component::fragment_wait::FirstFill>>,
    pub(crate) nodes: nodes::NamedNodes,
    pub(crate) symlinks: Option<Arc<BTreeMap<String, iface_environment::FileSymlink>>>,
    files: local_files::LocalFiles,
    local_dirs: BTreeMap<String, iface_environment::LocalDirectory>,
    pending_local_removals: BTreeSet<String>,
    builtins: Option<Arc<BuiltinSlots>>,
    volume: Option<Arc<VolumeSlots>>,
    pub(crate) volume_epoch: u64,
    volume_deletions: BTreeMap<ObjectId, u64>,
    previous_volume_sources: BTreeSet<ObjectId>,
    overrides: BTreeMap<Slot, SlotState>,
    pub(crate) modes: BTreeMap<String, u16>,
    // Once an external object has been bound, reconciliation remains conservative
    // even if that target is later removed.
    pub(crate) has_object_targets: bool,
    pub(crate) index_dirty: bool,
    // Saved bindings may predate the current deletion subscription.
    pub(crate) check_restored_targets: bool,
    pub(crate) fragment_slots: BTreeMap<iface_object::ContentHash, Vec<Slot>>,
    slots: Vec<SlotState>,
    names: BTreeMap<String, Slot>,
    paths: BTreeMap<String, Slot>,
    pub(crate) waiting: WaitingPaths,
    missing_paths: alloc::collections::BTreeSet<String>,
    pending: Vec<PendingEdit>,
    // Until the boundary prunes old references, the deletion index may contain a superset.
    added_slot: Option<Slot>,
    /// A trial pins each external backing once, including regions bound after
    /// the fork. Ordinary forks keep the targets but start without this policy.
    trial_copies: Option<BTreeMap<ObjectId, ObjectId>>,
}

fn target_kind(target: &Target) -> TargetKind {
    match target {
        Target::Open(kind) => *kind,
        Target::Region(_) => TargetKind::Region,
        Target::Interface(_) => TargetKind::Interface,
    }
}

fn referenced_objects(target: &Target) -> impl Iterator<Item = &ObjectId> {
    let pair = match target {
        Target::Open(_) => [None, None],
        Target::Region(region) => [Some(&region.object), None],
        Target::Interface(interface) => match &interface.implementor {
            Implementor::Kernel { .. } => [None, None],
            Implementor::Stream {
                flow, environment, ..
            } => [Some(flow), Some(environment)],
            Implementor::Agent(id) | Implementor::Device(id) => [Some(id), None],
        },
    };
    pair.into_iter().flatten()
}

impl BindingTable {
    pub(crate) fn into_builtin_slots(self) -> Arc<BuiltinSlots> {
        debug_assert!(self.builtins.is_none() && self.volume.is_none() && self.overrides.is_empty());
        debug_assert!(self.slots.iter().all(|s| s.queued.is_none()
            && s.entry.binding.path.is_none()
            && matches!(&s.entry.binding.target, Target::Interface(i)
                if matches!(i.implementor, Implementor::Kernel { .. }))));
        Arc::new(BuiltinSlots {
            slots: self.slots,
            names: self.names,
        })
    }

    pub(crate) fn with_builtins(builtins: Arc<BuiltinSlots>) -> Self {
        Self {
            builtins: Some(builtins),
            ..Self::default()
        }
    }

    fn builtin_count(&self) -> usize {
        self.builtins.as_ref().map_or(0, |base| base.slots.len())
    }

    fn slot_count(&self) -> usize {
        self.builtin_count() + self.volume.as_ref().map_or(0, |v| v.rows.len()) + self.slots.len()
    }

    pub(crate) fn share_volume(&mut self, previous: Option<&Arc<VolumeSlots>>) -> Option<Arc<VolumeSlots>> {
        if let Some(volume) = &self.volume {
            return Some(volume.clone());
        }
        let from_volume = |s: &SlotState| s.queued.is_none() && s.entry.present &&
            matches!(&s.entry.binding.target, Target::Region(r) if r.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND);
        let start = self.slots.iter().position(from_volume)?;
        let end = self.slots.iter().rposition(from_volume)? + 1;
        let rows = &self.slots[start..end];
        // An existing reservation can interleave volume and application slots.
        // Its original numbering continues to work in an ordinary table.
        if !rows.iter().all(from_volume) { return None; }
        let first = rows[0].entry.binding.slot;
        let matched = previous.filter(|v| v.first == first && v.rows == rows).cloned();
        let rows = self.slots.drain(start..end);
        let volume = if let Some(known) = matched {
            for state in rows {
                let binding = &state.entry.binding;
                self.names.remove(&binding.name);
                if let Some(path) = &binding.path { self.paths.remove(path); }
            }
            known
        } else {
            let rows: Vec<_> = rows.collect();
            let names = rows.iter().filter_map(|s| self.names.remove_entry(&s.entry.binding.name)).collect();
            let paths = rows.iter().filter_map(|state| {
                self.paths.remove_entry(state.entry.binding.path.as_ref()?)
            }).collect();
            let mut aliases = BTreeMap::<ObjectId, Vec<Slot>>::new();
            for state in &rows {
                let binding = &state.entry.binding;
                if let Target::Region(r) = &binding.target {
                    aliases.entry(r.object.clone()).or_default().push(binding.slot);
                }
            }
            Arc::new(VolumeSlots { first, rows, names, paths, aliases })
        };
        self.slots.shrink_to_fit();
        self.volume = Some(volume.clone());
        self.added_slot = None;
        self.index_dirty = true;
        Some(volume)
    }

    fn shared_state(&self, slot: Slot) -> Option<&SlotState> {
        self.builtins.as_ref().and_then(|b| b.slots.get(slot as usize))
            .or_else(|| self.volume.as_ref()?.get(slot))
    }

    fn local_index(&self, slot: Slot) -> usize {
        let earlier = self.volume.as_ref().filter(|v| slot >= v.first).map_or(0, |v| v.rows.len());
        slot as usize - self.builtin_count() - earlier
    }

    fn lookup_name(&self, name: &str) -> Option<Slot> {
        self.names
            .get(name)
            .or_else(|| self.volume.as_ref()?.names.get(name))
            .or_else(|| self.builtins.as_ref()?.names.get(name))
            .copied()
    }

    pub fn declare(
        &mut self,
        name: &str,
        kind: TargetKind,
        path: Option<&str>,
    ) -> Result<Slot, EnvironmentError> {
        let known = self.lookup_name(name);
        if let Some(path) = path
            && (!path.starts_with('/')
                || self.symlinks.as_ref().is_some_and(|links| links.contains_key(path)
                    || iface_environment::path_ancestors(path).any(|p| links.contains_key(p)))
                || self.modes.get(path).is_some_and(|m| m & DIRECTORY != 0)
                || self.path_slot(path).is_some_and(|slot| Some(slot) != known))
        {
            return Err(EnvironmentError::InvalidPath);
        }
        if let Some(slot) = known {
            let entry = &self.state(slot)?.entry;
            if target_kind(&entry.binding.target) != kind {
                return Err(EnvironmentError::TypeMismatch);
            }
            let add_path = if let Some(new) = path {
                match self.native_path(&entry.binding) {
                    Some(old) if old != new => return Err(EnvironmentError::InvalidPath),
                    Some(_) => None,
                    None => Some(new),
                }
            } else {
                None
            };
            if !entry.present || add_path.is_some() {
                if let Some(new) = add_path {
                    self.nodes.introduce(new, false)?;
                    self.claim_file_name(new);
                }
                let entry = &mut self.state_mut(slot).entry;
                entry.present = true;
                if let Some(path) = add_path {
                    entry.binding.path = Some(path.into());
                    self.paths.insert(path.into(), slot);
                    self.missing_paths.clear();
                }
            }
            return Ok(slot);
        }
        let slot = Slot::try_from(self.slot_count())
            .map_err(|_| EnvironmentError::Exhausted)?;
        if let Some(path) = path { self.nodes.introduce(path, false)?; }
        self.insert_slot(slot, name, kind, path);
        Ok(slot)
    }

    // The caller has checked both namespaces, the parent inodes and slot
    // capacity. A group of new files can now install without a fallible edit.
    fn insert_slot(&mut self, slot: Slot, name: &str, kind: TargetKind, path: Option<&str>) {
        debug_assert_eq!(slot as usize, self.slot_count());
        self.names.insert(name.into(), slot);
        if let Some(path) = path {
            self.claim_file_name(path);
            self.missing_paths.clear();
            self.paths.insert(path.into(), slot);
        }
        self.slots.push(SlotState {
            entry: Entry {
                binding: Binding {
                    slot,
                    name: name.into(),
                    path: path.map(String::from),
                    target: Target::Open(kind),
                },
                present: true,
                doc: None,
            },
            queued: None,
        });
    }

    pub fn find(&self, name: &str) -> Result<Slot, EnvironmentError> {
        let slot = self.lookup_name(name).ok_or(EnvironmentError::Unknown)?;
        self.resolve(slot).map(|binding| binding.slot)
    }

    fn state(&self, slot: Slot) -> Result<&SlotState, EnvironmentError> {
        if let Some(state) = self.shared_state(slot) {
            return Ok(self.overrides.get(&slot).unwrap_or(state));
        }
        self.slots
            .get(self.local_index(slot))
            .ok_or(EnvironmentError::Unknown)
    }

    // Every mutating caller has already resolved the slot.
    fn state_mut(&mut self, slot: Slot) -> &mut SlotState {
        if let Some(state) = self.builtins.as_ref().and_then(|b| b.slots.get(slot as usize))
            .or_else(|| self.volume.as_ref()?.get(slot)) {
            return self.overrides.entry(slot).or_insert_with(|| state.clone());
        }
        let local = self.local_index(slot);
        &mut self.slots[local]
    }

    fn states(&self) -> impl Iterator<Item = &SlotState> {
        self.selected_states(true)
    }

    // Unmodified mounted slots are always volume regions. Image snapshots
    // already retain them through the shared rows, and a local backing cannot
    // alias them. Preserve slot order, including private removals in the middle.
    fn selected_states(&self, include_mount: bool) -> impl Iterator<Item = &SlotState> {
        let middle = self.volume.as_ref().map_or(self.slots.len(), |v| v.first as usize - self.builtin_count());
        let (before, after) = self.slots.split_at(middle);
        self.builtins
            .iter()
            .flat_map(|base| &base.slots)
            .map(|s| self.overrides.get(&s.entry.binding.slot).unwrap_or(s))
            .chain(before)
            .chain(self.volume.iter().filter(move |_| include_mount).flat_map(|v| &v.rows)
                .map(|s| self.overrides.get(&s.entry.binding.slot).unwrap_or(s)))
            .chain(self.volume.iter().filter(move |_| !include_mount)
                .flat_map(|v| self.overrides.range(v.first..).map(|(_, s)| s)))
            .chain(after)
    }

    pub(crate) fn name_of(&self, slot: Slot) -> Result<&str, EnvironmentError> {
        Ok(&self.state(slot)?.entry.binding.name)
    }

    pub(crate) fn open_names(&self) -> impl Iterator<Item = &str> {
        self.states()
            .filter(|state| matches!(state.entry.binding.target, Target::Open(_)))
            .map(|state| state.entry.binding.name.as_str())
    }

    pub fn resolve(&self, slot: Slot) -> Result<&Binding, EnvironmentError> {
        let entry = &self.state(slot)?.entry;
        entry
            .present
            .then_some(&entry.binding)
            .ok_or(EnvironmentError::Unknown)
    }

    pub(crate) fn lookup_path(&mut self, path: &str) -> iface_environment::FileEntry {
        if path == "/"
            || self
                .modes
                .get(path)
                .is_some_and(|mode| mode & DIRECTORY != 0)
        {
            return iface_environment::FileEntry::Directory;
        }
        if self.missing_paths.contains(path) {
            return iface_environment::FileEntry::Absent;
        }
        let mut file = None;
        for (name, slot) in self.paths_with_prefix(path) {
            if name.as_bytes().get(path.len()) == Some(&b'/') {
                return iface_environment::FileEntry::Directory;
            }
            if name.len() == path.len() {
                file = Some(*slot);
            }
        }
        if file.is_none() && path.len() <= 4096 {
            // Keep misses bounded even for applications probing unique names.
            if self.missing_paths.len() >= 128 {
                self.missing_paths.clear();
            }
            self.missing_paths.insert(path.into());
        }
        file.map_or(iface_environment::FileEntry::Absent, |slot| {
            iface_environment::FileEntry::File(
                self.state(slot)
                    .expect("indexed file slot")
                    .entry
                    .binding
                    .clone(),
            )
        })
    }

    pub fn file_view(&self) -> impl Iterator<Item = &Binding> {
        self.file_candidates(true)
    }

    fn file_candidates(&self, include_mount: bool) -> impl Iterator<Item = &Binding> {
        self.selected_states(include_mount)
            .filter(|s| s.entry.present)
            .map(|s| &s.entry.binding)
            .filter(|b| b.path.is_some())
    }

    // Only published paths live in Binding.path. Native clients can also address
    // a waiting open by name or slot. Its pathname stays private until the bind.
    pub(crate) fn native_path<'a>(&'a self, binding: &'a Binding) -> Option<&'a str> {
        binding.path.as_deref().or_else(|| self.waiting.path(binding.slot))
    }

    pub(crate) fn native_binding(&self, slot: Slot) -> Result<Binding, EnvironmentError> {
        let mut binding = self.resolve(slot)?.clone();
        self.restore_native_path(&mut binding);
        Ok(binding)
    }

    pub(crate) fn restore_native_path(&self, binding: &mut Binding) {
        if binding.path.is_none() && matches!(binding.target, Target::Open(TargetKind::Region)) {
            binding.path = self.waiting.path(binding.slot).map(String::from);
        }
    }

    pub(crate) fn detach_reservation(&mut self, path: &str) {
        if let Some(slot) = self.waiting.slot(path) {
            self.waiting.take(slot);
        }
    }

    pub(crate) fn claim_file_name(&mut self, path: &str) {
        if !self.waiting.is_empty() {
            self.detach_reservation(path);
            // A newly visible child also publishes its implicit parent directories.
            for parent in iface_environment::path_ancestors(path) {
                self.detach_reservation(parent);
            }
        }
    }

    fn publish_waiting_file(&mut self, slot: Slot) -> Result<(), EnvironmentError> {
        if let Some(path) = self.waiting.path(slot) {
            self.nodes.introduce(path, false)?;
        }
        if let Some((path, mode)) = self.waiting.take(slot) {
            self.claim_file_name(&path);
            if let Some(mode) = mode {
                self.modes.insert(String::from(&*path), mode);
            }
            self.state_mut(slot).entry.binding.path = Some(String::from(&*path));
            self.paths.insert(String::from(&*path), slot);
            self.missing_paths.clear();
        }
        Ok(())
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.states().map(|s| &s.entry).filter(|e| e.present)
    }

    pub(crate) fn image_regions(&self) -> Result<iface_environment::ImageRegionMappings, EnvironmentError> {
        let mut local = Vec::new();
        let mut removed = Vec::new();
        for state in self.selected_states(false) {
            let binding = &state.entry.binding;
            let mounted = self.volume.as_ref().is_some_and(|volume| volume.get(binding.slot).is_some());
            if state.entry.present && let Target::Region(region) = &binding.target {
                local.try_reserve(1).map_err(|_| EnvironmentError::OutOfMemory)?;
                local.push((binding.slot, region.try_clone()?));
            } else if mounted {
                removed.try_reserve(1).map_err(|_| EnvironmentError::OutOfMemory)?;
                removed.push(binding.slot);
            }
        }
        Ok(iface_environment::ImageRegionMappings {
            mounted: self.volume.as_ref().map(|v| v.clone() as Arc<dyn iface_environment::MountedRegionRows>),
            local, removed,
            trial_volume_epoch: self.redirects_pins().then_some(self.volume_epoch),
        })
    }

    pub(crate) fn entry(&self, slot: Slot) -> Result<&Entry, EnvironmentError> {
        let e = &self.state(slot)?.entry;
        e.present.then_some(e).ok_or(EnvironmentError::Unknown)
    }

    /// Supply an existing private target or its source in a trial table.
    /// Environments::bind also pins newly introduced external objects.
    pub fn bind(
        &mut self,
        slot: Slot,
        target: Target,
    ) -> Result<Option<BindingChange>, EnvironmentError> {
        self.bind_prepared(slot, target, None, None, false)
            .map(|(change, _)| change)
    }

    pub(crate) fn redirects_pins(&self) -> bool {
        self.trial_copies.is_some()
    }

    pub(crate) fn check_volume_capture(
        &self, sources: &BTreeSet<ObjectId>, epoch: Option<u64>,
    ) -> Result<(), EnvironmentError> {
        if self.redirects_pins() && sources.iter().any(|source| self.effective_object(source).is_none()) {
            return Err(EnvironmentError::Unknown);
        }
        if let Some(epoch) = epoch && sources.iter().any(|source|
            self.volume_deletions.get(source).is_some_and(|retired| *retired > epoch)
        ) {
            return Err(EnvironmentError::Unknown);
        }
        Ok(())
    }

    fn observed_volume_source(&self, source: &ObjectId) -> bool {
        let names_source = |state: &SlotState| state.entry.present &&
            matches!(&state.entry.binding.target, Target::Region(r) if &r.object == source);
        self.previous_volume_sources.contains(source)
            || self.volume.as_ref().and_then(|v| v.aliases.get(source)).is_some_and(|slots|
                slots.iter().any(|slot| self.overrides.get(slot).is_none_or(names_source)))
            || self.slots.iter().chain(self.overrides.values()).any(names_source)
    }

    pub(crate) fn effective_object<'a>(&'a self, source: &'a ObjectId) -> Option<&'a ObjectId> {
        match &self.trial_copies {
            None => Some(source),
            Some(copies) => copies
                .get(source)
                .or_else(|| (source.kind == iface_environment::TOOL_VOLUME_FILE_KIND && self.observed_volume_source(source)).then_some(source))
                .or_else(|| copies.values().find(|id| *id == source)),
        }
    }

    pub(crate) fn comparable_page_target<'a>(&'a self, source: &'a ObjectId) -> Option<&'a ObjectId> {
        let target = self.effective_object(source)?;
        // Each trial will acquire a distinct lease on first writable access.
        if self.redirects_pins() && target.kind == iface_environment::TOOL_VOLUME_FILE_KIND {
            None
        } else {
            Some(target)
        }
    }

    pub(crate) fn needs_copy<'a>(&self, target: &'a Target) -> Option<&'a ObjectId> {
        match target {
            Target::Region(r) if r.object.kind != iface_environment::TOOL_VOLUME_FILE_KIND && self.effective_object(&r.object).is_none() => Some(&r.object),
            _ => None,
        }
    }

    /// Select the winner for each immutable source while the live table is
    /// locked. Every alias, including queued boundary metadata, moves together.
    pub(crate) fn publish_volume_copies(
        &mut self, prepared: &BTreeMap<ObjectId, ObjectId>,
    ) -> BTreeMap<ObjectId, ObjectId> {
        let Some(copies) = &self.trial_copies else { return BTreeMap::new() };
        let fresh: BTreeMap<_, _> = prepared.iter().filter(|(source, _)| !copies.contains_key(*source))
            .map(|(source, private)| (source.clone(), private.clone())).collect();
        if fresh.is_empty() { return fresh; }
        let mut aliases: Vec<_> = self.slots.iter().chain(self.overrides.values())
            .filter_map(|state| match &state.entry.binding.target {
                Target::Region(r) => Some((state.entry.binding.slot, fresh.get(&r.object)?.clone())),
                _ => None,
            }).collect();
        if let Some(base) = &self.volume {
            for (source, copy) in &fresh {
                if let Some(slots) = base.aliases.get(source) {
                    aliases.extend(slots.iter().filter(|slot| !self.overrides.contains_key(slot))
                        .map(|slot| (*slot, copy.clone())));
                }
            }
        }
        for (slot, object) in aliases {
            if let Target::Region(r) = &mut self.state_mut(slot).entry.binding.target { r.object = object; }
        }
        for edit in &mut self.pending {
            if let Some(Target::Region(r)) = &mut edit.before && let Some(copy) = fresh.get(&r.object) {
                r.object = copy.clone();
            }
        }
        self.trial_copies.as_mut().unwrap().extend(fresh.clone());
        self.added_slot = None;
        self.index_dirty = true;
        fresh
    }

    pub(crate) fn bind_prepared(
        &mut self,
        slot: Slot,
        mut target: Target,
        fresh: Option<&ObjectId>,
        doc: Option<CallDoc>,
        fill_only: bool,
    ) -> Result<(Option<BindingChange>, bool), EnvironmentError> {
        self.validate_target(slot, &target)?;
        if let Some(doc) = &doc
            && !matches!(&target, Target::Interface(i) if i.signature.parameters.len() == doc.parameters.len())
        {
            return Err(EnvironmentError::TypeMismatch);
        }
        let mut remember = None;
        if let Target::Region(region) = &mut target {
            if let Some(known) = self.effective_object(&region.object) {
                region.object = known.clone();
            } else if region.object.kind != iface_environment::TOOL_VOLUME_FILE_KIND {
                let private = fresh.ok_or(EnvironmentError::Unknown)?;
                remember = Some((region.object.clone(), private.clone()));
                region.object = private.clone();
            }
            // Only link_local may alias a granted input. It reuses the
            // entire window and the source mode under this table lock.
            if self.input_backing(&region.object) {
                return Err(EnvironmentError::Busy);
            }
        }
        if fill_only {
            let state = self.state(slot)?;
            if !state.entry.present {
                return Err(EnvironmentError::Unknown);
            }
            if state.entry.binding.target == target {
                return Ok((None, false));
            }
            if !matches!(state.entry.binding.target, Target::Open(_)) {
                return Err(EnvironmentError::Busy);
            }
        }
        let change = self.bind_effective(slot, target, doc)?;
        let used = remember.is_some();
        if let (Some(copies), Some((source, private))) = (&mut self.trial_copies, remember) {
            copies.insert(source, private);
        }
        Ok((change, used))
    }

    pub(crate) fn validate_target(
        &self,
        slot: Slot,
        target: &Target,
    ) -> Result<(), EnvironmentError> {
        let state = self.state(slot)?;
        if target_kind(&state.entry.binding.target) != target_kind(target) {
            return Err(EnvironmentError::TypeMismatch);
        }
        if let Target::Region(region) = target {
            region
                .offset
                .checked_add(region.length)
                .ok_or(EnvironmentError::OutOfBounds)?;
        }
        Ok(())
    }

    fn bind_effective(
        &mut self,
        slot: Slot,
        target: Target,
        doc: Option<CallDoc>,
    ) -> Result<Option<BindingChange>, EnvironmentError> {
        let filled = !matches!(target, Target::Open(_));
        let change = self.install_target(slot, target, doc)?;
        if filled && let Some(wait) = self.fragment_waits.remove(&slot).and_then(|w| w.upgrade()) {
            wait.fill(self.resolve(slot).expect("installed binding"));
        }
        Ok(change)
    }

    fn install_target(
        &mut self, slot: Slot, target: Target, doc: Option<CallDoc>,
    ) -> Result<Option<BindingChange>, EnvironmentError> {
        self.files.charged = None;
        let can_extend_index = !self.index_dirty && self.state(slot).is_ok_and(|s| s.queued.is_none());
        self.added_slot = None;
        self.index_dirty = true;
        self.has_object_targets |= referenced_objects(&target).next().is_some();
        if !self.waiting.is_empty() && matches!(target, Target::Region(_)) {
            self.publish_waiting_file(slot)?;
        }
        let state = self.state_mut(slot);
        let immediate_fill = state.queued.is_none() && matches!(state.entry.binding.target, Target::Open(_));
        if immediate_fill {
            // An open slot has no previous target to remove from the reverse index.
            let change = Self::apply(state, Some(target), doc);
            self.added_slot = can_extend_index.then_some(slot);
            return Ok(Some(change));
        }
        let index = self.remember_original(slot);
        if let Some((path, _)) = &self.pending[index].removed_path
            && self.state(slot).unwrap().entry.binding.path.is_none()
            && self.path_slot(path).is_none()
            && !self.is_symlink(path)
            && !self.modes.get(path).is_some_and(|m| m & DIRECTORY != 0)
        {
            self.nodes.introduce(path, false)?;
            let (path, mode) = self.pending[index].removed_path.take().unwrap();
            self.claim_file_name(&path);
            self.state_mut(slot).entry.binding.path = Some(path.clone());
            self.missing_paths.clear();
            if let Some(mode) = mode { self.modes.insert(path.clone(), mode); }
            self.paths.insert(path, slot);
        } else {
            self.pending[index].removed_path = None;
        }
        let entry = &mut self.state_mut(slot).entry;
        entry.binding.target = target;
        entry.present = true;
        entry.doc = doc;
        self.added_slot = can_extend_index.then_some(slot);
        Ok(None)
    }

    // Readers see the edited table immediately. Only the boundary notification
    // retains the original target, once per slot regardless of edit count.
    fn remember_original(&mut self, slot: Slot) -> usize {
        // Deferred mappings retain the observed source across a rebind, even
        // when the slot is edited more than once before the next boundary.
        if self.redirects_pins()
            && let Ok(entry) = self.entry(slot)
            && let Target::Region(r) = &entry.binding.target
            && r.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND
        {
            self.previous_volume_sources.insert(r.object.clone());
        }
        let index = self.pending.len();
        let state = self.state_mut(slot);
        if let Some(index) = state.queued { return index; }
        state.queued = Some(index);
        let original = PendingEdit {
            slot,
            before: state.entry.present.then(|| state.entry.binding.target.clone()),
            doc: state.entry.doc.clone(),
            removed_path: None,
        };
        self.pending.push(original);
        index
    }

    pub fn remove(&mut self, slot: Slot) -> Result<(), EnvironmentError> {
        self.resolve(slot)?;
        self.files.charged = None;
        let can_extend_index = !self.index_dirty && self.state(slot).is_ok_and(|s| s.queued.is_none());
        self.added_slot = None;
        self.index_dirty = true;
        let index = self.remember_original(slot);
        self.waiting.take(slot);
        if let Some(path) = self.state_mut(slot).entry.binding.path.take() {
            self.paths.remove(&path);
            let mode = self.modes.remove(&path);
            self.prune_parents(&path);
            self.pending[index].removed_path = Some((path, mode));
        }
        self.added_slot = can_extend_index.then_some(slot);
        Self::apply(self.state_mut(slot), None, None);
        Ok(())
    }

    fn apply(state: &mut SlotState, target: Option<Target>, doc: Option<CallDoc>) -> BindingChange {
        let entry = &mut state.entry;
        let binding = &mut entry.binding;
        let after = target.clone();
        let next = target.unwrap_or_else(|| Target::Open(target_kind(&binding.target)));
        let previous = mem::replace(&mut binding.target, next);
        let before = entry.present.then_some(previous);
        entry.present = after.is_some();
        entry.doc = doc;
        BindingChange { slot: binding.slot, before, after }
    }

    /// O(1) with no edits. Otherwise only the queued slots are visited.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.pending_local_removals.is_empty()
    }

    pub fn boundary(&mut self) -> Vec<BindingChange> {
        if self.has_pending() { self.files.charged = None; }
        for path in mem::take(&mut self.pending_local_removals) {
            self.local_dirs.remove(&path);
        }
        self.index_dirty |= !self.pending.is_empty();
        self.added_slot = None;
        mem::take(&mut self.pending)
            .into_iter()
            .filter_map(|PendingEdit {slot, before, doc, ..}| {
                let state = self.state_mut(slot);
                state.queued = None;
                let after = state.entry.present.then(|| state.entry.binding.target.clone());
                (before != after || doc != state.entry.doc).then_some(BindingChange { slot, before, after })
            })
            .collect()
    }

    pub(crate) fn references(&self, slots: Option<&[Slot]>) -> impl Iterator<Item = &ObjectId> {
        // Kernel slots and the permanent tool medium cannot lose their
        // targets. A private edit is indexed even when it shadows either base.
        let selected = slots
            .into_iter()
            .flatten()
            .filter_map(|slot| self.state(*slot).ok());
        let all = slots
            .is_none()
            .then_some(self)
            .into_iter()
            .flat_map(|table| table.overrides.values().chain(&table.slots));
        selected
            .chain(all)
            .map(|state| &state.entry)
            .filter(|entry| entry.present)
            .flat_map(|entry| referenced_objects(&entry.binding.target))
    }

    pub(crate) fn take_added_slot(&mut self) -> Option<Slot> {
        self.added_slot.take()
    }

    pub(crate) fn index_targets(&self) -> impl Iterator<Item = &ObjectId> {
        self.references(None).chain(self.trial_copies.iter().flat_map(|copies| copies.values()))
    }

    pub(crate) fn indexed_targets(&self) -> BTreeSet<ObjectId> {
        let mut targets = BTreeSet::new();
        for id in self.index_targets() {
            if !targets.contains(id) {
                targets.insert(id.clone());
            }
        }
        targets
    }

    pub(crate) fn deleted_targets(&self, deleted: &BTreeSet<ObjectId>) -> BTreeSet<ObjectId> {
        let mut affected = BTreeSet::new();
        if !deleted.is_empty() {
            for id in self.index_targets() {
                if deleted.contains(id) && !affected.contains(id) {
                    affected.insert(id.clone());
                }
            }
        }
        affected
    }

    /// Deletion invalidates the backing immediately. Preserve slot identity,
    /// the path, and any later queued edit pointing at another object.
    pub(crate) fn reopen_object(&mut self, deleted: &ObjectId) -> Vec<Slot> {
        let refers = |target: &Target| referenced_objects(target).any(|id| id == deleted);
        let mut slots = Vec::new();
        for state in self.overrides.values_mut().chain(&mut self.slots) {
            let binding = &mut state.entry.binding;
            if refers(&binding.target) {
                binding.target = Target::Open(target_kind(&binding.target));
                state.entry.doc = None;
                slots.push(binding.slot);
            }
        }
        if let Some(copies) = &mut self.trial_copies {
            copies.retain(|source, private| {
                if private != deleted { return true; }
                if source.kind == iface_environment::TOOL_VOLUME_FILE_KIND {
                    self.volume_epoch = self.volume_epoch.checked_add(1).expect("volume deletion epoch exhausted");
                    self.volume_deletions.insert(source.clone(), self.volume_epoch);
                }
                false
            });
        }
        slots
    }

    pub fn missing(
        &self,
        environment: &ObjectId,
        activity: &ObjectId,
        slot: Slot,
        access: Access,
    ) -> Result<Option<BindingMissing>, EnvironmentError> {
        let binding = &self.state(slot)?.entry.binding;
        let expected = target_kind(&binding.target);
        let compatible = match &access {
            Access::Memory { .. } => expected == TargetKind::Region,
            Access::Call(_) => expected == TargetKind::Interface,
            Access::OpenPath(_) => true,
        };
        if !compatible {
            return Err(EnvironmentError::TypeMismatch);
        }
        Ok(
            matches!(binding.target, Target::Open(_)).then(|| BindingMissing {
                environment: environment.clone(),
                activity: activity.clone(),
                name: binding.name.clone(),
                expected,
                access,
            }),
        )
    }

    pub fn region(&self, slot: Slot) -> Result<&Region, EnvironmentError> {
        match &self.resolve(slot)?.target {
            Target::Region(region) => Ok(region),
            Target::Interface(_) | Target::Open(TargetKind::Interface) => {
                Err(EnvironmentError::TypeMismatch)
            }
            Target::Open(TargetKind::Region) => Err(EnvironmentError::Unknown),
        }
    }

    pub fn save(&self) -> BindingSnapshot {
        let trial_copies = self.trial_copies.as_ref().map(|copies| {
            let published: alloc::collections::BTreeSet<_> = self
                .states()
                .filter_map(|s| match &s.entry.binding.target {
                    Target::Region(r) => Some(&r.object),
                    _ => None,
                })
                .collect();
            copies
                .iter()
                .filter(|(_, private)| published.contains(private))
                .map(|(source, private)| (source.clone(), private.clone()))
                .collect()
        });
        BindingSnapshot {
            nodes: self.nodes.clone(),
            waiting: self.waiting.clone(),
            symlinks: self.symlinks.clone(),
            shared_files: Vec::new(),
            file_eofs: self.saved_eofs(),
            file_times: self.saved_file_times(),
            local_dirs: self.local_dirs.clone(),
            entries: self.states().map(|s| s.entry.clone()).collect(),
            modes: self.modes.clone(),
            trial_copies,
        }
    }

    /// A matching catalog supplies stable slots and indexes. A restored
    /// rename, deletion or different target belongs to this table alone.
    pub(crate) fn restore(snapshot: BindingSnapshot, volume: Option<Arc<VolumeSlots>>) -> Self {
        let volume = volume.filter(|base| base.matches_snapshot(&snapshot.entries));
        let local_count = snapshot.entries.len() - volume.as_ref().map_or(0, |v| v.rows.len());
        let has_object_targets = snapshot
            .entries
            .iter()
            .any(|e| referenced_objects(&e.binding.target).next().is_some());
        let mut files = local_files::LocalFiles::restore(
            &snapshot.entries,
            &snapshot.file_eofs,
            &snapshot.file_times,
        );
        for group in &snapshot.shared_files {
            if let Target::Region(r) = &snapshot.entries[group.slots[0] as usize].binding.target {
                files.remember_shared(r);
            }
        }
        let mut table = Self {
            files,
            volume,
            has_object_targets,
            check_restored_targets: has_object_targets,
            waiting: snapshot.waiting,
            slots: Vec::with_capacity(local_count),
            trial_copies: snapshot.trial_copies,
            modes: snapshot.modes,
            nodes: snapshot.nodes,
            symlinks: snapshot.symlinks,
            local_dirs: snapshot.local_dirs,
            ..Self::default()
        };
        for entry in snapshot.entries {
            let binding = &entry.binding;
            let slot = binding.slot;
            if entry.present && let Some(path) = &binding.path
                && !table.volume.as_ref().is_some_and(|v| v.paths.get(path) == Some(&slot))
            {
                table.paths.insert(path.clone(), slot);
            }
            if let Some(template) = table.volume.as_ref().and_then(|v| v.get(slot)) {
                if entry != template.entry {
                    table.overrides.insert(slot, SlotState { entry, queued: None });
                }
            } else {
                table.names.insert(binding.name.clone(), slot);
                table.slots.push(SlotState { entry, queued: None });
            }
        }
        table
    }

    #[cfg(test)]
    pub(crate) fn from_snapshot(snapshot: BindingSnapshot) -> Self {
        Self::restore(snapshot, None)
    }

    #[cfg(test)]
    pub fn fork(&self) -> Self {
        let mut snapshot = self.save();
        snapshot.trial_copies = None;
        Self::from_snapshot(snapshot)
    }
}
