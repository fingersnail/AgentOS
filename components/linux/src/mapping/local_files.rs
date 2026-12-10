use super::*;
use alloc::borrow::Cow;
use iface_environment::{FileTime, LocalFileUpdate};

impl Held {
    fn restore_window(&mut self, window: &Region) {
        let start = window.offset;
        let end = start + window.length;
        let base = self.lease.view();
        self.dirty.retain(|&index, page| {
            let page_start = index as u64 * PAGE;
            let page_end = (page_start + PAGE).min(base.len() as u64);
            let from = start.max(page_start);
            let to = end.min(page_end);
            if from >= to { return true }
            if from == page_start && to == page_end { return false }
            let original = base.page(index).expect("dirty page belongs to source lease");
            for i in (from - page_start) as usize..(to - page_start) as usize {
                page.0[i].store(original.byte(i), Ordering::Relaxed);
            }
            (0..(page_end - page_start) as usize).any(|i| page.0[i].load(Ordering::Relaxed) != original.byte(i))
        });
    }
}

impl Regions {
    pub(crate) fn shared_local_mappings(&self) -> Vec<Arc<vfs::RegionFile>> {
        if !self.local_shared_mapped { return Vec::new(); }
        let mut files = BTreeMap::new();
        for area in self.areas.values().filter(|a| !matches!(a.mode, Mode::Private(_))) {
            if let Some((file, _)) = &area.file && file.shared().is_none() {
                files.entry(Arc::as_ptr(file)).or_insert_with(|| file.clone());
            }
        }
        files.into_values().collect()
    }

    pub(crate) fn uses_local(&self, file: &Arc<vfs::RegionFile>) -> bool {
        self.pending_files.contains_key(&file.local.as_ref().unwrap().key())
            || self.areas.values().any(|a| !matches!(a.mode, Mode::Private(_))
                && a.file.as_ref().is_some_and(|(f, _)| Arc::ptr_eq(f, file)))
    }

    pub(crate) fn promote_local(&mut self, space: &dyn AddressSpace, file: &Arc<vfs::RegionFile>) -> Sys<()> {
        let local = file.local.as_ref().ok_or(5)?;
        let backing = self.file_backing(file).into_owned();
        let id = backing.object.clone();
        // collect stops native writers and unmaps their PTEs. Faults cannot
        // reinstall exclusive pages until we return this Regions checkout.
        self.collect(space, &id, None, true).map_err(read_errno)?;
        let object_size = match self.held.get(&id) {
            Some(held) => held.lease.view().len() as u64,
            None => {
                let pin = self.mapper.read_source(&id).map_err(|error| error.errno(5))?;
                self.mapper.snapshot(&pin).map_err(read_errno)?.len() as u64
            }
        };
        if backing.offset != 0 || backing.length != object_size {
            self.detach_window(file, local, &backing)?;
        } else {
            if self.held.contains_key(&id) {
                self.publish_files(vec![id.clone()]).map_err(read_errno)?;
            }
            local.api.promote_local_file(&local.env, local.id, None).map_err(path::path_errno)?;
        }
        file.activate_shared(self.mapper.clone())?;
        for a in self.areas.values_mut().filter(|a| !matches!(a.mode, Mode::Private(_))
            && a.file.as_ref().is_some_and(|(f, _)| Arc::ptr_eq(f, file))) {
            a.touched = false;
            a.snapshot = None;
        }
        if !self.has_shared_writer(&id) && self.held.get(&id).is_some_and(|h|
            h.dirty.is_empty() && h.lengths.is_empty() && h.modified.is_empty()) {
            self.held.remove(&id);
            self.gate.has_leases.store(!self.held.is_empty(), Ordering::Release);
        }
        Ok(())
    }

    /// Move only this window, including bytes still private to its writer.
    /// The source lease and dirty bytes outside the window remain with that writer.
    fn detach_window(&mut self, file: &Arc<vfs::RegionFile>, local: &vfs::LocalFile, window: &Region) -> Sys<()> {
        let eof = self.file_size(file);
        let capacity = usize::try_from(window.length).map_err(|_| 27)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(capacity).map_err(|_| 12)?;
        bytes.resize(capacity, 0);
        self.read_file(None, window, 0, &mut bytes[..usize::try_from(eof).map_err(|_| 27)?])?;
        let object = self.mapper.objects.create(REGION, ObjectData { bytes, references: Vec::new() })
            .map_err(capacity_errno)?.id;
        let next = Region { object, offset: 0, length: window.length };
        let key = local.key();
        let writer = self.owner.as_ref().unwrap_or(&window.object);
        let pending = self.pending_files.get(&key);
        let update = LocalFileUpdate { file: local.id, expected: local.backing(), backing: next.clone(), eof };
        let switch = (|| {
            local.api.reserve_local_eof(&local.env, local.id, writer, eof).map_err(path::path_errno)?;
            let stamp = pending.and_then(|p| p.modified);
            local.api.promote_local_file(&local.env, local.id, Some((writer, &update, stamp)))
                .map_err(path::path_errno)
        })();
        if let Err(err) = switch {
            if pending.is_none() { local.api.cancel_local_eof(&local.env, local.id, writer); }
            self.mapper.objects.delete(&next.object).map_err(read_errno)?;
            return Err(err);
        }
        if let Some(mut staged) = self.pending_files.remove(&key) {
            staged.update = update;
            staged.published();
        } else {
            local.published(&next, eof);
            file.committed.store(eof, Ordering::Release);
        }
        if let Some(held) = self.held.get_mut(&window.object) {
            held.lengths.retain(|_, (f, _)| !Arc::ptr_eq(f, file));
            held.restore_window(window);
        }
        Ok(())
    }

    pub(crate) fn file_backing<'a>(&self, file: &'a vfs::RegionFile) -> Cow<'a, Region> {
        if let Some((local, shared)) = file.shared() {
            let mut region = local.backing();
            region.length = shared.capacity.load(Ordering::Acquire);
            return Cow::Owned(region);
        }
        if let Some(local) = &file.local {
            return Cow::Owned(
                self.pending_files
                    .get(&local.key())
                    .map_or_else(|| local.backing(), |pending| pending.update.backing.clone()),
            );
        }
        Cow::Borrowed(&file.region)
    }

    pub(crate) fn pending_file_time(&self, file: &vfs::RegionFile) -> Option<FileTime> {
        let Some(local) = &file.local else {
            let r = &file.region;
            return self
                .held
                .get(&r.object)?
                .modified
                .get(&(r.offset, r.length))
                .copied();
        };
        if let Some((_, shared)) = file.shared() {
            return shared.modified();
        }
        self.pending_files.get(&local.key())?.modified
    }

    pub(super) fn claim_file(&mut self, object: &ObjectId) -> Sys<()> {
        if !self.held(object) {
            let h = self
                .mapper
                .claim(object, self.owner.as_ref().ok_or(5)?)
                .map_err(|err| match err {
                    Fault::Conflict { .. } | Fault::Retry => 16,
                    _ => 5,
                })?;
            self.held.insert(object.clone(), h);
            self.gate.has_leases.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn change_file(
        &mut self,
        file: &Arc<vfs::RegionFile>,
        size: u64,
        edit: impl FnOnce(&mut Self, &Region) -> Sys<()>,
    ) -> Sys<()> {
        let Some(local) = &file.local else {
            if size > file.region.length {
                return Err(28);
            }
            edit(self, &file.region)?;
            if let Some(t) = self.mapper.file_now()
                && let Some(held) = self.held.get_mut(&file.region.object)
            {
                held.modified
                    .insert((file.region.offset, file.region.length), t);
            }
            if self.file_size(file) != size {
                self.stage_length(file, size);
            }
            return Ok(());
        };
        let writer = self.owner.clone().ok_or(5)?;
        let key = local.key();
        let expected = local.backing();
        let previous = self
            .pending_files
            .get(&key)
            .map(|p| (p.update.backing.clone(), p.update.eof));
        let mut backing = previous
            .as_ref()
            .map_or_else(|| expected.clone(), |(r, _)| r.clone());
        // Keep a prior reservation while a shrink is still fallible. A
        // concurrent writer must not be able to take its rollback space.
        let peak = previous.as_ref().map_or(size, |(_, old)| size.max(*old));
        local
            .api
            .reserve_local_eof(&local.env, local.id, &writer, peak)
            .map_err(path::path_errno)?;
        let result = (|| {
            if size > backing.length {
                self.claim_file(&backing.object)?;
                let lease = &mut self.held.get_mut(&backing.object).unwrap().lease;
                if backing.offset != 0 || backing.length != lease.view().len() as u64 {
                    return Err(28);
                }
                let cap = size.max(backing.length.saturating_mul(2)).max(PAGE);
                lease
                    .grow(usize::try_from(cap).map_err(|_| 28)?)
                    .map_err(capacity_errno)?;
                backing.length = cap;
            }
            edit(self, &backing)
        })();
        if let Err(err) = result {
            if let Some((_, old)) = previous {
                local
                    .api
                    .reserve_local_eof(&local.env, local.id, &writer, old)
                    .map_err(path::path_errno)?;
            } else {
                local.api.cancel_local_eof(&local.env, local.id, &writer);
            }
            return Err(err);
        }
        if size < peak {
            local
                .api
                .reserve_local_eof(&local.env, local.id, &writer, size)
                .map_err(path::path_errno)?;
        }
        self.held.get_mut(&backing.object).ok_or(5)?.lengths.insert(
            (file.region.offset, file.region.length),
            (file.clone(), size),
        );
        let modified = self.mapper.file_now();
        if let Some(pending) = self.pending_files.get_mut(&key) {
            pending.modified = modified;
            pending.update.backing = backing;
            pending.update.eof = size;
        } else {
            let update = LocalFileUpdate {
                file: local.id,
                expected,
                backing,
                eof: size,
            };
            self.pending_files.insert(
                key,
                vfs::PendingFile::new(file.clone(), writer, update, modified),
            );
        }
        Ok(())
    }

    pub(super) fn publish_fixed_times(&self, ids: &BTreeSet<ObjectId>) -> Result<(), ObjectError> {
        use iface_environment::{FileTimeEdit, FileTimeTarget};
        let Some(env) = &self.file_env else {
            return Ok(());
        };
        for id in ids {
            for (&(offset, length), &at) in &self.held[id].modified {
                let window = Region {
                    object: id.clone(),
                    offset,
                    length,
                };
                self.mapper
                    .env
                    .set_file_times(
                        env,
                        FileTimeTarget::Window(&window),
                        FileTimeEdit {
                            accessed: None,
                            modified: Some(at),
                            changed: at,
                        },
                    )
                    .map_err(|error| path::file_error(error, ObjectError::Conflict))?;
            }
        }
        Ok(())
    }

    pub(super) fn publish_local_metadata(
        &mut self,
        ids: &BTreeSet<ObjectId>,
    ) -> Result<(), ObjectError> {
        if self.pending_files.is_empty() {
            return Ok(());
        }
        let mut groups = BTreeMap::<ObjectId, (Vec<LocalFileUpdate>, Vec<Option<FileTime>>)>::new();
        for ((env, _), pending) in &self.pending_files {
            if ids.contains(&pending.update.backing.object) {
                let (files, times) = groups.entry(env.clone()).or_default();
                files.push(pending.update.clone());
                times.push(pending.modified);
            }
        }
        let writer = self.owner.as_ref().ok_or(ObjectError::InvalidData)?;
        for (env, (updates, times)) in groups {
            self.mapper
                .env
                .publish_local_files_at(&env, writer, &updates, &times)
                .map_err(|error| path::file_error(error, ObjectError::Conflict))?;
            for update in updates {
                self.pending_files
                    .remove(&(env.clone(), update.file))
                    .unwrap()
                    .published();
            }
        }
        Ok(())
    }
}

impl Mapper {
    /// Build a private backing for a bounded file. The prefix outside its
    /// window and the bytes above its last published EOF belong to the source.
    pub(crate) fn copy_file_window<T>(
        &self,
        source: &RegionPages,
        window: &Region,
        visible: u64,
        capacity: u64,
        publish: impl FnOnce(&Region, &mut dyn RegionLease) -> Sys<T>,
    ) -> Sys<T> {
        let len = usize::try_from(visible.min(window.length)).map_err(|_| 27)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| 12)?;
        bytes.resize(len, 0);
        source.read_range(usize::try_from(window.offset).map_err(|_| 27)?, &mut bytes)
            .map_err(read_errno)?;
        let object = self.objects.create(REGION, ObjectData { bytes, references: Vec::new() })
            .map_err(capacity_errno)?.id;
        let next = Region { object, offset: 0, length: capacity };
        let result = (|| {
            let mut lease = self.shared_file_lease(&next.object)?;
            lease.grow(usize::try_from(capacity).map_err(|_| 27)?).map_err(capacity_errno)?;
            publish(&next, lease.as_mut())
        })();
        if result.is_err() {
            self.objects.delete(&next.object).map_err(read_errno)?;
        }
        result
    }

    pub(crate) fn file_now(&self) -> Option<FileTime> {
        let (wall, start) = self.file_time_origin?;
        Some(FileTime::from_unix_ns(
            wall.saturating_add(self.clock.now_ns().saturating_sub(start)),
        ))
    }

    pub(crate) fn pin_published(&self, revision: &ObjectVersion) -> Sys<VersionHandle> {
        self.objects.retain_version(revision).map_err(read_errno)
    }

    pub(crate) fn shared_file_lease(&self, object: &ObjectId) -> Sys<Box<dyn RegionLease>> {
        let pin = self.env.mapping_pin(object).map_err(path::environment_io_errno)?;
        self.objects
            .clone()
            .borrow_pages(&pin)
            .map_err(|e| if e == ObjectError::Conflict { 16 } else { read_errno(e) })
    }
}
