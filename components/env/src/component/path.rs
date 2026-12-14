//! Probe the Linux file view and reserve unresolved names under the same table lock.
use super::*;
use iface_environment::{FileEntry, FileObservation, FilePathError};

#[derive(Clone, Copy)]
pub(super) enum MissingName<'a> {
    Explicit(&'a str),
    ExternalOpen,
}

#[derive(Clone, Copy)]
pub(super) enum PathProbe<'a> {
    Lookup,
    Observe,
    Reserve { name: MissingName<'a>, create_mode: Option<u16> },
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    pub(super) fn probe_linux_path(
        &self,
        env: &ObjectId,
        path: &str,
        policy: PathProbe<'_>,
    ) -> Result<FileObservation, FilePathError> {
        if let PathProbe::Reserve { create_mode: Some(mode), .. } = policy
            && mode > 0o777
        {
            return Err(FilePathError::Environment(EnvironmentError::OutOfBounds));
        }

        let probe = |table: &mut BindingTable, effects: &mut Effects| {
            Ok(self.probe_path_in_table(env, table, effects, path, policy)
                .map(|(file, declared)| (file, declared, table.redirects_pins())))
        };
        // A watched table reconciles deletions on admission. Probe it once,
        // after any restored targets have been checked. Unwatched providers
        // still need to validate the selected slot outside the table lock.
        let (mut file, declared, trial) = if self.deletion_reader.get().is_some() {
            self.with_live_targets(env, None, probe).map_err(FilePathError::Environment)??
        } else {
            let first = self.with_table(env, probe).map_err(FilePathError::Environment)??;
            if !first.1 && let FileEntry::File(binding) = &first.0.entry
                && !matches!(binding.target, Target::Open(_))
            {
                self.with_live_targets(env, Some(&[binding.slot]), probe)
                    .map_err(FilePathError::Environment)??
            } else {
                first
            }
        };
        if declared {
            let _ = self.flush_events();
        }
        if trial && !file.private_on_write {
            file.entry = self.capture_entry(env, file.entry).map_err(FilePathError::Environment)?;
        }
        Ok(file)
    }

    fn probe_path_in_table(
        &self,
        env: &ObjectId,
        table: &mut BindingTable,
        effects: &mut Effects,
        path: &str,
        policy: PathProbe<'_>,
    ) -> Result<(FileObservation, bool), FilePathError> {
        let (entry, declared) = match (table.probe_path(path)?, policy) {
            (FileEntry::Absent, PathProbe::Reserve { name, create_mode }) => {
                self.reserve_missing_path(env, table, effects, path, name, create_mode)?
            }
            (entry, _) => (entry, false),
        };
        // A local file can have a live inode, private EOF, links or dirty mapped data.
        let private_on_write = matches!(policy, PathProbe::Observe) && table.redirects_pins() && matches!(
            &entry, FileEntry::File(Binding { target: Target::Region(region), .. })
                if region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND
                    && table.local_policy(path).is_none()
        );
        Ok((FileObservation { entry, private_on_write }, declared))
    }

    fn reserve_missing_path(
        &self,
        env: &ObjectId,
        table: &mut BindingTable,
        effects: &mut Effects,
        path: &str,
        name: MissingName<'_>,
        create_mode: Option<u16>,
    ) -> Result<(FileEntry, bool), FilePathError> {
        if !path.starts_with('/') {
            return Err(FilePathError::Environment(EnvironmentError::InvalidPath));
        }
        if matches!(name, MissingName::ExternalOpen) {
            if table.local_policy(path).is_some() {
                return Ok((FileEntry::Absent, false));
            }
            if create_mode.is_some() {
                let (parent, _) = path.rsplit_once('/').ok_or(FilePathError::InvalidPath)?;
                let parent = if parent.is_empty() { "/" } else { parent };
                if table.modes.get(parent).is_some_and(|bits| bits & 0o200 == 0) {
                    return Err(FilePathError::PermissionDenied);
                }
            }
        }
        if let Some(slot) = table.waiting.slot(path) {
            if let Some(mode) = create_mode {
                table.waiting.request_mode(slot, mode);
            }
            let binding = table.native_binding(slot).map_err(FilePathError::Environment)?;
            return Ok((FileEntry::File(binding), false));
        }

        let generated;
        let name = match name {
            MissingName::Explicit(name) => name,
            MissingName::ExternalOpen => {
                generated = alloc::format!("linux.path{path}");
                &generated
            }
        };
        let known = table.find(name).ok();
        let attach = known.is_some_and(|slot| table.resolve(slot).is_ok_and(|b|
            b.target != Target::Open(TargetKind::Region) || table.native_path(b).is_some()
        ));
        let slot = self.declare_in_table(env, table, effects, name, TargetKind::Region, attach.then_some(path))
            .map_err(FilePathError::Environment)?;
        if !attach {
            // An open region reserves its path until the first binding publishes it.
            table.waiting.insert(slot, path, create_mode);
            if known.is_some() {
                self.change(effects, env, slot, name, "path_added");
            }
        }
        let binding = table.native_binding(slot).map_err(FilePathError::Environment)?;
        Ok((FileEntry::File(binding), true))
    }
}
