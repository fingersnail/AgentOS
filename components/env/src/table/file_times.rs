//! File timestamps follow a region window across names. Directories are
//! identified by their canonical path and move with their subtree.
use super::{
    BindingTable,
    local_files::{Window, key},
};
use alloc::{collections::BTreeMap, string::String};
use iface_environment::{
    FileEntry, FilePathError, FileTime, FileTimeEdit, FileTimeTarget, FileTimes, Slot, Target,
};

#[derive(Clone, Copy, Default)]
pub(super) struct Stamp {
    pub(super) times: FileTimes,
    // Publication can follow a newer utimensat or chmod in another process.
    modified_at: FileTime,
}

impl Stamp {
    pub(super) fn restored(times: FileTimes) -> Self {
        Self {
            times,
            modified_at: times.changed,
        }
    }

    pub(super) fn write(&mut self, at: FileTime) {
        if at >= self.modified_at {
            self.times.modified = at;
            self.modified_at = at;
        }
        self.times.changed = self.times.changed.max(at);
    }
}

enum Key {
    Named(String),
    Region(Window),
}

impl BindingTable {
    fn time_key(&mut self, target: FileTimeTarget<'_>) -> Result<Key, FilePathError> {
        let slot = match target {
            FileTimeTarget::Path(path) if self.is_symlink(path) => return Ok(Key::Named(path.into())),
            FileTimeTarget::Path(path) => match self.lookup_path(path) {
                FileEntry::Directory => return Ok(Key::Named(path.into())),
                FileEntry::File(b) => b.slot,
                FileEntry::Absent => return Err(FilePathError::Missing),
            },
            FileTimeTarget::Binding(slot) => slot,
            FileTimeTarget::Window(region) => return Ok(Key::Region(key(region))),
            FileTimeTarget::Open(id) => return self.open_window(id).map(Key::Region),
        };
        let binding = self.resolve(slot).map_err(FilePathError::Environment)?;
        match &binding.target {
            Target::Region(r) => Ok(Key::Region(key(r))),
            _ => Err(FilePathError::Missing),
        }
    }

    pub(crate) fn file_times(
        &mut self,
        target: FileTimeTarget<'_>,
    ) -> Result<FileTimes, FilePathError> {
        Ok(match self.time_key(target)? {
            Key::Named(path) => self.nodes.times(&path),
            Key::Region(window) => self
                .files
                .times
                .get(&window)
                .map(|s| s.times)
                .unwrap_or_default(),
        })
    }

    pub(crate) fn set_times(
        &mut self,
        target: FileTimeTarget<'_>,
        edit: FileTimeEdit,
    ) -> Result<(), FilePathError> {
        if !edit.changed.is_valid()
            || edit.accessed.is_some_and(|t| !t.is_valid())
            || edit.modified.is_some_and(|t| !t.is_valid())
        {
            return Err(FilePathError::InvalidPath);
        }
        let times = match self.time_key(target)? {
            Key::Named(path) => self.nodes.times_mut(&path).ok_or(FilePathError::Missing)?,
            Key::Region(window) => {
                let stamp = self.files.times.entry(window).or_default();
                if let Some(t) = edit.accessed {
                    stamp.times.accessed = t;
                }
                if let Some(t) = edit.modified
                    && edit.changed >= stamp.modified_at
                {
                    stamp.times.modified = t;
                    stamp.modified_at = edit.changed;
                }
                stamp.times.changed = stamp.times.changed.max(edit.changed);
                return Ok(());
            }
        };
        if let Some(t) = edit.accessed {
            times.accessed = t;
        }
        if let Some(t) = edit.modified {
            times.modified = t;
        }
        times.changed = edit.changed;
        Ok(())
    }

    pub(crate) fn stamp_parent(&mut self, path: &str, now: FileTime) {
        let (parent, _) = path.rsplit_once('/').expect("canonical file path");
        let Some(times) = self.nodes.times_mut(if parent.is_empty() { "/" } else { parent }) else { return };
        times.modified = now;
        times.changed = now;
    }

    pub(crate) fn stamp_created(&mut self, path: &str, now: FileTime) {
        self.stamp_parent(path, now);
        self.stamp_entry(path, now, true);
    }

    pub(crate) fn stamp_entry(&mut self, path: &str, now: FileTime, created: bool) {
        // Interface slots and unresolved names have no ordinary file metadata.
        let _ = self.set_times(
            FileTimeTarget::Path(path),
            FileTimeEdit {
                accessed: created.then_some(now),
                modified: created.then_some(now),
                changed: now,
            },
        );
    }

    pub(super) fn saved_file_times(&self) -> BTreeMap<Slot, FileTimes> {
        if self.files.times.is_empty() {
            return BTreeMap::new();
        }
        self.file_view()
            .filter_map(|b| {
                let Target::Region(r) = &b.target else {
                    return None;
                };
                Some((b.slot, self.files.times.get(&key(r))?.times))
            })
            .collect()
    }
}
