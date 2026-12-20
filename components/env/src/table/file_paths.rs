//! Edits of the environment's file view. The caller holds the live table lock.
use super::{BindingChange, BindingTable, DIRECTORY};
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use iface_environment::{
    FileEntry, FilePathError as Error, LocalCreate, LocalDirectory, LocalLink, Region, Slot, Target, TargetKind,
    path_ancestors,
};

fn validate(path: &str) -> Result<(), Error> {
    if path == "/" {
        return Err(Error::Busy);
    }
    if !path.starts_with('/')
        || path[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.contains('\0'))
    {
        return Err(Error::InvalidPath);
    }
    Ok(())
}

pub(super) fn subtree<T>(map: &BTreeMap<String, T>, path: &str) -> Vec<String> {
    let prefix = format!("{path}/");
    map.get_key_value(path)
        .map(|(p, _)| p.clone())
        .into_iter()
        .chain(
            map.range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .map(|(p, _)| p.clone()),
        )
        .collect()
}

impl BindingTable {
    // A renamed or removed volume entry already has a private slot override.
    // Consult it before returning the inherited name.
    fn inherited_path_visible(&self, path: &str, slot: Slot) -> bool {
        self.overrides.get(&slot).is_none_or(|row|
            row.entry.present && row.entry.binding.path.as_deref() == Some(path))
    }

    pub(super) fn path_slot(&self, path: &str) -> Option<Slot> {
        self.paths.get(path).copied().or_else(|| {
            let slot = *self.volume.as_ref()?.paths.get(path)?;
            self.inherited_path_visible(path, slot).then_some(slot)
        })
    }

    pub(super) fn paths_with_prefix<'a>(&'a self, prefix: &'a str)
        -> impl Iterator<Item = (&'a String, &'a Slot)> + 'a
    {
        use core::ops::Bound::{Included, Unbounded};
        let local = self.paths.range::<str, _>((Included(prefix), Unbounded))
            .take_while(move |(name, _)| name.starts_with(prefix));
        let inherited = self.volume.iter().flat_map(move |volume|
            volume.paths.range::<str, _>((Included(prefix), Unbounded))
                .take_while(move |(name, _)| name.starts_with(prefix)))
            .filter(move |(name, slot)| !self.paths.contains_key(*name)
                && self.inherited_path_visible(name, **slot));
        local.chain(inherited)
    }

    pub(crate) fn directory_children(&self, prefix: &str)
        -> Result<BTreeMap<String, iface_environment::DirectoryChild>, iface_environment::EnvironmentError>
    {
        let mut entries = BTreeMap::new();
        self.visit_directory_children(prefix, &mut |name, binding| {
            let child = match binding {
                Some(binding) => iface_environment::DirectoryChild::Binding(binding.clone()),
                None => iface_environment::DirectoryChild::Directory,
            };
            entries.insert(name.into(), child);
            Ok(())
        })?;
        Ok(entries)
    }

    pub(crate) fn visit_directory_children(
        &self, prefix: &str,
        visit: &mut dyn FnMut(&str, Option<&iface_environment::Binding>) -> Result<(), iface_environment::EnvironmentError>,
    ) -> Result<(), iface_environment::EnvironmentError> {
        use core::ops::Bound::{Included, Unbounded};
        let directories = self.modes.range::<str, _>((Included(prefix), Unbounded))
            .take_while(|(path, _)| path.starts_with(prefix))
            .filter(|(_, mode)| **mode & DIRECTORY != 0)
            .map(|(path, _)| (path.as_str(), None));
        let files = self.paths_with_prefix(prefix).map(|(path, slot)| {
            let row = self.state(*slot).expect("indexed file slot");
            (path.as_str(), Some(&row.entry.binding))
        });
        // Descendants of a directory are consecutive in each source path index.
        // Keep borrowed names and binding pointers until the visitor selects its rows.
        let mut rows = Vec::new();
        let mut previous_dir = None;
        for (path, binding) in directories.chain(files) {
            let relative = &path[prefix.len()..];
            if relative.is_empty() { continue; }
            let (name, binding) = relative.split_once('/').map_or((relative, binding), |(dir, _)| (dir, None));
            if binding.is_none() && previous_dir == Some(name) { continue; }
            previous_dir = binding.is_none().then_some(name);
            rows.try_reserve(1).map_err(|_| iface_environment::EnvironmentError::OutOfMemory)?;
            rows.push((name, binding));
        }
        // An implied directory wins over a file with the same name.
        rows.sort_unstable_by(|a, b| a.0.cmp(b.0).then(a.1.is_some().cmp(&b.1.is_some())));
        rows.dedup_by(|later, earlier| later.0 == earlier.0);
        for (name, binding) in rows {
            visit(name, binding)?;
        }
        Ok(())
    }

    fn detach_indexed_path(&mut self, path: &str) -> Option<Slot> {
        self.paths.remove(path).or_else(|| self.path_slot(path))
    }

    pub(crate) fn is_symlink(&self, path: &str) -> bool {
        self.symlinks.as_ref().is_some_and(|links| links.contains_key(path))
    }

    fn claim_link_name(&mut self, path: &str) {
        if self.waiting.is_empty() { return; }
        self.claim_file_name(path);
        // A later fill must not publish a file under a newly installed link.
        let descendants: Vec<_> = self.waiting.iter()
            .filter(|(_, name, _)| path_ancestors(name).any(|parent| parent == path))
            .map(|(slot, _, _)| slot).collect();
        for slot in descendants { self.waiting.take(slot); }
    }

    pub(crate) fn create_symlink(&mut self, path: &str, target: &[u8]) -> Result<bool, Error> {
        if target.is_empty() || target.len() > 4095 || target.contains(&0) {
            return Err(Error::InvalidPath);
        }
        self.check_edit_parent(path)?;
        if self.is_symlink(path) || self.lookup_path(path) != FileEntry::Absent {
            return Ok(false);
        }
        self.nodes.introduce(path, true).map_err(Error::Environment)?;
        let inode = self.nodes.inode(path).expect("new link has a namespace identity");
        self.claim_link_name(path);
        self.retain_parents(path);
        let links = self.symlinks.get_or_insert_with(Default::default);
        Arc::make_mut(links).insert(path.into(), iface_environment::FileSymlink {
            inode, target: target.into(),
        });
        self.missing_paths.clear();
        Ok(true)
    }

    pub(crate) fn probe_path(&mut self, path: &str) -> Result<FileEntry, Error> {
        // Select the loop once so link-free tables never consult a link index
        // while visiting ordinary path components.
        if self.symlinks.is_some() {
            self.probe_ancestors::<true>(path)
        } else {
            self.probe_ancestors::<false>(path)
        }
    }

    fn probe_ancestors<const LINKS: bool>(&mut self, path: &str) -> Result<FileEntry, Error> {
        for parent in path_ancestors(path) {
            // Explicit bindings can coexist with named children in an Agent
            // file view. Check the projected type before creating a late slot.
            if (LINKS && self.is_symlink(parent)) || (self.path_slot(parent).is_some() && matches!(self.lookup_path(parent), FileEntry::File(_))) {
                return Err(Error::NotDirectory);
            }
            if self.modes.get(parent).is_some_and(|mode| mode & 0o100 == 0) {
                return Err(Error::PermissionDenied);
            }
        }
        Ok(self.lookup_path(path))
    }

    fn check_search(&mut self, path: &str) -> Result<(), Error> {
        validate(path)?;
        for parent in path_ancestors(path) {
            if self.is_symlink(parent) { return Err(Error::NotDirectory); }
            match self.lookup_path(parent) {
                FileEntry::Absent => return Err(Error::Missing),
                FileEntry::File(_) => return Err(Error::NotDirectory),
                FileEntry::Directory => (),
            }
            if self.modes.get(parent).is_some_and(|m| m & 0o100 == 0) {
                return Err(Error::PermissionDenied);
            }
        }
        Ok(())
    }

    fn check_edit_parent(&mut self, path: &str) -> Result<(), Error> {
        self.check_search(path)?;
        let parent = path.rsplit_once('/').unwrap().0;
        let parent = if parent.is_empty() { "/" } else { parent };
        if self.modes.get(parent).is_some_and(|m| m & 0o200 == 0) {
            return Err(Error::PermissionDenied);
        }
        Ok(())
    }

    pub(super) fn has_children(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        self.symlinks.as_ref().is_some_and(|links| links.range(prefix.clone()..).next().is_some_and(|(p, _)| p.starts_with(&prefix)))
            || self.paths_with_prefix(&prefix).next().is_some()
            || self
                .modes
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix))
    }

    pub(super) fn prune_parents(&mut self, path: &str) {
        // Native unbinding can remove the last name implying an ancestor.
        // Linux path edits retain their parent as an explicit directory.
        let mut rest = path;
        while let Some((parent, _)) = rest.rsplit_once('/') {
            if parent.is_empty() || self.modes.get(parent).is_some_and(|m| m & DIRECTORY != 0)
                || self.has_children(parent) { break; }
            self.nodes.remove(parent);
            rest = parent;
        }
    }

    // A parent inferred from its last named child remains an empty directory
    // after a Linux path edit. It must also survive the next environment save.
    fn retain_parents(&mut self, path: &str) {
        for parent in path_ancestors(path).filter(|p| *p != "/") {
            self.modes.entry(parent.into()).or_insert(DIRECTORY | 0o755);
        }
    }

    fn detach_path(&mut self, path: &str) {
        self.files.charged = None;
        if let Some(slot) = self.detach_indexed_path(path) {
            let binding = &mut self.state_mut(slot).entry.binding;
            binding.path = None;
            if let Target::Region(r) = &binding.target {
                let old = r.clone();
                self.forget_unlinked_eof(&old);
            }
        }
        if self.is_symlink(path) {
            let links = Arc::make_mut(self.symlinks.as_mut().unwrap());
            links.remove(path);
            if links.is_empty() { self.symlinks = None; }
        }
        self.nodes.remove(path);
        self.local_dirs.remove(path);
        self.pending_local_removals.remove(path);
        self.modes.remove(path);
        self.missing_paths.clear();
    }

    pub(crate) fn unlink_file(
        &mut self,
        path: &str,
        at: Option<iface_environment::FileTime>,
    ) -> Result<(), Error> {
        self.check_edit_parent(path)?;
        if self.is_symlink(path) {
            if let Some(now) = at { self.stamp_parent(path, now); }
            self.detach_path(path);
            return Ok(());
        }
        match self.lookup_path(path) {
            FileEntry::File(_) => {
                if let Some(now) = at {
                    self.stamp_entry(path, now, false);
                    self.stamp_parent(path, now);
                }
                self.retain_parents(path);
                self.detach_path(path);
                Ok(())
            }
            FileEntry::Directory => Err(Error::IsDirectory),
            FileEntry::Absent => Err(Error::Missing),
        }
    }

    pub(crate) fn rmdir(
        &mut self,
        path: &str,
        at: Option<iface_environment::FileTime>,
    ) -> Result<(), Error> {
        self.check_edit_parent(path)?;
        if self.is_symlink(path) { return Err(Error::NotDirectory); }
        match self.lookup_path(path) {
            FileEntry::Directory if self.has_children(path) => Err(Error::NotEmpty),
            FileEntry::Directory => {
                if let Some(now) = at { self.stamp_parent(path, now); }
                self.retain_parents(path);
                self.detach_path(path);
                Ok(())
            }
            FileEntry::File(_) => Err(Error::NotDirectory),
            FileEntry::Absent => Err(Error::Missing),
        }
    }

    pub(crate) fn rename_path(
        &mut self,
        from: &str,
        to: &str,
        at: Option<iface_environment::FileTime>,
    ) -> Result<(), Error> {
        self.files.charged = None;
        self.check_edit_parent(from)?;
        let source = self.lookup_path(from);
        let source_link = self.is_symlink(from);
        if !source_link && source == FileEntry::Absent {
            return Err(Error::Missing);
        }
        self.check_edit_parent(to)?;
        if from == to {
            return Ok(());
        }
        if source == FileEntry::Directory && path_ancestors(to).any(|p| p == from) {
            return Err(Error::InvalidPath);
        }
        let destination = self.lookup_path(to);
        if source_link && destination == FileEntry::Directory { return Err(Error::IsDirectory); }
        if self.is_symlink(to) && source == FileEntry::Directory { return Err(Error::NotDirectory); }
        match (&source, destination) {
            (FileEntry::File(_), FileEntry::Directory) => return Err(Error::IsDirectory),
            (FileEntry::Directory, FileEntry::File(_)) => return Err(Error::NotDirectory),
            (FileEntry::Directory, FileEntry::Directory) if self.has_children(to) => {
                return Err(Error::NotEmpty);
            }
            (FileEntry::File(a), FileEntry::File(b))
                if matches!(a.target, Target::Region(_)) && a.target == b.target =>
            {
                return Ok(());
            }
            _ => (),
        }
        if let Some(now) = at {
            self.stamp_entry(from, now, false);
            self.stamp_entry(to, now, false);
            self.stamp_parent(from, now);
            self.stamp_parent(to, now);
        }
        let link_names = self.symlinks.as_ref().map(|links| subtree(links, from)).unwrap_or_default();
        let mut paths: Vec<_> = self.paths_with_prefix(from)
            .filter(|(p, _)| p.len() == from.len() || p.as_bytes().get(from.len()) == Some(&b'/'))
            .map(|(p, _)| p.clone()).collect();
        paths.sort_unstable();
        let modes = subtree(&self.modes, from);
        let policies = subtree(&self.local_dirs, from);
        self.retain_parents(from);
        self.detach_path(to);
        if !link_names.is_empty() {
            for path in link_names {
                let name = format!("{to}{}", &path[from.len()..]);
                self.claim_link_name(&name);
                let links = Arc::make_mut(self.symlinks.as_mut().expect("source symlink"));
                let link = links.remove(&path).expect("indexed symlink");
                links.insert(name, link);
            }
        }
        for path in paths {
            let new = format!("{to}{}", &path[from.len()..]);
            let slot = self.detach_indexed_path(&path).expect("indexed file");
            if (path.starts_with("/dev/shm/") || new.starts_with("/dev/shm/"))
                && self.local_policy(&path).is_some()
                && let Target::Region(r) = &self.state(slot).map_err(Error::Environment)?.entry.binding.target
            {
                let region = r.clone();
                self.files.remember_shared(&region);
            }
            self.claim_file_name(&new);
            self.state_mut(slot).entry.binding.path = Some(new.clone());
            self.paths.insert(new, slot);
        }
        self.nodes.move_subtree(from, to);
        for path in policies {
            let new = format!("{to}{}", &path[from.len()..]);
            let policy = self
                .local_dirs
                .remove(&path)
                .expect("indexed directory policy");
            if self.pending_local_removals.remove(&path) {
                self.pending_local_removals.insert(new.clone());
            }
            self.local_dirs.insert(new, policy);
        }
        for path in modes {
            let mode = self.modes.remove(&path).expect("indexed file mode");
            let new = format!("{to}{}", &path[from.len()..]);
            self.claim_file_name(&new);
            self.modes.insert(new, mode);
        }
        self.tighten_open_limits();
        Ok(())
    }
}

impl BindingTable {
    fn local_root<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.local_dirs.is_empty() {
            return None;
        }
        path_ancestors(path)
            .chain(core::iter::once(path))
            .filter(|p| self.local_dirs.contains_key(*p))
            .last()
    }

    pub(super) fn local_ceiling(&self, path: &str) -> Option<u64> {
        let limit = self.workspace_limit()?;
        Some(path_ancestors(path).chain(core::iter::once(path))
            .filter_map(|p| self.local_dirs.get(p)?.quota_bytes)
            .fold(limit, u64::min))
    }

    pub(crate) fn local_policy(&self, path: &str) -> Option<LocalDirectory> {
        let mut policy = *self.local_dirs.get(self.local_root(path)?)?;
        // A smaller ancestor remains binding. No explicit output capability
        // is inferred for a declaration which does not have one.
        if policy.quota_bytes.is_some() && let Some(limit) = self.local_ceiling(path) {
            policy.quota_bytes = Some(limit);
        }
        Some(policy)
    }

    pub(crate) fn link_local(
        &mut self,
        from: &str,
        to: &str,
    ) -> Result<(LocalLink, Option<BindingChange>), Error> {
        validate(from)?;
        validate(to)?;
        let root = self.local_root(from);
        if root.is_none() || root != self.local_root(to) {
            return Ok((LocalLink::CrossDevice, None));
        }
        self.check_search(from)?;
        let source = match self.lookup_path(from) {
            FileEntry::File(binding) => binding,
            FileEntry::Directory => return Err(Error::IsDirectory),
            FileEntry::Absent => return Err(Error::Missing),
        };
        let Target::Region(region) = &source.target else {
            return Err(Error::Missing);
        };
        self.check_edit_parent(to)?;
        if self.is_symlink(to) || self.lookup_path(to) != FileEntry::Absent {
            return Ok((LocalLink::Occupied, None));
        }
        let mut serial = self.slot_count();
        let name = loop {
            let name = format!("linux.link.{serial}");
            if self.lookup_name(&name).is_none() {
                break name;
            }
            serial = serial.checked_add(1).ok_or(Error::Environment(
                iface_environment::EnvironmentError::Exhausted,
            ))?;
        };
        let slot = self.declare(&name, TargetKind::Region, Some(to)).map_err(Error::Environment)?;
        self.remember_inode(region, source.slot);
        if from.starts_with("/dev/shm/") || to.starts_with("/dev/shm/") {
            self.files.remember_shared(region);
        }
        // Both names belong to this table, so the source already has its
        // effective trial target. A fresh slot makes the fill immediate.
        let change = self.bind_effective(slot, source.target, None).map_err(Error::Environment)?;
        if let Some(mode) = self.modes.get(from).copied() {
            self.modes.insert(to.into(), mode);
        }
        Ok((LocalLink::Linked, change))
    }

    pub(crate) fn chmod_file(
        &mut self, path: &str, region: &Region, mode: u16,
    ) -> Result<(), iface_environment::EnvironmentError> {
        if let Some(root) = self.local_root(path) {
            let aliases: Vec<_> = self.file_view().filter_map(|b| {
                let name = b.path.as_deref()?;
                (matches!(&b.target, Target::Region(r) if r == region)
                    && (self.workspace_limit().is_some() || self.local_root(name) == Some(root)))
                    .then(|| String::from(name))
            }).collect();
            if mode & 0o222 != 0 && self.input_backing(&region.object) {
                let limit = aliases.iter().filter_map(|p| self.local_ceiling(p)).min();
                self.promote_input(limit, region)?;
            }
            for name in aliases {
                self.modes.insert(name, mode);
            }
        } else {
            self.modes.insert(path.into(), mode);
        }
        Ok(())
    }

    pub(crate) fn set_local_dir(
        &mut self,
        path: &str,
        policy: Option<LocalDirectory>,
    ) -> Result<(), Error> {
        if path != "/" {
            validate(path)?;
        }
        match self.lookup_path(path) {
            FileEntry::Directory => (),
            FileEntry::Absent => return Err(Error::Missing),
            FileEntry::File(_) => return Err(Error::NotDirectory),
        }
        self.files.charged = None;
        if let Some(policy) = policy {
            self.pending_local_removals.remove(path);
            self.local_dirs.insert(path.into(), policy);
            if path != "/" {
                self.claim_file_name(path);
                self.modes.entry(path.into()).or_insert(DIRECTORY | 0o755);
            }
            self.tighten_open_limits();
        } else if self.local_dirs.contains_key(path) {
            if path == "/" && self.workspace_limit().is_some() { return Err(Error::Busy); }
            self.pending_local_removals.insert(path.into());
        }
        Ok(())
    }

    pub(crate) fn publish_local_backing(
        &mut self,
        slot: iface_environment::Slot,
        expected: &Region,
        next: Region,
    ) -> Result<Option<BindingChange>, Error> {
        let binding = self.resolve(slot).map_err(Error::Environment)?;
        if binding.target != Target::Region(expected.clone()) {
            return Err(Error::Busy);
        }
        let path = binding.path.as_deref().ok_or(Error::Missing)?;
        if self.local_policy(path).is_none() {
            return Err(Error::PermissionDenied);
        }
        if self.input_backing(&expected.object) || self.input_backing(&next.object) {
            return Err(Error::PermissionDenied);
        }
        if next.offset != 0 || next.length < expected.length {
            return Err(Error::InvalidPath);
        }
        if expected == &next {
            return Ok(None);
        }
        // A local replacement joins any boundary notification already open for this slot.
        if expected.object != next.object && let Some(copies) = &mut self.trial_copies {
            if copies.get(&next.object).is_some_and(|id| id != &next.object) {
                return Err(Error::Busy);
            }
            copies.insert(next.object.clone(), next.object.clone());
        }
        self.files.charged = None;
        self.added_slot = None;
        self.index_dirty = true;
        let state = self.state_mut(slot);
        let change = Self::apply(state, Some(Target::Region(next)), None);
        Ok(state.queued.is_none().then_some(change))
    }

    pub(crate) fn bind_device(
        &mut self,
        path: &str,
        interface: iface_environment::Interface,
    ) -> Result<(bool, Option<BindingChange>), Error> {
        validate(path)?;
        if self.is_symlink(path) || self.probe_path(path)? != FileEntry::Absent {
            return Ok((false, None));
        }
        // The device may have been renamed while a descriptor still holds its
        // old slot. A new alias gets a distinct name and retains its own inode.
        let mut index = self.slot_count();
        let name = loop {
            let name = format!("linux.device.{index}");
            if self.lookup_name(&name).is_none() {
                break name;
            }
            index = index.checked_add(1).ok_or(Error::Environment(iface_environment::EnvironmentError::Exhausted))?;
        };
        let slot = self.declare(&name, TargetKind::Interface, Some(path)).map_err(Error::Environment)?;
        let change = self.bind(slot, Target::Interface(interface)).map_err(Error::Environment)?;
        self.modes.insert(path.into(), 0o666);
        Ok((true, change))
    }

    pub(super) fn check_new_output(&mut self, path: &str) -> Result<u64, Error> {
        self.check_edit_parent(path)?;
        if self.is_symlink(path) || self.path_slot(path).is_some() || self.lookup_path(path) != FileEntry::Absent {
            return Err(Error::Busy);
        }
        self.local_policy(path).and_then(|policy| policy.quota_bytes).ok_or(Error::Unsupported)
    }

    pub(crate) fn create_local(
        &mut self,
        path: &str,
        mode: u16,
        region: Region,
    ) -> Result<(LocalCreate, Option<BindingChange>), Error> {
        validate(path)?;
        if self.local_policy(path).is_none() {
            return Ok((LocalCreate::Outside, None));
        }
        self.check_edit_parent(path)?;
        if self.is_symlink(path) || self.lookup_path(path) != FileEntry::Absent {
            return Ok((LocalCreate::Occupied, None));
        }
        if mode > 0o777 || region.offset != 0 {
            return Err(Error::InvalidPath);
        }
        if self.input_backing(&region.object) {
            return Err(Error::PermissionDenied);
        }
        let name = format!("linux.local.{}", region.object);
        if self.find(&name).is_ok() {
            return Err(Error::Busy);
        }
        let slot = self
            .declare(&name, TargetKind::Region, Some(path))
            .map_err(Error::Environment)?;
        let change = self.fill_local(slot, path, mode, region, 0)?;
        Ok((
            LocalCreate::Created(self.resolve(slot).map_err(Error::Environment)?.clone()),
            change,
        ))
    }

    pub(super) fn fill_local(
        &mut self, slot: Slot, path: &str, mode: u16, region: Region, eof: u64,
    ) -> Result<Option<BindingChange>, Error> {
        // A freshly allocated backing belongs exclusively to this environment,
        // including when it was prepared for a new file in a trial.
        let (change, _) = self.bind_prepared(
            slot, Target::Region(region.clone()), Some(&region.object), None, true,
        ).map_err(Error::Environment)?;
        self.files.set_eof(&region, eof);
        if path.starts_with("/dev/shm/") {
            self.files.remember_shared(&region);
        }
        self.modes.insert(path.into(), mode);
        Ok(change)
    }
}
