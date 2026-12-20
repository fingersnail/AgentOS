//! Logical file sizes and live quota reservations for one environment.
use super::{BindingChange, BindingTable, Entry};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_environment::{
    EnvironmentError, FilePathError as Error, LocalFileId, LocalFileLinks, LocalFileUpdate, OpenLocalFile, Region,
    Slot, Target,
};
use iface_object::ObjectId;

pub(super) type Window = (ObjectId, u64, u64);

pub(super) fn key(region: &Region) -> Window {
    (region.object.clone(), region.offset, region.length)
}

fn exhausted() -> Error {
    Error::Environment(EnvironmentError::Exhausted)
}

struct OpenFile {
    region: Region,
    slot: Slot,
    eof: u64,
    references: usize,
    quota: Option<u64>,
    reservation: Option<(ObjectId, u64)>,
}

impl OpenFile {
    fn reserved(&self) -> u64 {
        self.reservation
            .as_ref()
            .map_or(0, |(_, eof)| eof.saturating_sub(self.eof))
    }
}

/// A private descriptor is the identity of one admitted input. Its last
/// strong reference here protects raw region writes as well as file writes.
/// Promotion drops the protection for all names and is never reversed.
struct Workspace {
    writable: u64,
    capacity: u64,
    inputs: BTreeMap<ObjectId, Arc<()>>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    writable: u64,
    total: u64,
}

#[derive(Default)]
pub(super) struct LocalFiles {
    shared: BTreeMap<Window, Arc<AtomicU64>>,
    // Sparse entries keep ordinary program regions and full-length files free
    // of per-slot EOF metadata. The on-disk representation uses slot numbers.
    eofs: BTreeMap<Window, u64>,
    pub(super) times: BTreeMap<Window, super::file_times::Stamp>,
    inodes: BTreeMap<Window, Slot>,
    next: u64,
    handles: BTreeMap<LocalFileId, OpenFile>,
    open_windows: BTreeMap<Window, LocalFileId>,
    workspace: Option<Workspace>,
    pub(super) charged: Option<Usage>,
    // Private producers share the EOF reservation counter with live handles.
    // These names are never part of a lookup, a fork or a snapshot.
    outputs: BTreeMap<ObjectId, BTreeMap<String, u64>>,
    reserved: u64,
}

impl LocalFiles {
    pub(super) fn restore(
        entries: &[Entry],
        eofs: &BTreeMap<Slot, u64>,
        times: &BTreeMap<Slot, iface_environment::FileTimes>,
    ) -> Self {
        let mut files = Self::default();
        for (&slot, &times) in times {
            if let Target::Region(r) = &entries[slot as usize].binding.target {
                files
                    .times
                    .insert(key(r), super::file_times::Stamp::restored(times));
            }
        }
        for (&slot, &eof) in eofs {
            if let Target::Region(region) = &entries[slot as usize].binding.target {
                files.set_eof(region, eof);
            }
        }
        files
    }

    pub(super) fn remember_shared(&mut self, region: &Region) {
        self.shared.entry(key(region)).or_default();
    }

    fn touch_shared(&mut self, window: Window) {
        self.shared.entry(window).or_default().fetch_add(1, Ordering::Release);
    }

    fn move_shared(&mut self, old: Window, new: Window) {
        if let Some(generation) = self.shared.remove(&old) {
            generation.fetch_add(1, Ordering::Release);
            if let Some(displaced) = self.shared.insert(new, generation) {
                displaced.fetch_add(1, Ordering::Release);
            }
        }
    }

    pub(super) fn set_eof(&mut self, region: &Region, eof: u64) {
        if eof == region.length {
            self.eofs.remove(&key(region));
        } else {
            self.eofs.insert(key(region), eof);
        }
        self.charged = None;
    }

    fn reap(&mut self, id: LocalFileId) -> Option<Region> {
        if self
            .handles
            .get(&id)
            .is_some_and(|f| f.references == 0 && f.reservation.is_none())
        {
            let file = self.handles.remove(&id).unwrap();
            self.open_windows.remove(&key(&file.region));
            self.charged = None;
            return Some(file.region);
        }
        None
    }
}

impl BindingTable {
    /// A reader keeps this counter alive even if the last link disappears.
    /// A first open, publication, or removal invalidates the recorded value.
    pub(crate) fn observe_shared(&mut self, region: &Region) -> (Arc<AtomicU64>, u64) {
        let counter = self.files.shared.entry(key(region)).or_default();
        (counter.clone(), counter.load(Ordering::Relaxed))
    }

    pub(crate) fn open_file_identity(&self, region: &Region) -> Option<LocalFileId> {
        self.files.open_windows.get(&key(region)).copied()
    }
    pub(crate) fn open_local_with_sharing(
        &mut self,
        slot: Slot,
        expected: &Region,
    ) -> Result<Option<(OpenLocalFile, bool)>, Error> {
        let Some(file) = self.open_local(slot, expected)? else {
            return Ok(None);
        };
        let window = key(expected);
        let shared = self.files.shared.contains_key(&window) || self.resolve(slot).ok()
            .and_then(|b| b.path.as_ref()).is_some_and(|p| p.starts_with("/dev/shm/"));
        if shared && (self.files.handles[&file.id].references == 1 || !self.files.shared.contains_key(&window)) {
            self.files.touch_shared(window);
        }
        Ok(Some((file, shared)))
    }

    /// Match a capture to the still-open identity even if a concurrent grow
    /// moved its backing. Exact windows distinguish slices of one object.
    pub(crate) fn shared_groups(
        &self,
        active: &[iface_environment::SharedFileSnapshot],
    ) -> Vec<(Region, Vec<Slot>, Option<usize>)> {
        let shm = || self.paths_with_prefix("/dev/shm/").next().is_some();
        if active.is_empty() && self.files.shared.is_empty() && (self.local_dirs.is_empty() || !shm()) {
            return Vec::new();
        }
        let mut groups: BTreeMap<_, (Option<usize>, Vec<Slot>)> = self.files.shared.keys()
            .cloned().map(|window| (window, (None, Vec::new()))).collect();
        for (i, file) in active.iter().enumerate() {
            let window = self.open_window(file.file).unwrap_or_else(|_| key(&file.backing));
            groups.entry(window).or_default().0 = Some(i);
        }
        for (path, slot) in self.paths_with_prefix("/dev/shm/")
        {
            if let Ok(binding) = self.resolve(*slot)
                && let Target::Region(r) = &binding.target
                && self.local_policy(path).is_some()
            {
                groups.entry(key(r)).or_default();
            }
        }
        if groups.is_empty() {
            return Vec::new();
        }
        for b in self.file_view() {
            if let (Some(path), Target::Region(r)) = (&b.path, &b.target)
                && let Some((_, slots)) = groups.get_mut(&key(r))
                && self.local_policy(path).is_some()
            {
                slots.push(b.slot);
            }
        }
        groups.into_iter().filter_map(|((object, offset, length), (active, slots))| {
            (!slots.is_empty()).then_some((Region { object, offset, length }, slots, active))
        }).collect()
    }

    pub(super) fn open_window(&self, id: LocalFileId) -> Result<Window, Error> {
        self.files
            .handles
            .get(&id)
            .map(|f| key(&f.region))
            .ok_or(Error::Missing)
    }

    pub(super) fn remember_inode(&mut self, region: &Region, slot: Slot) {
        self.files.inodes.entry(key(region)).or_insert(slot);
    }

    pub(crate) fn local_links(&mut self, id: LocalFileId) -> Option<LocalFileLinks> {
        let open = self.files.handles.get(&id)?;
        let mut first = open.slot;
        let mut count = 0;
        for binding in self.file_candidates(open.region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND) {
            if matches!(&binding.target, Target::Region(r) if r == &open.region) {
                first = first.min(binding.slot);
                count += 1;
            }
        }
        let inode = self.files.inodes.entry(key(&open.region)).or_insert(first);
        Some(LocalFileLinks { inode: u64::from(*inode) + 3, count })
    }

    pub(super) fn forget_unlinked_eof(&mut self, region: &Region) {
        let k = key(region);
        if (self.files.eofs.contains_key(&k) || self.files.inodes.contains_key(&k) || self.files.times.contains_key(&k) || self.files.shared.contains_key(&k))
            && !self.files.open_windows.contains_key(&k)
            && !self
                .file_candidates(region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND)
                .any(|b| matches!(&b.target, Target::Region(r) if r == region))
        {
            self.files.eofs.remove(&k);
            self.files.times.remove(&k);
            self.files.inodes.remove(&k);
            if let Some(generation) = self.files.shared.remove(&k) {
                generation.fetch_add(1, Ordering::Release);
            }
        }
    }

    fn reap_file(&mut self, id: LocalFileId) {
        if let Some(region) = self.files.reap(id) {
            self.forget_unlinked_eof(&region);
        }
    }

    pub(super) fn saved_eofs(&self) -> BTreeMap<Slot, u64> {
        if self.files.eofs.is_empty() {
            return BTreeMap::new();
        }
        self.file_view()
            .filter_map(|binding| {
                let Target::Region(region) = &binding.target else {
                    return None;
                };
                Some((binding.slot, *self.files.eofs.get(&key(region))?))
            })
            .collect()
    }

    pub(crate) fn grant_workspace(
        &mut self,
        writable: u64,
        capacity: u64,
        grants: &[(Slot, Region)],
    ) -> Result<BTreeMap<ObjectId, alloc::sync::Weak<()>>, EnvironmentError> {
        if self.trial_copies.is_none() || self.files.workspace.is_some()
            || !self.files.handles.is_empty() || !self.files.outputs.is_empty()
            || self.has_pending() || !self.local_dirs.contains_key("/")
        {
            return Err(EnvironmentError::Busy);
        }
        let mut inputs = BTreeMap::new();
        for (slot, region) in grants {
            let binding = self.resolve(*slot)?;
            if binding.path.is_none() || self.region(*slot)? != region
                || region.offset != 0 || self.files.eofs.contains_key(&key(region))
                || inputs.insert(region.object.clone(), Arc::new(())).is_some()
            {
                return Err(EnvironmentError::TypeMismatch);
            }
        }
        for binding in self.file_view() {
            if let Target::Region(r) = &binding.target
                && inputs.contains_key(&r.object)
                && self.modes.get(binding.path.as_deref().unwrap()).is_none_or(|m| m & 0o222 != 0)
            {
                return Err(EnvironmentError::TypeMismatch);
            }
        }
        let guards = inputs.iter().map(|(id, token)| (id.clone(), Arc::downgrade(token))).collect();
        let writable = writable.min(self.local_dirs["/"].quota_bytes.unwrap_or(u64::MAX));
        self.files.workspace = Some(Workspace { writable, capacity, inputs });
        self.files.charged = None;
        if let Err(error) = self.check_usage(None, 0, 0) {
            self.files.workspace = None;
            self.files.charged = None;
            return Err(error);
        }
        Ok(guards)
    }

    pub(super) fn workspace_limit(&self) -> Option<u64> {
        self.files.workspace.as_ref().map(|w| w.writable)
    }

    pub(super) fn input_backing(&self, object: &ObjectId) -> bool {
        self.files.workspace.as_ref().is_some_and(|w| w.inputs.contains_key(object))
    }

    /// Raw named binds and standalone backing replacement do not carry an
    /// EOF reservation. Count the new window before making it visible. An old
    /// alias or live descriptor continues to retain the replaced bytes.
    pub(crate) fn check_window(
        &mut self, slot: Slot, next: &Region,
    ) -> Result<(), EnvironmentError> {
        if self.files.workspace.is_none() { return Ok(()); }
        let state = self.state(slot)?;
        let binding = &state.entry.binding;
        let path = self.native_path(binding).or_else(|| {
            state.queued.and_then(|i| self.pending[i].removed_path.as_ref().map(|p| p.0.as_str()))
        });
        let Some(path) = path else { return Ok(()) };
        let limit = self.local_ceiling(path);
        let mut window = next.clone();
        if let Some(id) = self.effective_object(&next.object) {
            window.object = id.clone();
        }
        let retained = |r: &Region| self.files.open_windows.contains_key(&key(r))
            || self.file_view().any(|b| b.slot != slot && matches!(&b.target, Target::Region(t) if t == r));
        if retained(&window) { return Ok(()); }
        let release = match &binding.target {
            Target::Region(old) if state.entry.present && binding.path.is_some()
                && !self.input_backing(&old.object) && !retained(old) =>
                self.files.eofs.get(&key(old)).copied().unwrap_or(old.length),
            _ => 0,
        };
        let len = self.files.eofs.get(&key(&window)).copied().unwrap_or(window.length);
        if len > release {
            let total = self.files.reserved.checked_add(len - release).ok_or(EnvironmentError::Exhausted)?;
            self.check_usage(limit, total, 0)?;
        }
        Ok(())
    }

    pub(super) fn promote_input(&mut self, limit: Option<u64>, region: &Region) -> Result<(), EnvironmentError> {
        // No host growth: the full original window moves into the
        // writable sum under the same lock as chmod and all reservations.
        self.check_usage(limit, self.files.reserved, region.length)?;
        self.files.workspace.as_mut().unwrap().inputs.remove(&region.object);
        self.files.charged = None;
        Ok(())
    }

    fn check_usage(
        &mut self, limit: Option<u64>, reserved: u64, promoted: u64,
    ) -> Result<(), EnvironmentError> {
        let used = self.charged_file_bytes()?;
        let writable = used.writable.checked_add(reserved)
            .and_then(|n| n.checked_add(promoted)).ok_or(EnvironmentError::Exhausted)?;
        if limit.is_some_and(|n| writable > n)
            || self.files.workspace.as_ref().is_some_and(|w| {
                writable > w.writable || used.total.checked_add(reserved).is_none_or(|n| n > w.capacity)
            })
        {
            return Err(EnvironmentError::Exhausted);
        }
        Ok(())
    }

    fn charged_file_bytes(&mut self) -> Result<Usage, EnvironmentError> {
        if let Some(used) = self.files.charged {
            return Ok(used);
        }
        // Open, unlinked files and named aliases share this union. A cached
        // total avoids scanning the namespace on every write in one lease.
        let mut files = BTreeMap::new();
        for binding in self.file_view() {
            if let Target::Region(r) = &binding.target
                && (self.files.workspace.is_some()
                    || self.local_policy(binding.path.as_deref().unwrap()).is_some())
            {
                let k = key(r);
                let len = self.files.eofs.get(&k).copied().unwrap_or(r.length);
                files.insert(k, len);
            }
        }
        for opened in self.files.handles.values() {
            files.insert(key(&opened.region), opened.eof);
        }
        let mut used = Usage::default();
        for ((object, _, _), len) in files {
            used.total = used.total.checked_add(len).ok_or(EnvironmentError::Exhausted)?;
            if !self.input_backing(&object) {
                used.writable += len;
            }
        }
        self.files.charged = Some(used);
        Ok(used)
    }

    // Policy changes and moves are rare. Tighten live descriptions here
    // instead of rescanning every alias during each ordinary write.
    pub(super) fn tighten_open_limits(&mut self) {
        if self.files.workspace.is_none() || self.files.handles.is_empty() { return; }
        let limits: Vec<_> = self.file_view().filter_map(|b| {
            let Target::Region(r) = &b.target else { return None };
            Some((self.open_file_identity(r)?, self.local_ceiling(b.path.as_deref()?)?))
        }).collect();
        for (id, limit) in limits {
            let file = self.files.handles.get_mut(&id).unwrap();
            file.quota = Some(limit.min(file.quota.unwrap_or(u64::MAX)));
        }
    }

    pub(crate) fn open_local(
        &mut self,
        slot: Slot,
        expected: &Region,
    ) -> Result<Option<OpenLocalFile>, Error> {
        let b = self.resolve(slot).map_err(Error::Environment)?;
        if b.target != Target::Region(expected.clone()) {
            return Err(Error::Busy);
        }
        let Some(path) = b.path.as_deref() else { return Ok(None) };
        let Some(policy) = self.local_policy(path) else { return Ok(None) };
        let quota = policy.quota_bytes.or_else(|| self.local_ceiling(path));
        let k = key(expected);
        let id = if let Some(&id) = self.files.open_windows.get(&k) {
            let f = self.files.handles.get_mut(&id).unwrap();
            f.references = f.references.checked_add(1).ok_or_else(exhausted)?;
            id
        } else {
            self.files.next = self.files.next.checked_add(1).ok_or_else(exhausted)?;
            let id = LocalFileId(self.files.next);
            let eof = self.files.eofs.get(&k).copied().unwrap_or(expected.length);
            self.files.open_windows.insert(k, id);
            self.files.handles.insert(
                id,
                OpenFile {
                    region: expected.clone(),
                    slot,
                    eof,
                    references: 1,
                    quota,
                    reservation: None,
                },
            );
            id
        };
        Ok(Some(OpenLocalFile {
            id,
            backing: expected.clone(),
            eof: self.files.handles[&id].eof,
        }))
    }

    pub(crate) fn mark_local_shared(&mut self, id: LocalFileId) -> Result<(), Error> {
        let open = self.files.handles.get(&id).ok_or(Error::Missing)?;
        self.files.touch_shared(key(&open.region));
        Ok(())
    }

    pub(crate) fn close_local(&mut self, id: LocalFileId) {
        if let Some(file) = self.files.handles.get_mut(&id) {
            file.references = file.references.saturating_sub(1);
        }
        self.reap_file(id);
    }

    pub(crate) fn reserve_output(
        &mut self, writer: &ObjectId, path: &str, bytes: u64,
    ) -> Result<(), Error> {
        let limit = self.check_new_output(path)?;
        let reserved = self.files.reserved.checked_add(bytes).ok_or_else(exhausted)?;
        self.check_usage(Some(limit), reserved, 0).map_err(Error::Environment)?;
        let names = self.files.outputs.entry(writer.clone()).or_default();
        if names.contains_key(path) {
            return Err(Error::Busy);
        }
        names.insert(path.into(), bytes);
        self.files.reserved = reserved;
        Ok(())
    }

    pub(crate) fn cancel_outputs(&mut self, writer: &ObjectId, path: Option<&str>) {
        let Some(names) = self.files.outputs.get_mut(writer) else { return };
        if let Some(p) = path {
            self.files.reserved -= names.remove(p).unwrap_or_default();
            if !names.is_empty() { return; }
        }
        self.files.reserved -= names.values().sum::<u64>();
        self.files.outputs.remove(writer);
    }

    pub(crate) fn publish_outputs(
        &mut self, writer: &ObjectId, files: &BTreeMap<String, (u16, Region)>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<BindingChange>, Error> {
        let names = self.files.outputs.get(writer).ok_or(Error::Missing)?;
        if files.len() != names.len() || files.iter().any(|(p, (mode, r))| {
            *mode > 0o777 || r.offset != 0 || names.get(p) != Some(&r.length)
        }) {
            return Err(Error::InvalidPath);
        }
        // Directory permissions, policy, free space and names can all change
        // while the producer runs. Check the full set under one table lock.
        let mut limit = u64::MAX;
        let mut nodes = self.nodes.clone();
        let mut unique = BTreeSet::new();
        let mut entries = Vec::with_capacity(files.len());
        for (path, (mode, region)) in files {
            limit = limit.min(self.check_new_output(path)?);
            let name = format!("linux.local.{}", region.object);
            if self.lookup_name(&name).is_some() || !unique.insert(&region.object)
                || self.input_backing(&region.object)
                || region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND
                || self.trial_copies.as_ref().is_some_and(|copies| copies.contains_key(&region.object))
            {
                return Err(Error::Busy);
            }
            nodes.introduce(path, false).map_err(Error::Environment)?;
            let slot = Slot::try_from(self.slot_count() + entries.len()).map_err(|_| exhausted())?;
            entries.push((slot, name, path, *mode, region));
        }
        self.check_usage(Some(limit), self.files.reserved, 0).map_err(Error::Environment)?;
        self.slots.try_reserve(entries.len()).map_err(|_| Error::Environment(EnvironmentError::OutOfMemory))?;
        let mut changes = Vec::with_capacity(entries.len());
        if stopped() { return Err(Error::Busy); }
        self.nodes = nodes;
        for (slot, name, path, mode, region) in entries {
            self.insert_slot(slot, &name, iface_environment::TargetKind::Region, Some(path));
            let change = self.fill_local(slot, path, mode, region.clone(), region.length)
                .expect("fresh region slot and dedicated zero-offset backing")
                .expect("first fill");
            changes.push(change);
        }
        self.cancel_outputs(writer, None);
        Ok(changes)
    }

    pub(crate) fn reserve_eof(
        &mut self,
        id: LocalFileId,
        writer: &ObjectId,
        eof: u64,
    ) -> Result<(), Error> {
        let file = self.files.handles.get(&id).ok_or(Error::Missing)?;
        if self.input_backing(&file.region.object) {
            return Err(Error::PermissionDenied);
        }
        if file.reservation.as_ref().is_some_and(|(w, _)| w != writer) {
            return Err(Error::Busy);
        }
        let needed = eof.saturating_sub(file.eof);
        let reserved = (self.files.reserved - file.reserved())
            .checked_add(needed)
            .ok_or_else(exhausted)?;
        if needed > file.reserved() && (file.quota.is_some() || self.files.workspace.is_some()) {
            self.check_usage(file.quota, reserved, 0).map_err(Error::Environment)?;
        }
        self.files.reserved = reserved;
        self.files.handles.get_mut(&id).unwrap().reservation = Some((writer.clone(), eof));
        Ok(())
    }

    pub(crate) fn cancel_eof(&mut self, id: LocalFileId, writer: &ObjectId) {
        if let Some(file) = self.files.handles.get_mut(&id)
            && file.reservation.as_ref().is_some_and(|(w, _)| w == writer)
        {
            self.files.reserved -= file.reserved();
            file.reservation = None;
            self.reap_file(id);
        }
    }

    pub(crate) fn publish_eofs(
        &mut self,
        writer: &ObjectId,
        updates: &[LocalFileUpdate],
        modified: &[Option<iface_environment::FileTime>],
    ) -> Result<Vec<BindingChange>, Error> {
        if (!modified.is_empty() && updates.len() != modified.len())
            || modified.iter().flatten().any(|t| !t.is_valid())
        {
            return Err(Error::InvalidPath);
        }
        let mut by_window = BTreeMap::new();
        let mut destinations = BTreeSet::new();
        let mut growth_limit = None;
        for u in updates {
            let file = self.files.handles.get(&u.file).ok_or(Error::Missing)?;
            if file.region != u.expected
                || !file
                    .reservation
                    .as_ref()
                    .is_some_and(|(w, eof)| w == writer && *eof == u.eof)
            {
                return Err(Error::Busy);
            }
            if u.eof > u.backing.length
                || (u.backing != u.expected
                    && (u.backing.offset != 0
                        || u.backing.length < u.expected.length
                        || (u.backing.object == u.expected.object && u.expected.offset != 0)))
            {
                return Err(Error::InvalidPath);
            }
            if u.eof > file.eof && let Some(limit) = file.quota {
                growth_limit = Some(limit.min(growth_limit.unwrap_or(u64::MAX)));
            }
            if self.input_backing(&u.backing.object) {
                return Err(Error::PermissionDenied);
            }
            let dest = key(&u.backing);
            if !destinations.insert(dest.clone())
                || self
                    .files
                    .open_windows
                    .get(&dest)
                    .is_some_and(|id| *id != u.file)
                || by_window.insert(key(&u.expected), u).is_some()
            {
                return Err(Error::Busy);
            }
            if self
                .trial_copies
                .as_ref()
                .and_then(|m| m.get(&u.backing.object))
                .is_some_and(|id| id != &u.backing.object)
            {
                return Err(Error::Busy);
            }
        }
        if self.files.workspace.is_some() && growth_limit.is_some() {
            self.check_usage(growth_limit, self.files.reserved, 0).map_err(Error::Environment)?;
        }
        let mut changes = Vec::new();
        // Select every still-linked alias of the expected backing before editing any slot.
        if updates.iter().any(|u| u.expected != u.backing) {
            let include_mount = updates.iter().any(|u| u.expected.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND);
            let aliases: Vec<_> = self
                .file_candidates(include_mount)
                .filter_map(|b| {
                    let Target::Region(r) = &b.target else {
                        return None;
                    };
                    let update = *by_window.get(&key(r))?;
                    (update.backing != *r
                        && self.local_policy(b.path.as_deref()?).is_some())
                    .then_some((b.slot, update))
                })
                .collect();
            for (slot, u) in aliases {
                if let Some(change) =
                    self.publish_local_backing(slot, &u.expected, u.backing.clone())?
                {
                    changes.push(change);
                }
            }
        }
        for (index, u) in updates.iter().enumerate() {
            let file = self.files.handles.get_mut(&u.file).unwrap();
            self.files.reserved -= file.reserved();
            file.reservation = None;
            file.region = u.backing.clone();
            file.eof = u.eof;
            self.files.move_shared(key(&u.expected), key(&u.backing));
            if u.backing != u.expected {
                if let Some(inode) = self.files.inodes.get(&key(&u.expected)).copied() {
                    self.files.inodes.insert(key(&u.backing), inode);
                }
                if let Some(stamp) = self.files.times.get(&key(&u.expected)).copied() {
                    self.files.times.insert(key(&u.backing), stamp);
                }
                self.files.open_windows.remove(&key(&u.expected));
                self.files.open_windows.insert(key(&u.backing), u.file);
            }
            if let Some(at) = modified.get(index).copied().flatten() {
                self.files
                    .times
                    .entry(key(&u.backing))
                    .or_default()
                    .write(at);
            }
            self.files.set_eof(&u.backing, u.eof);
            self.reap_file(u.file);
            if u.backing != u.expected {
                self.forget_unlinked_eof(&u.expected);
            }
        }
        Ok(changes)
    }
}
